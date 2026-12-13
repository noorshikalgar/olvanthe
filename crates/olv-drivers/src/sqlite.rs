//! SQLite through `rusqlite` (bundled). Work runs on Tokio's blocking pool;
//! rows come back over a channel in batches.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use olv_core::ConnectionConfig;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, InterruptHandle, OpenFlags};
use tokio::sync::mpsc;

use crate::types::*;

const BATCH: usize = 500;

pub struct SqliteSession {
    conn: Arc<Mutex<Connection>>,
    interrupt: Arc<InterruptHandle>,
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
            let conn = Connection::open_with_flags(&path, flags)
                .map_err(|e| DriverError::connect(format!("could not open {path}: {e}")))?;
            if read_only {
                conn.pragma_update(None, "query_only", true)
                    .map_err(map_err)?;
            }
            if let Some(sql) = init_sql {
                conn.execute_batch(&sql).map_err(map_err)?;
            }
            let interrupt = Arc::new(conn.get_interrupt_handle());
            Ok(Self {
                conn: Arc::new(Mutex::new(conn)),
                interrupt,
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
}

#[async_trait]
impl Session for SqliteSession {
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
        let started = Instant::now();
        let (tx, mut rx) = mpsc::channel::<Msg>(4);
        let conn = self.conn.clone();
        let sql = sql.to_owned();
        let worker = tokio::task::spawn_blocking(move || -> Result<Option<u64>, DriverError> {
            let conn = conn.lock().unwrap();
            let mut stmt = conn.prepare(&sql).map_err(map_err)?;
            if stmt.column_count() == 0 {
                let n = stmt.raw_execute().map_err(map_err)?;
                return Ok(Some(n as u64));
            }
            let columns: Vec<Column> = stmt
                .columns()
                .iter()
                .map(|c| Column::new(c.name(), c.decl_type().unwrap_or("")))
                .collect();
            let width = columns.len();
            if tx.blocking_send(Msg::Columns(columns)).is_err() {
                return Ok(None);
            }
            let mut rows = stmt.raw_query();
            let mut batch = Vec::with_capacity(BATCH);
            while let Some(row) = rows.next().map_err(map_err)? {
                let mut out = Vec::with_capacity(width);
                for i in 0..width {
                    out.push(to_value(row.get_ref(i).map_err(map_err)?));
                }
                batch.push(out);
                if batch.len() == BATCH
                    && tx
                        .blocking_send(Msg::Rows(std::mem::take(&mut batch)))
                        .is_err()
                {
                    return Ok(None); // receiver gone: stop reading
                }
            }
            if !batch.is_empty() {
                let _ = tx.blocking_send(Msg::Rows(batch));
            }
            Ok(None)
        });

        let mut summary = Summary::default();
        while let Some(msg) = rx.recv().await {
            match msg {
                Msg::Columns(c) => sink.columns(c),
                Msg::Rows(r) => {
                    summary.rows += r.len() as u64;
                    if !sink.rows(r) {
                        summary.stopped_early = true;
                        break; // dropping rx makes the worker stop
                    }
                }
            }
        }
        drop(rx);
        let affected = worker
            .await
            .map_err(|e| DriverError::query(e.to_string()))?;
        summary.rows_affected = affected?;
        summary.elapsed = started.elapsed();
        Ok(summary)
    }

    fn cancel_handle(&self) -> CancelHandle {
        let h = self.interrupt.clone();
        CancelHandle::new(move || h.interrupt())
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
        self.execute(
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
        self.execute(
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

    async fn describe_table(&mut self, table: &TableRef) -> Result<TableDetail, DriverError> {
        // Pragma functions take the name as a string literal: quoted, never pasted.
        let name = literal(&table.name);
        let schema = literal(table.schema.as_deref().unwrap_or("main"));
        let mut detail = TableDetail::default();

        let mut sink = CollectSink::default();
        self.execute(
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
            });
        }

        let mut sink = CollectSink::default();
        self.execute(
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
        self.execute(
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
            err.code = Some(format!("{:?}", f.code));
            err
        }
        _ => DriverError::query(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn describes_a_table() {
        let mut s = SqliteSession::memory().await.unwrap();
        crate::describe_check::check(&mut s, None).await;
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
}
