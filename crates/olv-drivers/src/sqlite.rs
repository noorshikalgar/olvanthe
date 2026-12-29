//! SQLite through `rusqlite` (bundled). Work runs on Tokio's blocking pool;
//! rows come back over a channel in batches.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use olv_core::ConnectionConfig;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use tokio::sync::mpsc;

use crate::types::*;

const BATCH: usize = 500;

pub struct SqliteSession {
    conn: Arc<Mutex<Connection>>,
    /// Set by Cancel; the statement running (or the next one to start)
    /// sees it within a thousand steps and stops. SQLite's own interrupt
    /// is dropped when nothing is running yet, so a quick press was lost.
    cancel: Arc<std::sync::atomic::AtomicBool>,
    /// The paused paged query: its worker holds the connection and runs
    /// other statements for us until it is closed (the sender dropped).
    paged: Option<std::sync::mpsc::Sender<Cmd>>,
}

impl SqliteSession {
    pub async fn open(config: &ConnectionConfig) -> Result<Self, DriverError> {
        let path = config
            .path
            .clone()
            .ok_or_else(|| DriverError::connect("SQLite connection has no file path"))?;
        let read_only = config.is_read_only();
        let init_sql = config.init_sql.clone();
        tokio::task::spawn_blocking(move || {
            let flags = if read_only {
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI
            } else {
                OpenFlags::SQLITE_OPEN_READ_WRITE
                    | OpenFlags::SQLITE_OPEN_CREATE
                    | OpenFlags::SQLITE_OPEN_URI
            };
            let mut conn = Connection::open_with_flags(&path, flags)
                .map_err(|e| DriverError::connect(format!("could not open {path}: {e}")))?;
            if read_only {
                conn.pragma_update(None, "query_only", true)
                    .map_err(map_err)?;
            }
            if let Some(sql) = init_sql {
                conn.execute_batch(&sql).map_err(map_err)?;
            }
            let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = cancel.clone();
            // Used up by the statement it stops.
            conn.progress_handler(
                1000,
                Some(move || flag.swap(false, std::sync::atomic::Ordering::Relaxed)),
            )
            .map_err(map_err)?;
            Ok(Self {
                conn: Arc::new(Mutex::new(conn)),
                cancel,
                paged: None,
            })
        })
        .await
        .map_err(|e| DriverError::connect(e.to_string()))?
    }

    /// In-memory database, for tests.
    pub async fn memory() -> Result<Self, DriverError> {
        let mut c = ConnectionConfig::sqlite("memory", ":memory:");
        c.read_only = Some(false);
        Self::open(&c).await
    }
}

enum Msg {
    Columns(Vec<Column>),
    Rows(Vec<Vec<Value>>),
    /// The end of one request: rows affected, and whether rows are left.
    End(Result<End, DriverError>),
}

struct End {
    affected: Option<u64>,
    more: bool,
}

/// Requests to a paging worker.
enum Cmd {
    /// The next `n` rows of the paused statement.
    More(usize, mpsc::Sender<Msg>),
    /// Another statement on the same connection (the schema tree, details).
    Run(String, mpsc::Sender<Msg>),
}

/// Runs one statement on `conn`, sending its columns and rows.
fn run_on(conn: &Connection, sql: &str, tx: &mpsc::Sender<Msg>) -> Result<End, DriverError> {
    let mut stmt = conn.prepare(sql).map_err(map_err)?;
    if stmt.column_count() == 0 {
        let n = stmt.raw_execute().map_err(map_err)?;
        return Ok(End {
            affected: Some(n as u64),
            more: false,
        });
    }
    let width = send_columns(&stmt, tx)?;
    let mut rows = stmt.raw_query();
    send_rows(&mut rows, width, usize::MAX, tx)?;
    Ok(End {
        affected: None,
        more: false,
    })
}

fn send_columns(
    stmt: &rusqlite::Statement<'_>,
    tx: &mpsc::Sender<Msg>,
) -> Result<usize, DriverError> {
    let columns: Vec<Column> = stmt
        .columns()
        .map(|c| Column::new(c.name(), c.decl_type().unwrap_or("")))
        .collect();
    let width = columns.len();
    let _ = tx.blocking_send(Msg::Columns(columns));
    Ok(width)
}

/// Sends up to `n` rows; returns whether more may be left (a full page;
/// no row is read ahead, which on a slow filter could hold the page back
/// for a whole scan). Stops early when the receiver is gone.
fn send_rows(
    rows: &mut rusqlite::Rows<'_>,
    width: usize,
    n: usize,
    tx: &mpsc::Sender<Msg>,
) -> Result<bool, DriverError> {
    let mut batch = Vec::with_capacity(BATCH);
    let mut sent = 0usize;
    while sent < n {
        let Some(row) = rows.next().map_err(map_err)? else {
            break;
        };
        let mut out = Vec::with_capacity(width);
        for i in 0..width {
            out.push(to_value(row.get_ref(i).map_err(map_err)?));
        }
        batch.push(out);
        sent += 1;
        if batch.len() == BATCH
            && tx
                .blocking_send(Msg::Rows(std::mem::take(&mut batch)))
                .is_err()
        {
            return Ok(false); // receiver gone: stop reading
        }
    }
    if !batch.is_empty() && tx.blocking_send(Msg::Rows(batch)).is_err() {
        return Ok(false);
    }
    Ok(sent == n)
}

/// Holds the connection and a paged statement: sends its pages on request
/// and runs other statements in between, until the session closes it.
fn page_worker(
    conn: Arc<Mutex<Connection>>,
    sql: String,
    page: usize,
    first: mpsc::Sender<Msg>,
    cmds: std::sync::mpsc::Receiver<Cmd>,
) {
    let conn = conn.lock().unwrap();
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(e) => {
            let _ = first.blocking_send(Msg::End(Err(map_err(e))));
            return;
        }
    };
    let width = match send_columns(&stmt, &first) {
        Ok(w) => w,
        Err(e) => {
            let _ = first.blocking_send(Msg::End(Err(e)));
            return;
        }
    };
    let mut rows = stmt.raw_query();
    let (mut n, mut reply) = (page, first);
    loop {
        let sent = send_rows(&mut rows, width, n, &reply);
        let more = matches!(sent, Ok(true));
        let _ = reply.blocking_send(Msg::End(sent.map(|more| End {
            affected: None,
            more,
        })));
        if !more {
            return;
        }
        loop {
            match cmds.recv() {
                Ok(Cmd::More(k, tx)) => {
                    (n, reply) = (k, tx);
                    break;
                }
                Ok(Cmd::Run(q, tx)) => {
                    let r = run_on(&conn, &q, &tx);
                    let _ = tx.blocking_send(Msg::End(r));
                }
                Err(_) => return, // closed
            }
        }
    }
}

/// Feeds one request's messages into `sink`. When the sink stops, the
/// receiver is dropped, which stops the worker's reading.
async fn pump(
    mut rx: mpsc::Receiver<Msg>,
    sink: &mut dyn ResultSink,
    summary: &mut Summary,
) -> Result<End, DriverError> {
    while let Some(msg) = rx.recv().await {
        match msg {
            Msg::Columns(c) => sink.columns(c),
            Msg::Rows(r) => {
                summary.rows += r.len() as u64;
                if !sink.rows(r) {
                    summary.stopped_early = true;
                    return Ok(End {
                        affected: None,
                        more: false,
                    });
                }
            }
            Msg::End(end) => return end,
        }
    }
    // The worker ended without a word (it panicked, or was closed).
    Err(DriverError::query("The query stopped unexpectedly."))
}

impl SqliteSession {
    /// Runs a statement, through the paging worker when one holds the
    /// connection (so the schema tree works while a query is paused).
    async fn run(&mut self, sql: &str, sink: &mut dyn ResultSink) -> Result<Summary, DriverError> {
        let started = Instant::now();
        let (tx, rx) = mpsc::channel::<Msg>(4);
        let sent = match &self.paged {
            Some(cmds) => cmds.send(Cmd::Run(sql.to_owned(), tx.clone())).is_ok(),
            None => false,
        };
        if !sent {
            self.paged = None;
            let conn = self.conn.clone();
            let sql = sql.to_owned();
            tokio::task::spawn_blocking(move || {
                let conn = conn.lock().unwrap();
                let r = run_on(&conn, &sql, &tx);
                let _ = tx.blocking_send(Msg::End(r));
            });
        } else {
            drop(tx);
        }
        let mut summary = Summary::default();
        let end = pump(rx, sink, &mut summary).await?;
        summary.rows_affected = end.affected;
        summary.elapsed = started.elapsed();
        Ok(summary)
    }

    /// After a page: keep the worker when rows are left, else end it.
    fn settle(
        &mut self,
        end: Result<End, DriverError>,
        mut summary: Summary,
        started: Instant,
    ) -> Result<Summary, DriverError> {
        summary.elapsed = started.elapsed();
        match end {
            Ok(e) if e.more && !summary.stopped_early => {
                summary.more = true;
                Ok(summary)
            }
            Ok(_) => {
                self.paged = None;
                Ok(summary)
            }
            Err(e) => {
                self.paged = None;
                Err(e)
            }
        }
    }
}

#[async_trait]
impl Session for SqliteSession {
    fn transport(&self) -> Transport {
        Transport::File
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            transactions: true,
            cancel: true,
            explain: true,
            schemas: false,
        }
    }

    async fn execute(
        &mut self,
        sql: &str,
        sink: &mut dyn ResultSink,
    ) -> Result<Summary, DriverError> {
        self.close_paged().await?;
        self.run(sql, sink).await
    }

    /// Keeps the statement open on a worker thread between pages.
    async fn execute_paged(
        &mut self,
        sql: &str,
        page: usize,
        sink: &mut dyn ResultSink,
    ) -> Result<Summary, DriverError> {
        self.close_paged().await?;
        if !pageable(sql) {
            return self.run(sql, sink).await;
        }
        let started = Instant::now();
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let (tx, rx) = mpsc::channel::<Msg>(4);
        let (conn, sql) = (self.conn.clone(), sql.to_owned());
        std::thread::Builder::new()
            .name("sqlite-page".into())
            .spawn(move || page_worker(conn, sql, page.max(1), tx, cmd_rx))
            .map_err(|e| DriverError::query(e.to_string()))?;
        self.paged = Some(cmd_tx);
        let mut summary = Summary::default();
        let end = pump(rx, sink, &mut summary).await;
        self.settle(end, summary, started)
    }

    async fn fetch_more(
        &mut self,
        n: usize,
        sink: &mut dyn ResultSink,
    ) -> Result<Summary, DriverError> {
        let started = Instant::now();
        let (tx, rx) = mpsc::channel::<Msg>(4);
        let asked = self
            .paged
            .as_ref()
            .is_some_and(|cmds| cmds.send(Cmd::More(n.max(1), tx)).is_ok());
        if !asked {
            self.paged = None;
            return Err(DriverError::query(
                "That query has finished: run it again to see more rows.",
            ));
        }
        let mut summary = Summary::default();
        let end = pump(rx, sink, &mut summary).await;
        self.settle(end, summary, started)
    }

    async fn close_paged(&mut self) -> Result<(), DriverError> {
        // Dropping the sender ends the worker, which frees the connection
        // (the next statement waits for its lock, briefly).
        self.paged = None;
        Ok(())
    }

    fn cancel_handle(&self) -> CancelHandle {
        let flag = self.cancel.clone();
        CancelHandle::new(move || flag.store(true, std::sync::atomic::Ordering::Relaxed))
    }

    async fn begin(&mut self) -> Result<(), DriverError> {
        self.execute("BEGIN", &mut CollectSink::default())
            .await
            .map(|_| ())
    }
    async fn commit(&mut self) -> Result<(), DriverError> {
        self.execute("COMMIT", &mut CollectSink::default())
            .await
            .map(|_| ())
    }
    async fn rollback(&mut self) -> Result<(), DriverError> {
        self.execute("ROLLBACK", &mut CollectSink::default())
            .await
            .map(|_| ())
    }

    async fn list_tables(&mut self) -> Result<Vec<TableRef>, DriverError> {
        let mut sink = CollectSink::default();
        self.run(
            "select name, type from sqlite_master where type in ('table','view') \
             and name not like 'sqlite_%' order by name",
            &mut sink,
        )
        .await?;
        Ok(sink
            .rows
            .into_iter()
            .map(|r| TableRef {
                schema: None,
                name: r[0].to_string(),
                kind: if r[1] == Value::Text("view".into()) {
                    TableKind::View
                } else {
                    TableKind::Table
                },
            })
            .collect())
    }

    async fn list_columns(&mut self) -> Result<Vec<ColumnRef>, DriverError> {
        let mut sink = CollectSink::default();
        self.run(
            "select m.name, p.name, p.type from sqlite_master m \
             join pragma_table_info(m.name) p \
             where m.type in ('table','view') and m.name not like 'sqlite_%' \
             order by m.name, p.cid",
            &mut sink,
        )
        .await?;
        Ok(sink
            .rows
            .into_iter()
            .map(|r| ColumnRef {
                schema: None,
                table: r[0].to_string(),
                name: r[1].to_string(),
                data_type: r[2].to_string(),
            })
            .collect())
    }

    async fn triggers(&mut self, table: &TableRef) -> Result<Option<Vec<TriggerInfo>>, DriverError> {
        let mut sink = CollectSink::default();
        self.run(
            &format!(
                "select name, sql from sqlite_master \
                 where type = 'trigger' and tbl_name = {} collate nocase order by name",
                literal(&table.name)
            ),
            &mut sink,
        )
        .await?;
        Ok(Some(
            sink.rows
                .into_iter()
                .map(|r| {
                    let name = r[0].to_string();
                    let sql = match &r[1] {
                        Value::Null => String::new(),
                        v => v.to_string(),
                    };
                    let (timing, events, level) = sqlite_trigger_shape(&sql);
                    TriggerInfo { name, timing, events, level, calls: None, enabled: true, source: sql }
                })
                .collect(),
        ))
    }

    async fn referencing(&mut self, table: &TableRef) -> Result<Vec<Incoming>, DriverError> {
        let mut sink = CollectSink::default();
        self.run(
            &format!(
                "select m.name, f.id, f.\"from\", f.\"to\" \
                 from sqlite_master m join pragma_foreign_key_list(m.name) f \
                 where m.type = 'table' and f.\"table\" = {} collate nocase \
                 order by m.name, f.id, f.seq",
                literal(&table.name)
            ),
            &mut sink,
        )
        .await?;
        let mut out: Vec<Incoming> = Vec::new();
        let mut last: Option<(String, Value)> = None;
        for r in sink.rows {
            let key = (r[0].to_string(), r[1].clone());
            if last.as_ref() != Some(&key) {
                out.push(Incoming {
                    table: TableRef {
                        schema: None,
                        name: key.0.clone(),
                        kind: TableKind::Table,
                    },
                    key: ForeignKey {
                        name: format!("{}_fk{}", key.0, out.len() + 1),
                        columns: Vec::new(),
                        ref_schema: None,
                        ref_table: table.name.clone(),
                        ref_columns: Vec::new(),
                    },
                });
                last = Some(key);
            }
            let k = &mut out.last_mut().expect("pushed above").key;
            k.columns.push(r[2].to_string());
            // A key without the column names points at the primary key.
            k.ref_columns.push(if r[3].is_null() {
                String::new()
            } else {
                r[3].to_string()
            });
        }
        Ok(out)
    }

    async fn table_ddl(&mut self, table: &TableRef) -> Result<String, DriverError> {
        // SQLite keeps each CREATE as it was typed: the table or view
        // first, then its indexes and triggers.
        let master = match table.schema.as_deref() {
            Some(s) if s != "main" => format!(
                "{}.sqlite_master",
                olv_sql::quote_ident(s, olv_sql::QuoteStyle::Double)
            ),
            _ => "sqlite_master".into(),
        };
        let mut sink = CollectSink::default();
        self.run(
            &format!(
                "select sql from {master} where tbl_name = {} and sql is not null \
                 order by case type when 'table' then 0 when 'view' then 0 \
                   when 'index' then 1 else 2 end, name",
                literal(&table.name)
            ),
            &mut sink,
        )
        .await?;
        if sink.rows.is_empty() {
            return Err(DriverError::query(format!("{} was not found.", table.name)));
        }
        Ok(join_statements(sink.rows.iter().map(|r| r[0].to_string())))
    }

    async fn describe_table(&mut self, table: &TableRef) -> Result<TableDetail, DriverError> {
        // Pragma functions take the name as a string literal: quoted, never pasted.
        let name = literal(&table.name);
        let schema = literal(table.schema.as_deref().unwrap_or("main"));
        let mut detail = TableDetail::default();

        let mut sink = CollectSink::default();
        self.run(
            &format!(
                "select name, type, \"notnull\", dflt_value, pk \
                 from pragma_table_info({name}, {schema}) order by cid"
            ),
            &mut sink,
        )
        .await?;
        let mut pk: Vec<(i64, String)> = Vec::new();
        for r in sink.rows {
            let key = matches!(r[4], Value::Int(n) if n > 0);
            if let (true, Value::Int(n)) = (key, &r[4]) {
                pk.push((*n, r[0].to_string()));
            }
            detail.columns.push(ColumnInfo {
                name: r[0].to_string(),
                data_type: r[1].to_string(),
                nullable: r[2] == Value::Int(0) && !key,
                default: (!r[3].is_null()).then(|| r[3].to_string()),
                primary_key: key,
                comment: None,
                extra: None,
            });
        }

        let mut sink = CollectSink::default();
        self.run(
            &format!(
                "select l.name, l.\"unique\", l.origin, i.name \
                 from pragma_index_list({name}, {schema}) l \
                 join pragma_index_info(l.name, {schema}) i \
                 order by l.origin = 'pk' desc, l.name, i.seqno"
            ),
            &mut sink,
        )
        .await?;
        for r in sink.rows {
            let index = r[0].to_string();
            let column = if r[3].is_null() {
                "(expression)".to_owned()
            } else {
                r[3].to_string()
            };
            match detail.indexes.last_mut() {
                Some(last) if last.name == index => last.columns.push(column),
                _ => detail.indexes.push(IndexInfo {
                    name: index,
                    columns: vec![column],
                    unique: r[1] == Value::Int(1),
                    primary: r[2] == Value::Text("pk".into()),
                }),
            }
        }
        // An INTEGER PRIMARY KEY is the rowid and has no index of its own.
        if !pk.is_empty() && !detail.indexes.iter().any(|i| i.primary) {
            pk.sort();
            detail.indexes.insert(
                0,
                IndexInfo {
                    name: "PRIMARY KEY".into(),
                    columns: pk.into_iter().map(|(_, c)| c).collect(),
                    unique: true,
                    primary: true,
                },
            );
        }

        let mut sink = CollectSink::default();
        self.run(
            &format!(
                "select id, \"table\", \"from\", \"to\" \
                 from pragma_foreign_key_list({name}, {schema}) order by id, seq"
            ),
            &mut sink,
        )
        .await?;
        for r in sink.rows {
            let id = format!("fk_{}", r[0]);
            // "to" is NULL when the key points at the other table's primary key.
            let to = if r[3].is_null() {
                String::new()
            } else {
                r[3].to_string()
            };
            match detail.foreign_keys.last_mut() {
                Some(last) if last.name == id => {
                    last.columns.push(r[2].to_string());
                    last.ref_columns.push(to);
                }
                _ => detail.foreign_keys.push(ForeignKey {
                    name: id,
                    columns: vec![r[2].to_string()],
                    ref_schema: None,
                    ref_table: r[1].to_string(),
                    ref_columns: vec![to],
                }),
            }
        }
        for fk in &mut detail.foreign_keys {
            fk.ref_columns.retain(|c| !c.is_empty());
        }
        Ok(detail)
    }

    async fn server_version(&mut self) -> Result<String, DriverError> {
        Ok(format!("SQLite {}", rusqlite::version()))
    }
}

/// A SQL string literal: `it's` becomes `'it''s'`.
/// When, on what and how often, read from a trigger's CREATE text
/// (SQLite keeps only the text). Defaults are SQLite's own: BEFORE is
/// implied, and every trigger runs for each row.
fn sqlite_trigger_shape(sql: &str) -> (String, String, String) {
    let words: Vec<String> = sql
        .split(|c: char| c.is_whitespace() || c == '(')
        .filter(|w| !w.is_empty())
        .map(str::to_uppercase)
        .collect();
    let on = words.iter().position(|w| w == "ON").unwrap_or(words.len());
    let head = &words[..on];
    let timing = if head.iter().any(|w| w == "INSTEAD") {
        "Instead of"
    } else if head.iter().any(|w| w == "AFTER") {
        "After"
    } else {
        "Before"
    };
    let events = if let Some(i) = head.iter().position(|w| w == "UPDATE") {
        match head.get(i + 1).map(String::as_str) {
            Some("OF") => {
                let cols = head[i + 2..].join(" ");
                format!("Update of {}", cols.to_lowercase())
            }
            _ => "Update".into(),
        }
    } else if head.iter().any(|w| w == "INSERT") {
        "Insert".into()
    } else {
        "Delete".into()
    };
    (timing.into(), events, "Row".into())
}

fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn to_value(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::Int(i),
        ValueRef::Real(f) => Value::Float(f),
        ValueRef::Text(t) => Value::Text(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::Bytes(b.to_vec()),
    }
}

fn map_err(e: rusqlite::Error) -> DriverError {
    if let rusqlite::Error::SqliteFailure(f, _) = &e {
        if f.code == rusqlite::ErrorCode::OperationInterrupted {
            return DriverError::cancelled();
        }
    }
    match &e {
        // SQLite says where it stopped: keep the plain message and turn the
        // byte offset into the character offset `position` promises.
        rusqlite::Error::SqlInputError {
            error,
            msg,
            sql,
            offset,
        } => {
            let mut err = DriverError::query(msg.clone());
            // "Unknown" is SQLite's generic SQLITE_ERROR: no code beats a vague one.
            err.code =
                (error.code != rusqlite::ErrorCode::Unknown).then(|| format!("{:?}", error.code));
            err.position = usize::try_from(*offset)
                .ok()
                .filter(|&o| o <= sql.len() && sql.is_char_boundary(o))
                .map(|o| sql[..o].chars().count());
            err
        }
        rusqlite::Error::SqliteFailure(f, _) => {
            let mut err = DriverError::query(e.to_string());
            // Same as above: "Unknown" (plain SQLITE_ERROR) says nothing.
            err.code = (f.code != rusqlite::ErrorCode::Unknown).then(|| format!("{:?}", f.code));
            err
        }
        _ => DriverError::query(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ddl_round_trips() {
        let mut s = SqliteSession::memory().await.unwrap();
        let (_, [parent, ..]) = crate::ddl_check::check(&mut s, None, "varchar").await;
        assert!(
            parent.starts_with("CREATE TABLE olv_dp_"),
            "the text as kept:\n{parent}"
        );
    }

    #[tokio::test]
    async fn describes_a_table() {
        let mut s = SqliteSession::memory().await.unwrap();
        crate::describe_check::check(&mut s, None).await;
    }

    #[tokio::test]
    async fn triggers_read_their_shape() {
        let mut s = SqliteSession::memory().await.unwrap();
        for sql in [
            "create table t (id integer primary key, status text, at text)",
            "create trigger t_touch after update of status, at on t begin select 1; end",
            "create trigger t_new before insert on t for each row begin select 1; end",
            "create view tv as select * from t",
            "create trigger t_gone instead of delete on tv begin select 1; end",
        ] {
            s.execute(sql, &mut CollectSink::default()).await.unwrap();
        }
        let t = TableRef { schema: None, name: "t".into(), kind: TableKind::Table };
        let list = s.triggers(&t).await.unwrap().unwrap();
        let shape: Vec<_> = list.iter().map(|t| (t.name.as_str(), t.timing.as_str(), t.events.as_str())).collect();
        assert_eq!(shape, [("t_new", "Before", "Insert"), ("t_touch", "After", "Update of status, at")]);
        let v = TableRef { schema: None, name: "tv".into(), kind: TableKind::View };
        let on_view = s.triggers(&v).await.unwrap().unwrap();
        assert_eq!((on_view[0].timing.as_str(), on_view[0].events.as_str()), ("Instead of", "Delete"));
        assert!(list[1].source.starts_with("CREATE TRIGGER t_touch") || list[2].source.starts_with("create trigger t_touch"));
        assert!(s.routines().await.unwrap().is_none(), "SQLite has no stored functions");
        assert!(s.roles().await.unwrap().is_none(), "SQLite has no users");
    }

    async fn seeded() -> SqliteSession {
        let mut s = SqliteSession::memory().await.unwrap();
        let mut sink = CollectSink::default();
        s.execute(
            "create table orders (id integer primary key, status text, amount real, note blob)",
            &mut sink,
        )
        .await
        .unwrap();
        s.execute(
            "insert into orders (status, amount) \
             with recursive n(x) as (select 1 union all select x + 1 from n where x < 1200) \
             select case when x % 2 = 0 then 'paid' else 'pending' end, x * 1.5 from n",
            &mut sink,
        )
        .await
        .unwrap();
        s
    }

    #[tokio::test]
    async fn runs_queries_and_streams_rows() {
        let mut s = SqliteSession::memory().await.unwrap();
        let mut sink = CollectSink::default();
        s.execute(
            "create table t (id integer, name text, score real)",
            &mut sink,
        )
        .await
        .unwrap();
        let sum = s
            .execute(
                "insert into t values (1, 'a', 1.5), (2, null, 2.0), (3, 'c', null)",
                &mut sink,
            )
            .await
            .unwrap();
        assert_eq!(sum.rows_affected, Some(3));

        let mut sink = CollectSink::default();
        let sum = s
            .execute("select * from t order by id", &mut sink)
            .await
            .unwrap();
        assert_eq!(sum.rows, 3);
        assert_eq!(
            sink.columns
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["id", "name", "score"]
        );
        assert!(sink.columns[0].numeric && !sink.columns[1].numeric);
        assert_eq!(
            sink.rows[1],
            vec![Value::Int(2), Value::Null, Value::Float(2.0)]
        );
    }

    #[tokio::test]
    async fn streams_in_batches_and_stops_early() {
        let mut s = SqliteSession::memory().await.unwrap();
        let mut sink = CollectSink {
            limit: Some(700),
            ..Default::default()
        };
        let sum = s
            .execute(
                "with recursive n(x) as (select 1 union all select x + 1 from n where x < 5000) select x from n",
                &mut sink,
            )
            .await
            .unwrap();
        assert!(sum.stopped_early);
        assert_eq!(sink.rows.len(), 700);
    }

    #[tokio::test]
    async fn lists_columns_in_order() {
        let mut s = seeded().await;
        let cols = s.list_columns().await.unwrap();
        let names: Vec<_> = cols
            .iter()
            .map(|c| (c.table.as_str(), c.name.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("orders", "id"),
                ("orders", "status"),
                ("orders", "amount"),
                ("orders", "note")
            ]
        );
        assert_eq!(cols[2].data_type, "REAL");
    }

    #[tokio::test]
    async fn reports_errors() {
        let mut s = SqliteSession::memory().await.unwrap();
        let err = s
            .execute("select * from missing_table", &mut CollectSink::default())
            .await
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Query);
        assert!(err.message.contains("missing_table"));
    }

    /// The error points at the bad name, counted in characters.
    #[tokio::test]
    async fn errors_carry_their_position() {
        let mut s = seeded().await;
        let err = s
            .execute("select 'é', nope from orders", &mut CollectSink::default())
            .await
            .unwrap_err();
        assert_eq!(err.message, "no such column: nope");
        assert_eq!(err.position, Some(12));
    }

    #[tokio::test]
    async fn transactions_roll_back() {
        let mut s = seeded().await;
        s.execute("create table k (v int)", &mut CollectSink::default())
            .await
            .unwrap();
        s.begin().await.unwrap();
        s.execute("insert into k values (1)", &mut CollectSink::default())
            .await
            .unwrap();
        s.rollback().await.unwrap();
        let mut sink = CollectSink::default();
        s.execute("select count(*) from k", &mut sink)
            .await
            .unwrap();
        assert_eq!(sink.rows[0][0], Value::Int(0));
    }

    #[tokio::test]
    async fn lists_tables_and_views() {
        let mut s = seeded().await;
        s.execute(
            "create view paid as select * from orders where status = 'paid'",
            &mut CollectSink::default(),
        )
        .await
        .unwrap();
        let tables = s.list_tables().await.unwrap();
        assert_eq!(tables.len(), 2);
        assert_eq!(tables[1].kind, TableKind::View);
    }

    #[tokio::test]
    async fn read_only_blocks_writes() {
        let dir = std::env::temp_dir().join(format!("olv-ro-{}.sqlite", std::process::id()));
        let path = dir.to_string_lossy().to_string();
        {
            let c = ConnectionConfig::sqlite("rw", &path);
            let mut s = SqliteSession::open(&c).await.unwrap();
            s.execute("create table t (v int)", &mut CollectSink::default())
                .await
                .unwrap();
        }
        let mut c = ConnectionConfig::sqlite("ro", &path);
        c.read_only = Some(true);
        let mut s = SqliteSession::open(&c).await.unwrap();
        let err = s
            .execute("insert into t values (1)", &mut CollectSink::default())
            .await
            .unwrap_err();
        assert!(
            err.message.to_lowercase().contains("readonly")
                || err.message.to_lowercase().contains("read-only")
        );
        drop(s);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn cancel_interrupts_a_long_query() {
        let mut s = SqliteSession::memory().await.unwrap();
        let cancel = s.cancel_handle();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            cancel.cancel();
        });
        let err = s
            .execute(
                "with recursive n(x) as (select 1 union all select x + 1 from n where x < 100000000) \
                 select count(*) from n",
                &mut CollectSink::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Cancelled);
    }

    /// The app can press Cancel a moment before the worker starts the
    /// statement; that press must still stop it, and only it.
    #[tokio::test]
    async fn a_cancel_just_before_the_start_still_stops_it() {
        let long =
            "with recursive n(x) as (select 1 union all select x + 1 from n where x < 2000000000) \
                    select count(*) from n";
        let mut s = SqliteSession::memory().await.unwrap();
        s.cancel_handle().cancel();
        for paged in [false, true] {
            if paged {
                s.cancel_handle().cancel();
            }
            let run = async {
                if paged {
                    s.execute_paged(long, 500, &mut CollectSink::default())
                        .await
                } else {
                    s.execute(long, &mut CollectSink::default()).await
                }
            };
            let err = tokio::time::timeout(std::time::Duration::from_secs(10), run)
                .await
                .expect("the cancel was lost: the query ran on")
                .unwrap_err();
            assert_eq!(err.kind, ErrorKind::Cancelled);
        }
        // Used up: the next statement runs.
        let mut sink = CollectSink::default();
        s.execute("select 1", &mut sink).await.unwrap();
        assert_eq!(sink.rows.len(), 1);
    }

    /// Paging keeps the statement open between pages; the schema tree and
    /// details still work meanwhile; the end, another statement or a close
    /// frees the connection.
    #[tokio::test]
    async fn pages_a_read() {
        let mut s = seeded().await;
        let mut sink = CollectSink::default();
        let sum = s
            .execute_paged("select id, status from orders order by id", 500, &mut sink)
            .await
            .unwrap();
        assert_eq!((sum.rows, sum.more), (500, true));
        assert_eq!(sink.columns[0].name, "id");

        // Other questions while it waits go through the worker.
        assert_eq!(s.list_tables().await.unwrap().len(), 1);
        let t = TableRef {
            schema: None,
            name: "orders".into(),
            kind: TableKind::Table,
        };
        assert_eq!(s.describe_table(&t).await.unwrap().columns.len(), 4);
        assert!(!s.list_columns().await.unwrap().is_empty());

        let sum = s.fetch_more(500, &mut sink).await.unwrap();
        assert_eq!((sum.rows, sum.more), (500, true));
        // A short page is the end.
        let sum = s.fetch_more(500, &mut sink).await.unwrap();
        assert_eq!((sum.rows, sum.more), (200, false));
        assert_eq!(sink.rows.len(), 1200);
        assert_eq!(sink.rows[1199][0], Value::Int(1200));
        assert!(s.fetch_more(10, &mut sink).await.is_err());

        // A small read is just done; writes run plainly.
        let mut sink = CollectSink::default();
        let sum = s.execute_paged("select 1", 500, &mut sink).await.unwrap();
        assert_eq!((sum.rows, sum.more), (1, false));
        let sum = s
            .execute_paged("update orders set note = null where id = 1", 500, &mut sink)
            .await
            .unwrap();
        assert_eq!(sum.rows_affected, Some(1));

        // Another statement closes a paused one and gets the connection.
        let mut sink = CollectSink::default();
        assert!(
            s.execute_paged("select * from orders", 100, &mut sink)
                .await
                .unwrap()
                .more
        );
        let mut other = CollectSink::default();
        s.execute("delete from orders where id > 1100", &mut other)
            .await
            .unwrap();
        assert!(s.fetch_more(10, &mut sink).await.is_err());
        let mut other = CollectSink::default();
        s.execute("select count(*) from orders", &mut other)
            .await
            .unwrap();
        assert_eq!(other.rows[0][0], Value::Int(1100));

        // Errors keep their place.
        let e = s
            .execute_paged("select nope from orders", 500, &mut CollectSink::default())
            .await
            .unwrap_err();
        assert_eq!(e.position, Some(7));

        // Cancel during a long page.
        let mut sink = CollectSink::default();
        let big = "with recursive n(x) as (select 1 union all select x + 1 from n) select x from n";
        assert!(s.execute_paged(big, 500, &mut sink).await.unwrap().more);
        let h = s.cancel_handle();
        let t = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            h.cancel();
        });
        let e = s.fetch_more(usize::MAX / 2, &mut sink).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Cancelled);
        t.await.unwrap();
        let mut other = CollectSink::default();
        s.execute("select 2", &mut other).await.unwrap();
        assert_eq!(other.rows[0][0], Value::Int(2));
    }
}
