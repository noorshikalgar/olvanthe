//! MySQL and MariaDB over the text protocol (`mysql_async`).
//!
//! One driver serves both servers: they speak the same wire protocol, and
//! `server_version` tells them apart for the status bar.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use mysql_async::consts::{ColumnFlags, ColumnType};
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Opts, OptsBuilder};
use olv_core::ConnectionConfig;
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::types::*;

const BATCH: usize = 500;
/// Character set id 63 marks binary data (BLOB, BINARY, VARBINARY).
const BINARY_CHARSET: u16 = 63;

pub struct MySqlSession {
    /// `None` while a paged query holds the connection in its task.
    conn: Option<Conn>,
    /// The connection id, for KILL QUERY.
    id: u32,
    /// Kept to open the side connection that cancels a running query.
    opts: Opts,
    runtime: Handle,
    paged: Option<Paged>,
    /// A second connection for the schema tree while a query is paused.
    side: Option<Conn>,
    transport: Transport,
    /// Read-only connection: set again before every statement (see
    /// `hold_read_only`).
    read_only: bool,
}

/// A paged query: the session's connection, moved into a task that reads
/// the result a page at a time and hands the connection back when done.
struct Paged {
    cmds: mpsc::Sender<Cmd>,
    task: tokio::task::JoinHandle<Conn>,
}

enum Cmd {
    More(usize, mpsc::Sender<Msg>),
    Close,
}

enum Msg {
    Columns(Vec<Column>),
    Rows(Vec<Vec<Value>>),
    /// The end of a page: whether more may be left.
    End(Result<bool, DriverError>),
}

/// MySQL drops a result the client stops reading for `net_write_timeout`
/// seconds (60 by default). While paused it is raised to this, longer than
/// the app's idle close, and put back after.
const PAUSE_WRITE_TIMEOUT: u32 = 1200;

fn lost() -> DriverError {
    DriverError::connect("The connection was lost while a query was paused.")
}

impl MySqlSession {
    pub async fn connect(
        config: &ConnectionConfig,
        password: Option<&str>,
    ) -> Result<Self, DriverError> {
        Self::connect_now(config, password).await.map_err(|mut e| {
            // "Access denied … (using password: NO)" for a user who signs
            // in by certificate does not say what is missing.
            let no_password = password.is_none_or(str::is_empty);
            let no_cert = config.tls().cert_file.is_none_or(|c| c.trim().is_empty());
            if e.code.as_deref() == Some("1045") && no_password && no_cert {
                e.message.push_str(
                    ". No password and no client certificate were sent: add the password, or \
                     the certificate and key under Security if this user signs in with one",
                );
            }
            e
        })
    }

    async fn connect_now(
        config: &ConnectionConfig,
        password: Option<&str>,
    ) -> Result<Self, DriverError> {
        let base = OptsBuilder::default()
            .ip_or_hostname(config.host.as_deref().unwrap_or("localhost"))
            .tcp_port(config.port.unwrap_or(3306))
            .user(config.user.clone())
            .pass(password.map(str::to_owned))
            .db_name(config.database.clone())
            .prefer_socket(false)
            .wait_timeout(None);
        let (conn, opts, transport) = match mysql_tls::setup(config).await? {
            None => {
                let opts: Opts = base.into();
                (open(opts.clone()).await?, opts, Transport::Plain)
            }
            Some(tls) => {
                let opts: Opts = base.clone().ssl_opts(Some(tls.ssl.clone())).into();
                match dial(opts.clone(), CONNECT_WAIT).await? {
                    Ok(conn) => (conn, opts, tls.transport),
                    Err(e) if mysql_tls::not_offered(&e) => {
                        let mode = config.tls().mode;
                        if mode != olv_core::TlsMode::Prefer {
                            return Err(DriverError::connect(format!(
                                "the server does not offer TLS, and Security is set to {}. Turn \
                                 TLS on at the server, or set Security to Prefer or Off",
                                mode.label()
                            )));
                        }
                        // Prefer: plain only when the server has no TLS at
                        // all, never after a failed handshake.
                        let opts: Opts = base.into();
                        (open(opts.clone()).await?, opts, Transport::Plain)
                    }
                    Err(e) => {
                        let mut err = match mysql_tls::rustls_in(&e) {
                            Some(r) => DriverError::connect(tls.why.say(r)),
                            None => map_err(&e),
                        };
                        err.kind = ErrorKind::Connect;
                        return Err(err);
                    }
                }
            }
        };
        let mut session = Self {
            id: conn.id(),
            conn: Some(conn),
            opts,
            runtime: Handle::current(),
            paged: None,
            side: None,
            transport,
            read_only: config.is_read_only(),
        };
        if session.read_only {
            // Enforced by the server, not just the UI (MySQL 5.6.5+, MariaDB 10.0+).
            session.simple("SET SESSION TRANSACTION READ ONLY").await?;
        }
        if let Some(sql) = &config.init_sql {
            session.simple(sql).await?;
        }
        Ok(session)
    }

    /// A stored function may switch the session back to read write
    /// (`SET SESSION transaction_read_only = 0` inside it), so a read-only
    /// session says it again before each statement and each transaction.
    /// One statement cannot both switch and write: the switch counts from
    /// the next transaction. Errors are let go (an aborted transaction).
    async fn hold_read_only(&mut self) {
        if self.read_only {
            let _ = self.simple("SET SESSION TRANSACTION READ ONLY").await;
        }
    }

    /// The session's own connection (not available while paged).
    fn main(&mut self) -> Result<&mut Conn, DriverError> {
        self.conn.as_mut().ok_or_else(lost)
    }

    /// Where catalog questions go: the session's connection, or a side one
    /// while a paused query holds it.
    async fn catalog(&mut self) -> Result<&mut Conn, DriverError> {
        if self.conn.is_some() {
            return self.main();
        }
        if self.side.is_none() {
            let c = open(self.opts.clone()).await?;
            self.side = Some(c);
        }
        Ok(self.side.as_mut().expect("just set"))
    }

    async fn simple(&mut self, sql: &str) -> Result<(), DriverError> {
        self.main()?
            .query_drop(sql)
            .await
            .map_err(|e| map_err_at(&e, sql))
    }

    /// A catalog query with bound parameters (names are never pasted in).
    async fn bound(
        &mut self,
        sql: &str,
        params: (String, String),
    ) -> Result<Vec<Vec<Option<String>>>, DriverError> {
        let rows: Vec<mysql_async::Row> = self
            .catalog()
            .await?
            .exec(sql, params)
            .await
            .map_err(|e| map_err_at(&e, sql))?;
        Ok(rows
            .into_iter()
            .map(|r| r.unwrap().into_iter().map(text_of).collect())
            .collect())
    }

    async fn cell(&mut self, sql: &str) -> Result<Option<String>, DriverError> {
        Ok(self.bound_none(sql).await?.into_iter().next().flatten())
    }

    async fn bound_none(&mut self, sql: &str) -> Result<Vec<Option<String>>, DriverError> {
        let rows: Vec<mysql_async::Row> = self
            .catalog()
            .await?
            .query(sql)
            .await
            .map_err(|e| map_err_at(&e, sql))?;
        Ok(rows
            .into_iter()
            .next()
            .map(|r| r.unwrap().into_iter().map(text_of).collect())
            .unwrap_or_default())
    }

    /// Runs a small catalog query and returns its rows as strings.
    async fn rows(&mut self, sql: &str) -> Result<Vec<Vec<String>>, DriverError> {
        let rows: Vec<mysql_async::Row> = self
            .catalog()
            .await?
            .query(sql)
            .await
            .map_err(|e| map_err_at(&e, sql))?;
        Ok(rows
            .into_iter()
            .map(|r| {
                r.unwrap()
                    .into_iter()
                    .map(|v| match v {
                        mysql_async::Value::Bytes(b) => String::from_utf8_lossy(&b).into_owned(),
                        mysql_async::Value::NULL => String::new(),
                        other => format!("{other:?}"),
                    })
                    .collect()
            })
            .collect())
    }
}

#[async_trait]
impl Session for MySqlSession {
    fn transport(&self) -> Transport {
        self.transport
    }

    async fn namespaces(&mut self) -> Result<Option<Namespaces>, DriverError> {
        let current = self
            .rows("select database()")
            .await?
            .into_iter()
            .next()
            .and_then(|r| r.into_iter().next())
            .filter(|s| !s.is_empty() && s != "NULL");
        let all = self
            .rows(
                "select schema_name from information_schema.schemata \
                 where schema_name not in ('mysql', 'information_schema', 'performance_schema', 'sys') \
                 order by schema_name",
            )
            .await?
            .into_iter()
            .filter_map(|r| r.into_iter().next())
            .collect();
        Ok(Some(Namespaces {
            kind: NamespaceKind::Database,
            current,
            all,
        }))
    }

    /// `USE` on the session's own connection; the side connection (schema
    /// tree during a paused query) is dropped so it reopens on the new one.
    async fn use_namespace(&mut self, name: &str) -> Result<(), DriverError> {
        self.close_paged().await?;
        let sql = format!(
            "use {}",
            olv_sql::quote_ident(name, olv_sql::QuoteStyle::Backtick)
        );
        self.simple(&sql).await?;
        self.opts = OptsBuilder::from_opts(self.opts.clone())
            .db_name(Some(name.to_owned()))
            .into();
        self.side = None;
        Ok(())
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            transactions: true,
            cancel: true,
            explain: true,
            schemas: true,
        }
    }

    async fn execute(
        &mut self,
        sql: &str,
        sink: &mut dyn ResultSink,
    ) -> Result<Summary, DriverError> {
        self.close_paged().await?;
        self.hold_read_only().await;
        let started = Instant::now();
        let (opts, id) = (self.opts.clone(), self.id);
        let mut summary = Summary::default();

        let mut result = self
            .main()?
            .query_iter(sql)
            .await
            .map_err(|e| map_err_at(&e, sql))?;
        let columns = result.columns().unwrap_or_else(|| Vec::new().into());
        if columns.is_empty() {
            summary.rows_affected = Some(result.affected_rows());
        } else {
            sink.columns(
                columns
                    .iter()
                    .map(|c| Column::new(c.name_str(), type_name(c)))
                    .collect(),
            );
        }
        let kinds: Vec<Kind> = columns.iter().map(kind).collect();

        let mut batch: Vec<Vec<Value>> = Vec::with_capacity(BATCH);
        loop {
            let row = match result.next().await {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(e) => return Err(map_err_at(&e, sql)),
            };
            let values = row
                .unwrap()
                .into_iter()
                .enumerate()
                .map(|(i, v)| to_value(v, kinds.get(i).copied().unwrap_or(Kind::Text)))
                .collect();
            batch.push(values);
            summary.rows += 1;
            if batch.len() == BATCH && !sink.rows(std::mem::take(&mut batch)) {
                summary.stopped_early = true;
                break;
            }
        }
        let mut killed = false;
        if summary.stopped_early {
            // The rest must be read before the connection takes another
            // statement. Small leftovers drain fast; a big one gets the
            // server stopped first. The kill is awaited here: sent later, it
            // could land on the *next* statement instead.
            let deadline = Instant::now() + DRAIN_BEFORE_KILL;
            loop {
                if !killed && Instant::now() > deadline {
                    kill_query(opts.clone(), id).await;
                    killed = true;
                }
                match result.next().await {
                    Ok(Some(_)) => {}
                    _ => break,
                }
            }
        } else if !batch.is_empty() {
            sink.rows(batch);
        }
        drop(result);
        if killed {
            // If the query had already finished, the kill is still pending
            // on this connection: let a no-op take it.
            let _ = self.main()?.query_drop("DO 1").await;
        }

        // Warnings are MySQL's notices: show them in Messages.
        if let Ok(warnings) = self.rows("SHOW WARNINGS").await {
            summary.notices = warnings
                .into_iter()
                .filter(|w| w.len() >= 3)
                .map(|w| format!("{} {}: {}", w[0], w[1], w[2]))
                .collect();
        }
        summary.elapsed = started.elapsed();
        Ok(summary)
    }

    fn cancel_handle(&self) -> CancelHandle {
        let (opts, id, runtime) = (self.opts.clone(), self.id, self.runtime.clone());
        CancelHandle::new(move || {
            runtime.spawn(kill_query(opts.clone(), id));
        })
    }

    async fn begin(&mut self) -> Result<(), DriverError> {
        self.close_paged().await?;
        self.hold_read_only().await;
        self.simple("START TRANSACTION").await
    }
    async fn commit(&mut self) -> Result<(), DriverError> {
        self.close_paged().await?;
        self.simple("COMMIT").await
    }
    async fn rollback(&mut self) -> Result<(), DriverError> {
        self.close_paged().await?;
        self.simple("ROLLBACK").await
    }

    /// Reads the result a page at a time: the connection moves into a task
    /// that stops reading between pages (the server waits, its send buffer
    /// full) and resumes on request.
    async fn execute_paged(
        &mut self,
        sql: &str,
        page: usize,
        sink: &mut dyn ResultSink,
    ) -> Result<Summary, DriverError> {
        self.close_paged().await?;
        if !pageable(sql) {
            return self.execute(sql, sink).await;
        }
        self.hold_read_only().await;
        let started = Instant::now();
        let conn = self.conn.take().ok_or_else(lost)?;
        let (cmd_tx, cmd_rx) = mpsc::channel(1);
        let (tx, rx) = mpsc::channel(4);
        let task = tokio::spawn(page_task(
            conn,
            sql.to_owned(),
            page.max(1),
            tx,
            cmd_rx,
            self.opts.clone(),
        ));
        self.paged = Some(Paged { cmds: cmd_tx, task });
        let mut summary = Summary::default();
        let end = pump(rx, sink, &mut summary).await;
        self.settle(end, summary, started).await
    }

    async fn fetch_more(
        &mut self,
        n: usize,
        sink: &mut dyn ResultSink,
    ) -> Result<Summary, DriverError> {
        let started = Instant::now();
        let (tx, rx) = mpsc::channel(4);
        let asked = match &self.paged {
            Some(p) => p.cmds.send(Cmd::More(n.max(1), tx)).await.is_ok(),
            None => false,
        };
        if !asked {
            self.close_paged().await?;
            return Err(DriverError::query(
                "That query has finished: run it again to see more rows.",
            ));
        }
        let mut summary = Summary::default();
        let end = pump(rx, sink, &mut summary).await;
        self.settle(end, summary, started).await
    }

    async fn close_paged(&mut self) -> Result<(), DriverError> {
        let Some(p) = self.paged.take() else {
            return Ok(());
        };
        let _ = p.cmds.send(Cmd::Close).await; // fails when it already ended
        self.conn = Some(p.task.await.map_err(|_| lost())?);
        if let Some(side) = self.side.take() {
            let _ = side.disconnect().await;
        }
        Ok(())
    }

    async fn view_reads(&mut self) -> Result<Vec<(TableRef, TableRef)>, DriverError> {
        // VIEW_TABLE_USAGE is new in MySQL 8.0.13; older servers draw no view lines.
        let Ok(rows) = self
            .rows(&format!(
                "select u.view_schema, u.view_name, u.table_schema, u.table_name, coalesce(t.table_type, '') \
                 from information_schema.view_table_usage u \
                 left join information_schema.tables t \
                   on t.table_schema = u.table_schema and t.table_name = u.table_name \
                 where {} order by 1, 2, 3, 4",
                schema_filter().replace("table_schema", "u.view_schema")
            ))
            .await
        else {
            return Ok(Vec::new());
        };
        Ok(rows
            .into_iter()
            .map(|r| {
                let view = TableRef {
                    schema: Some(r[0].clone()),
                    name: r[1].clone(),
                    kind: TableKind::View,
                };
                let kind = if r[4].contains("VIEW") {
                    TableKind::View
                } else {
                    TableKind::Table
                };
                (
                    view,
                    TableRef {
                        schema: Some(r[2].clone()),
                        name: r[3].clone(),
                        kind,
                    },
                )
            })
            .collect())
    }

    async fn list_tables(&mut self) -> Result<Vec<TableRef>, DriverError> {
        let rows = self
            .rows(&format!(
                "select table_schema, table_name, table_type from information_schema.tables \
                 where {} order by table_schema, table_name",
                schema_filter()
            ))
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| TableRef {
                schema: Some(r[0].clone()),
                name: r[1].clone(),
                kind: if r[2].contains("VIEW") {
                    TableKind::View
                } else {
                    TableKind::Table
                },
            })
            .collect())
    }

    async fn list_columns(&mut self) -> Result<Vec<ColumnRef>, DriverError> {
        let rows = self
            .rows(&format!(
                "select table_schema, table_name, column_name, column_type \
                 from information_schema.columns where {} \
                 order by table_schema, table_name, ordinal_position",
                schema_filter()
            ))
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| ColumnRef {
                schema: Some(r[0].clone()),
                table: r[1].clone(),
                name: r[2].clone(),
                data_type: r[3].clone(),
            })
            .collect())
    }

    async fn table_ddl(&mut self, table: &TableRef) -> Result<String, DriverError> {
        // The server's own text: SHOW CREATE, column 2.
        let q = |n: &str| olv_sql::quote_ident(n, olv_sql::QuoteStyle::Backtick);
        let name = match &table.schema {
            Some(s) => format!("{}.{}", q(s), q(&table.name)),
            None => q(&table.name),
        };
        let what = match table.kind {
            TableKind::View => "VIEW",
            TableKind::Table => "TABLE",
        };
        let rows = self.rows(&format!("SHOW CREATE {what} {name}")).await?;
        match rows.into_iter().next().and_then(|r| r.into_iter().nth(1)) {
            Some(text) if !text.is_empty() => Ok(join_statements([text])),
            _ => Err(DriverError::query(format!("{} was not found.", table.name))),
        }
    }

    async fn table_stats(
        &mut self,
        only: Option<&TableRef>,
    ) -> Result<Vec<(TableRef, TableStats)>, DriverError> {
        // TABLE_ROWS is InnoDB's estimate; the lengths are its pages.
        let schema = match only.and_then(|t| t.schema.clone()) {
            Some(s) => s,
            None => self.cell("select database()").await?.unwrap_or_default(),
        };
        let filter = match only {
            Some(_) => "table_name = ?",
            None => "? = ''",
        };
        let rows = self
            .bound(
                &format!(
                    "select table_name, table_rows, data_length, index_length \
                     from information_schema.tables \
                     where table_schema = ? and table_type = 'BASE TABLE' and {filter} \
                     order by table_name"
                ),
                (
                    schema.clone(),
                    only.map(|t| t.name.clone()).unwrap_or_default(),
                ),
            )
            .await?;
        let num = |v: &Option<String>| v.as_deref().and_then(|s| s.parse::<u64>().ok());
        Ok(rows
            .iter()
            .map(|r| {
                (
                    TableRef {
                        schema: Some(schema.clone()),
                        name: r[0].clone().unwrap_or_default(),
                        kind: TableKind::Table,
                    },
                    TableStats {
                        rows: num(&r[1]),
                        data_bytes: num(&r[2]),
                        index_bytes: num(&r[3]),
                    },
                )
            })
            .collect())
    }

    async fn referencing(&mut self, table: &TableRef) -> Result<Vec<Incoming>, DriverError> {
        let schema = match &table.schema {
            Some(s) => s.clone(),
            None => self.cell("select database()").await?.unwrap_or_default(),
        };
        let rows = self
            .bound(
                "select table_schema, table_name, constraint_name, column_name, \
                        referenced_column_name \
                 from information_schema.key_column_usage \
                 where referenced_table_schema = ? and referenced_table_name = ? \
                 order by table_schema, table_name, constraint_name, ordinal_position",
                (schema.clone(), table.name.clone()),
            )
            .await?;
        let mut out: Vec<Incoming> = Vec::new();
        for r in rows {
            let (s, t, c) = (
                r[0].clone().unwrap_or_default(),
                r[1].clone().unwrap_or_default(),
                r[2].clone().unwrap_or_default(),
            );
            let same = out.last().is_some_and(|i| {
                i.table.schema.as_deref() == Some(s.as_str())
                    && i.table.name == t
                    && i.key.name == c
            });
            if !same {
                out.push(Incoming {
                    table: TableRef {
                        schema: Some(s),
                        name: t,
                        kind: TableKind::Table,
                    },
                    key: ForeignKey {
                        name: c,
                        columns: Vec::new(),
                        ref_schema: Some(schema.clone()),
                        ref_table: table.name.clone(),
                        ref_columns: Vec::new(),
                    },
                });
            }
            let k = &mut out.last_mut().expect("pushed above").key;
            k.columns.push(r[3].clone().unwrap_or_default());
            k.ref_columns.push(r[4].clone().unwrap_or_default());
        }
        Ok(out)
    }

    async fn describe_table(&mut self, table: &TableRef) -> Result<TableDetail, DriverError> {
        let schema = match &table.schema {
            Some(s) => s.clone(),
            None => self.cell("select database()").await?.unwrap_or_default(),
        };
        let key = (schema.clone(), table.name.clone());
        let mut detail = TableDetail::default();

        for r in self
            .bound(
                "select column_name, column_type, is_nullable, column_default, column_key, \
                        column_comment, extra \
                 from information_schema.columns where table_schema = ? and table_name = ? \
                 order by ordinal_position",
                key.clone(),
            )
            .await?
        {
            detail.columns.push(ColumnInfo {
                name: r[0].clone().unwrap_or_default(),
                data_type: r[1].clone().unwrap_or_default(),
                nullable: r[2].as_deref() == Some("YES"),
                // MariaDB prints a NULL default as the word NULL.
                default: r[3].clone().filter(|d| d != "NULL"),
                primary_key: r[4].as_deref() == Some("PRI"),
                comment: r[5].clone().filter(|c| !c.is_empty()),
                extra: r[6].clone().filter(|e| !e.is_empty()),
            });
        }

        // Views say "VIEW" here; only a real comment counts.
        detail.comment = self
            .bound(
                "select table_comment from information_schema.tables \
                 where table_schema = ? and table_name = ? and table_type <> 'VIEW'",
                key.clone(),
            )
            .await?
            .into_iter()
            .next()
            .and_then(|r| r.into_iter().next().flatten())
            .filter(|c| !c.is_empty());

        // CHECK_CONSTRAINTS: MySQL 8.0.16+, MariaDB 10.2+. Older servers
        // have none to show.
        if let Ok(rows) = self
            .bound(
                "select cc.constraint_name, cc.check_clause \
                 from information_schema.check_constraints cc \
                 join information_schema.table_constraints tc \
                   on tc.constraint_schema = cc.constraint_schema \
                  and tc.constraint_name = cc.constraint_name \
                  and tc.constraint_type = 'CHECK' \
                 where tc.table_schema = ? and tc.table_name = ? \
                 order by cc.constraint_name",
                key.clone(),
            )
            .await
        {
            for r in rows {
                detail.checks.push(CheckInfo {
                    name: r[0].clone().unwrap_or_default(),
                    expr: r[1].clone().unwrap_or_default(),
                });
            }
        }

        for r in self
            .bound(
                "select index_name, non_unique, column_name from information_schema.statistics \
                 where table_schema = ? and table_name = ? \
                 order by index_name <> 'PRIMARY', index_name, seq_in_index",
                key.clone(),
            )
            .await?
        {
            let name = r[0].clone().unwrap_or_default();
            let column = r[2].clone().unwrap_or_else(|| "(expression)".into());
            match detail.indexes.last_mut() {
                Some(last) if last.name == name => last.columns.push(column),
                _ => detail.indexes.push(IndexInfo {
                    primary: name == "PRIMARY",
                    unique: r[1].as_deref() == Some("0"),
                    name,
                    columns: vec![column],
                }),
            }
        }

        for r in self
            .bound(
                "select constraint_name, column_name, referenced_table_schema, \
                        referenced_table_name, referenced_column_name \
                 from information_schema.key_column_usage \
                 where table_schema = ? and table_name = ? and referenced_table_name is not null \
                 order by constraint_name, ordinal_position",
                key,
            )
            .await?
        {
            let name = r[0].clone().unwrap_or_default();
            let (from, to) = (
                r[1].clone().unwrap_or_default(),
                r[4].clone().unwrap_or_default(),
            );
            match detail.foreign_keys.last_mut() {
                Some(last) if last.name == name => {
                    last.columns.push(from);
                    last.ref_columns.push(to);
                }
                _ => detail.foreign_keys.push(ForeignKey {
                    name,
                    columns: vec![from],
                    ref_schema: r[2].clone(),
                    ref_table: r[3].clone().unwrap_or_default(),
                    ref_columns: vec![to],
                }),
            }
        }
        Ok(detail)
    }

    async fn routines(&mut self) -> Result<Option<Vec<Routine>>, DriverError> {
        let rows = self
            .rows(
                "select r.routine_schema, r.routine_name, r.routine_type, \
                        coalesce(r.dtd_identifier, ''), r.is_deterministic, r.security_type, \
                        coalesce(r.definer, ''), \
                        coalesce((select group_concat(concat_ws(' ', \
                              if(r.routine_type = 'PROCEDURE', p.parameter_mode, null), \
                              p.parameter_name, p.dtd_identifier) \
                            order by p.ordinal_position separator ', ') \
                          from information_schema.parameters p \
                          where p.specific_schema = r.routine_schema \
                            and p.specific_name = r.routine_name \
                            and p.routine_type = r.routine_type and p.ordinal_position > 0), '') \
                 from information_schema.routines r where r.routine_schema = database() \
                 order by r.routine_name, r.routine_type",
            )
            .await?;
        Ok(Some(
            rows.into_iter()
                .map(|r| {
                    let proc = r[2].eq_ignore_ascii_case("PROCEDURE");
                    Routine {
                        schema: Some(r[0].clone()),
                        name: r[1].clone(),
                        args: r[7].clone(),
                        returns: r[3].clone(),
                        kind: if proc { RoutineKind::Procedure } else { RoutineKind::Function },
                        language: "SQL".into(),
                        key: format!("{}\u{1f}{}\u{1f}{}", r[0], r[2], r[1]),
                        extension: false,
                        volatility: Some(if r[4] == "YES" { "Deterministic" } else { "Not deterministic" }.into()),
                        security_definer: r[5].eq_ignore_ascii_case("DEFINER"),
                        owner: (!r[6].is_empty()).then(|| r[6].clone()),
                    }
                })
                .collect(),
        ))
    }

    async fn routine_source(&mut self, routine: &Routine) -> Result<Option<String>, DriverError> {
        let q = |n: &str| olv_sql::quote_ident(n, olv_sql::QuoteStyle::Backtick);
        let what = if routine.kind == RoutineKind::Procedure { "PROCEDURE" } else { "FUNCTION" };
        let name = match &routine.schema {
            Some(s) => format!("{}.{}", q(s), q(&routine.name)),
            None => q(&routine.name),
        };
        match self.rows(&format!("SHOW CREATE {what} {name}")).await {
            // Column 3 is NULL (empty here) when this account may not read it.
            Ok(rows) => match rows.into_iter().next() {
                Some(r) => Ok(r.get(2).filter(|t| !t.is_empty()).cloned()),
                None => Err(DriverError::query(format!("{} is not there any more.", routine.signature()))),
            },
            Err(e) if e.message.contains("does not exist") => {
                Err(DriverError::query(format!("{} is not there any more.", routine.signature())))
            }
            Err(e) => Err(e),
        }
    }

    async fn triggers(&mut self, table: &TableRef) -> Result<Option<Vec<TriggerInfo>>, DriverError> {
        let schema = match &table.schema {
            Some(s) => s.clone(),
            None => self.cell("select database()").await?.unwrap_or_default(),
        };
        let rows = self
            .bound(
                "select trigger_name, action_timing, event_manipulation, action_orientation, \
                        action_statement \
                 from information_schema.triggers \
                 where event_object_schema = ? and event_object_table = ? \
                 order by action_timing, event_manipulation, action_order",
                (schema, table.name.clone()),
            )
            .await?;
        let q = |n: &str| olv_sql::quote_ident(n, olv_sql::QuoteStyle::Backtick);
        Ok(Some(
            rows.into_iter()
                .map(|r| {
                    let t = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
                    let (name, timing, event, level, body) = (t(0), t(1), t(2), t(3), t(4));
                    TriggerInfo {
                        source: format!(
                            "CREATE TRIGGER {} {timing} {event} ON {} FOR EACH {level}\n{body}",
                            q(&name),
                            q(&table.name)
                        ),
                        name,
                        timing: sentence_case(&timing),
                        events: sentence_case(&event),
                        level: sentence_case(&level),
                        calls: None,
                        enabled: true,
                    }
                })
                .collect(),
        ))
    }

    async fn roles(&mut self) -> Result<Option<Vec<RoleInfo>>, DriverError> {
        let rows = self
            .rows(
                "select user, host, account_locked, super_priv, create_priv, create_user_priv, \
                        cast(max_user_connections as char) \
                 from mysql.user \
                 where user not in ('mysql.sys', 'mysql.session', 'mysql.infoschema', 'mariadb.sys') \
                 order by user, host",
            )
            .await?;
        // Roles granted to accounts (MySQL 8); older servers have no such table.
        let edges = self
            .rows("select to_user, to_host, from_user, from_host from mysql.role_edges")
            .await
            .unwrap_or_default();
        Ok(Some(
            rows.into_iter()
                .map(|r| {
                    let name = format!("{}@{}", r[0], r[1]);
                    let member_of = edges
                        .iter()
                        .filter(|e| e[0] == r[0] && e[1] == r[1])
                        .map(|e| format!("{}@{}", e[2], e[3]))
                        .collect();
                    RoleInfo {
                        name,
                        can_login: !r[2].eq_ignore_ascii_case("Y"),
                        superuser: r[3].eq_ignore_ascii_case("Y"),
                        create_db: r[4].eq_ignore_ascii_case("Y"),
                        create_role: r[5].eq_ignore_ascii_case("Y"),
                        member_of,
                        conn_limit: r[6].parse::<i64>().ok().filter(|n| *n > 0),
                        valid_until: None,
                    }
                })
                .collect(),
        ))
    }

    async fn whoami(&mut self) -> Result<Option<Role>, DriverError> {
        // "dev@%": the account as the server matched it.
        let name = self
            .cell("select current_user()")
            .await?
            .unwrap_or_default();
        let (user, host) = name.rsplit_once('@').unwrap_or((&name, "%"));
        let grantee = format!("'{user}'@'{host}'");
        let superuser = self
            .bound(
                "select count(*) from information_schema.user_privileges \
                 where grantee = ? and privilege_type = ?",
                (grantee, "SUPER".to_owned()),
            )
            .await?
            .first()
            .and_then(|r| r[0].clone())
            .is_some_and(|n| n != "0");
        Ok(Some(Role { name, superuser }))
    }

    async fn server_version(&mut self) -> Result<String, DriverError> {
        let v = self.rows("select version()").await?;
        let v = v
            .first()
            .and_then(|r| r.first())
            .cloned()
            .unwrap_or_default();
        // MariaDB reports e.g. "11.4.4-MariaDB-ubu2404".
        Ok(match v.find("-MariaDB") {
            Some(i) => format!("MariaDB {}", &v[..i]),
            None => format!("MySQL {v}"),
        })
    }
}

/// Leftover rows are read for this long before the server is told to stop.
const DRAIN_BEFORE_KILL: Duration = Duration::from_secs(1);

impl MySqlSession {
    /// After a page: keep the query paused when rows may be left, else
    /// take the connection back.
    async fn settle(
        &mut self,
        end: Result<bool, DriverError>,
        mut summary: Summary,
        started: Instant,
    ) -> Result<Summary, DriverError> {
        summary.elapsed = started.elapsed();
        match end {
            Ok(true) if !summary.stopped_early => {
                summary.more = true;
                Ok(summary)
            }
            Ok(_) => {
                self.close_paged().await?;
                Ok(summary)
            }
            Err(e) => {
                let _ = self.close_paged().await;
                Err(e)
            }
        }
    }
}

/// Feeds one page into `sink`. When the sink stops, the receiver is
/// dropped, which ends the task's reading.
async fn pump(
    mut rx: mpsc::Receiver<Msg>,
    sink: &mut dyn ResultSink,
    summary: &mut Summary,
) -> Result<bool, DriverError> {
    while let Some(msg) = rx.recv().await {
        match msg {
            Msg::Columns(c) => sink.columns(c),
            Msg::Rows(r) => {
                summary.rows += r.len() as u64;
                if !sink.rows(r) {
                    summary.stopped_early = true;
                    return Ok(false);
                }
            }
            Msg::End(end) => return end,
        }
    }
    Err(DriverError::query("The query stopped unexpectedly."))
}

/// Runs a paged query on `conn`: sends pages on request, then stops the
/// rest (drain, or KILL QUERY when it is big) and hands `conn` back.
async fn page_task(
    mut conn: Conn,
    sql: String,
    page: usize,
    first: mpsc::Sender<Msg>,
    mut cmds: mpsc::Receiver<Cmd>,
    opts: Opts,
) -> Conn {
    let id = conn.id();
    let raised = conn
        .query_drop(format!(
            "SET @olv_nwt := @@SESSION.net_write_timeout, \
             SESSION net_write_timeout = {PAUSE_WRITE_TIMEOUT}"
        ))
        .await
        .is_ok();
    let mut killed = false;
    {
        let mut result = match conn.query_iter(sql.as_str()).await {
            Ok(r) => r,
            Err(e) => {
                let _ = first.send(Msg::End(Err(map_err_at(&e, &sql)))).await;
                return restore_write_timeout(conn, raised).await;
            }
        };
        let columns = result.columns().unwrap_or_else(|| Vec::new().into());
        let _ = first
            .send(Msg::Columns(
                columns
                    .iter()
                    .map(|c| Column::new(c.name_str(), type_name(c)))
                    .collect(),
            ))
            .await;
        let kinds: Vec<Kind> = columns.iter().map(kind).collect();
        let (mut n, mut reply) = (page, first);
        // Whether the server still has rows for us.
        let left = loop {
            let sent = send_page(&mut result, &kinds, n, &reply, &sql).await;
            let (more, gone) = match &sent {
                Ok(p) => (p.full, p.gone),
                Err(_) => (false, false), // the result ended with the error
            };
            let _ = reply.send(Msg::End(sent.map(|p| p.full))).await;
            if !more {
                break gone;
            }
            match cmds.recv().await {
                Some(Cmd::More(k, tx)) => (n, reply) = (k, tx),
                _ => break true, // closed while paused
            }
        };
        if left {
            // The rest must be read before the connection takes another
            // statement: briefly, then the server is told to stop.
            let deadline = Instant::now() + DRAIN_BEFORE_KILL;
            loop {
                if !killed && Instant::now() > deadline {
                    kill_query(opts.clone(), id).await;
                    killed = true;
                }
                match result.next().await {
                    Ok(Some(_)) => {}
                    _ => break,
                }
            }
        }
    }
    if killed {
        let _ = conn.query_drop("DO 1").await;
    }
    restore_write_timeout(conn, raised).await
}

async fn restore_write_timeout(mut conn: Conn, raised: bool) -> Conn {
    if raised {
        let _ = conn
            .query_drop("SET SESSION net_write_timeout = @olv_nwt")
            .await;
    }
    conn
}

struct PageSent {
    /// All `n` rows came: more may be left.
    full: bool,
    /// The receiver went away mid-page (rows may be left).
    gone: bool,
}

async fn send_page(
    result: &mut mysql_async::QueryResult<'_, '_, mysql_async::TextProtocol>,
    kinds: &[Kind],
    n: usize,
    tx: &mpsc::Sender<Msg>,
    sql: &str,
) -> Result<PageSent, DriverError> {
    let mut batch: Vec<Vec<Value>> = Vec::with_capacity(BATCH);
    let mut sent = 0usize;
    while sent < n {
        let row = match result.next().await {
            Ok(Some(row)) => row,
            Ok(None) => break,
            Err(e) => return Err(map_err_at(&e, sql)),
        };
        batch.push(
            row.unwrap()
                .into_iter()
                .enumerate()
                .map(|(i, v)| to_value(v, kinds.get(i).copied().unwrap_or(Kind::Text)))
                .collect(),
        );
        sent += 1;
        if batch.len() == BATCH
            && tx
                .send(Msg::Rows(std::mem::take(&mut batch)))
                .await
                .is_err()
        {
            return Ok(PageSent {
                full: false,
                gone: true,
            });
        }
    }
    if !batch.is_empty() && tx.send(Msg::Rows(batch)).await.is_err() {
        return Ok(PageSent {
            full: false,
            gone: true,
        });
    }
    Ok(PageSent {
        full: sent == n,
        gone: false,
    })
}

/// Opens a connection, giving the whole sign-in 10 s: a host that takes
/// the socket and then says nothing must not hang the app.
async fn open(opts: Opts) -> Result<Conn, DriverError> {
    open_within(opts, CONNECT_WAIT).await
}

async fn open_within(opts: Opts, wait: Duration) -> Result<Conn, DriverError> {
    dial(opts, wait).await?.map_err(|e| {
        let mut err = map_err(&e);
        err.kind = ErrorKind::Connect;
        err
    })
}

/// Connects, giving the driver's own error back (TLS needs a closer look);
/// the outer error is a server that never answered.
///
/// `localhost` dials 127.0.0.1 first and ::1 only when that is refused:
/// Windows tries ::1 first, and a refused ::1 costs 2 s (Docker publishes
/// on 127.0.0.1 only). The TLS name stays "localhost" (set in mysql_tls).
async fn dial(opts: Opts, wait: Duration) -> Result<Result<Conn, mysql_async::Error>, DriverError> {
    if opts.ip_or_hostname().eq_ignore_ascii_case("localhost") {
        let at = |ip: &str| -> Opts {
            OptsBuilder::from_opts(opts.clone())
                .ip_or_hostname(ip)
                .into()
        };
        return match dial_once(at("127.0.0.1"), wait).await? {
            Err(e) if refused(&e) => dial_once(at("::1"), wait).await,
            r => Ok(r),
        };
    }
    dial_once(opts, wait).await
}

fn refused(e: &mysql_async::Error) -> bool {
    matches!(
        e,
        mysql_async::Error::Io(mysql_async::IoError::Io(io))
            if io.kind() == std::io::ErrorKind::ConnectionRefused
    )
}

async fn dial_once(
    opts: Opts,
    wait: Duration,
) -> Result<Result<Conn, mysql_async::Error>, DriverError> {
    let at = format!("{}:{}", opts.ip_or_hostname(), opts.tcp_port());
    tokio::time::timeout(wait, Conn::new(opts))
        .await
        .map_err(|_| {
            DriverError::connect(format!(
                "{at} took the connection but did not answer within {} s. \
                 Is it a MySQL or MariaDB server, and is the port right?",
                wait.as_secs()
            ))
        })
}

/// TLS for MySQL and MariaDB, from the connection's Security setting.
///
/// mysql_async builds the rustls config itself, so two of its gaps are
/// worked around here: it needs a process-wide crypto provider (ring, as
/// the rest of the app), and its "skip the name check" looks for text that
/// rustls 0.23 no longer prints. So Verify CA first learns a name the
/// certificate is for (a short TLS handshake that stops at the
/// certificate), then connects fully verified against that name: the CA is
/// checked on the real connection, never trusted from the probe.
mod mysql_tls {
    use std::sync::Arc;
    use std::time::Duration;

    use mysql_async::{ClientIdentity, SslOpts};
    use olv_core::{ConnectionConfig, TlsMode};
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, ServerName};
    use rustls::{CertificateError, ClientConfig, RootCertStore};

    use crate::tls::{Explain, TlsFiles};
    use crate::{DriverError, Transport};

    pub(super) struct Tls {
        pub ssl: SslOpts,
        pub why: Explain,
        pub transport: Transport,
    }

    pub(super) async fn setup(config: &ConnectionConfig) -> Result<Option<Tls>, DriverError> {
        let tls = config.tls();
        if tls.mode == TlsMode::Off {
            return Ok(None);
        }
        // mysql_async calls ClientConfig::builder(), which needs this.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let files = crate::tls::files(&tls)?;
        let host = config.tls_server_name();
        let why = Explain {
            host: host.clone(),
            ca_file: tls.ca_file.clone().filter(|f| !f.trim().is_empty()),
            cert_file: tls.cert_file.clone().filter(|f| !f.trim().is_empty()),
        };
        // The same CAs as PostgreSQL: the CA file, else this PC's store.
        let roots: Vec<Vec<u8>> = match &files.ca {
            Some(pem) => vec![pem.clone()],
            None => files.this_pc.clone(),
        };
        let name = match tls.mode {
            TlsMode::VerifyCa => {
                let dialled = config.host.as_deref().unwrap_or("localhost");
                let port = config.port.unwrap_or(3306);
                name_on_certificate(dialled, port, &files)
                    .await
                    .unwrap_or(host)
            }
            _ => host,
        };
        let mut ssl = SslOpts::default()
            .with_root_certs(roots.into_iter().map(Into::into).collect())
            // Only the CAs above when checking; mysql_async refuses an empty
            // list even when it checks nothing (Prefer, Require).
            .with_disable_built_in_roots(tls.mode.checks_ca())
            .with_danger_tls_hostname_override(Some(name))
            .with_client_identity(
                files
                    .identity
                    .map(|(cert, key)| ClientIdentity::new(cert.into(), key.into())),
            );
        if !tls.mode.checks_ca() {
            ssl = ssl.with_danger_accept_invalid_certs(true);
        }
        Ok(Some(Tls {
            ssl,
            why,
            transport: Transport::Tls {
                verified: tls.mode.checks_ca(),
            },
        }))
    }

    /// The server has no TLS at all (it did not offer it in its greeting).
    pub(super) fn not_offered(e: &mysql_async::Error) -> bool {
        matches!(
            e,
            mysql_async::Error::Driver(mysql_async::DriverError::NoClientSslFlagFromServer)
        )
    }

    pub(super) fn rustls_in(e: &mysql_async::Error) -> Option<&rustls::Error> {
        use mysql_async::{IoError, TlsError};
        match e {
            mysql_async::Error::Io(IoError::Tls(TlsError::Tls(r))) => Some(r),
            mysql_async::Error::Io(IoError::Io(io)) => crate::tls::find_rustls(io),
            other => crate::tls::find_rustls(other),
        }
    }

    /// A name on the server's certificate, when it chains to a trusted CA.
    /// Greets the server, asks for TLS and checks the certificate against a
    /// name it cannot have: the refusal lists the names it does have. Sends
    /// nothing else; `None` on any trouble (the real connect says why).
    pub(super) async fn name_on_certificate(
        host: &str,
        port: u16,
        files: &TlsFiles,
    ) -> Option<String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut roots = RootCertStore::empty();
        match &files.ca {
            Some(pem) => {
                let certs = CertificateDer::pem_slice_iter(pem).filter_map(Result::ok);
                roots.add_parsable_certificates(certs);
            }
            None => {
                let certs = files
                    .this_pc
                    .iter()
                    .map(|d| CertificateDer::from(d.clone()));
                roots.add_parsable_certificates(certs);
            }
        }
        let config = ClientConfig::builder_with_provider(crate::tls::ring())
            .with_safe_default_protocol_versions()
            .ok()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        // As `dial`: localhost is 127.0.0.1 here (a probe that fails only
        // means the real connect checks the plain host name).
        let host = if host.eq_ignore_ascii_case("localhost") {
            "127.0.0.1"
        } else {
            host
        };
        let probe = async {
            let mut sock = tokio::net::TcpStream::connect((host, port)).await.ok()?;
            // The server speaks first: one packet (3-byte length, sequence).
            let mut head = [0u8; 4];
            sock.read_exact(&mut head).await.ok()?;
            let len = u32::from_le_bytes([head[0], head[1], head[2], 0]) as usize;
            let mut greeting = vec![0u8; len];
            sock.read_exact(&mut greeting).await.ok()?;
            if greeting.first() == Some(&0xff) {
                return None; // an error packet, e.g. this host is blocked
            }
            // SSLRequest: capabilities (LONG_PASSWORD, PROTOCOL_41, SSL,
            // SECURE_CONNECTION), max packet size, utf8mb4, 23 zero bytes.
            let caps: u32 = 0x1 | 0x200 | 0x800 | 0x8000;
            let mut req = vec![32, 0, 0, 1];
            req.extend(caps.to_le_bytes());
            req.extend((16u32 << 20).to_le_bytes());
            req.push(45);
            req.extend([0u8; 23]);
            sock.write_all(&req).await.ok()?;
            let nobody = ServerName::try_from("olvanthe.invalid").ok()?;
            let err = tokio_rustls::TlsConnector::from(Arc::new(config))
                .connect(nobody, sock)
                .await
                .err()?;
            match crate::tls::find_rustls(&err)? {
                rustls::Error::InvalidCertificate(CertificateError::NotValidForNameContext {
                    presented,
                    ..
                }) => crate::tls::a_name_on_it(presented),
                _ => None,
            }
        };
        tokio::time::timeout(Duration::from_secs(5), probe)
            .await
            .ok()
            .flatten()
    }
}

const CONNECT_WAIT: Duration = Duration::from_secs(10);

/// MySQL cancels from a second connection: `KILL QUERY <id>`.
async fn kill_query(opts: Opts, id: u32) {
    if let Ok(mut side) = open(opts).await {
        let _ = side.query_drop(format!("KILL QUERY {id}")).await;
        let _ = side.disconnect().await;
    }
}

/// A catalog cell as text (`None` for SQL NULL).
fn text_of(v: mysql_async::Value) -> Option<String> {
    use mysql_async::Value as M;
    match v {
        M::NULL => None,
        M::Bytes(b) => Some(String::from_utf8_lossy(&b).into_owned()),
        M::Int(i) => Some(i.to_string()),
        M::UInt(u) => Some(u.to_string()),
        other => Some(format!("{other:?}")),
    }
}

/// The current database when one is chosen, otherwise every user schema.
fn schema_filter() -> &'static str {
    "(database() is null and table_schema not in \
     ('mysql', 'information_schema', 'performance_schema', 'sys')) \
     or table_schema = database()"
}

/// How a column's text should become a [`Value`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Int,
    Float,
    Bool,
    Binary,
    Text,
}

fn kind(c: &mysql_async::Column) -> Kind {
    use ColumnType::*;
    match c.column_type() {
        MYSQL_TYPE_TINY if c.column_length() == 1 => Kind::Bool,
        MYSQL_TYPE_TINY | MYSQL_TYPE_SHORT | MYSQL_TYPE_LONG | MYSQL_TYPE_INT24
        | MYSQL_TYPE_LONGLONG | MYSQL_TYPE_YEAR => Kind::Int,
        MYSQL_TYPE_FLOAT | MYSQL_TYPE_DOUBLE => Kind::Float,
        MYSQL_TYPE_TINY_BLOB
        | MYSQL_TYPE_MEDIUM_BLOB
        | MYSQL_TYPE_LONG_BLOB
        | MYSQL_TYPE_BLOB
        | MYSQL_TYPE_STRING
        | MYSQL_TYPE_VAR_STRING
        | MYSQL_TYPE_VARCHAR
        | MYSQL_TYPE_GEOMETRY
            if c.character_set() == BINARY_CHARSET =>
        {
            Kind::Binary
        }
        MYSQL_TYPE_BIT => Kind::Binary,
        _ => Kind::Text,
    }
}

/// A readable type name for the grid header (decimals stay text: no
/// precision is lost, and the grid still right-aligns them).
fn type_name(c: &mysql_async::Column) -> &'static str {
    use ColumnType::*;
    let unsigned = c.flags().contains(ColumnFlags::UNSIGNED_FLAG);
    match c.column_type() {
        MYSQL_TYPE_TINY if c.column_length() == 1 => "tinyint(1)",
        MYSQL_TYPE_TINY => "tinyint",
        MYSQL_TYPE_SHORT => "smallint",
        MYSQL_TYPE_INT24 => "mediumint",
        MYSQL_TYPE_LONG => {
            if unsigned {
                "int unsigned"
            } else {
                "int"
            }
        }
        MYSQL_TYPE_LONGLONG => {
            if unsigned {
                "bigint unsigned"
            } else {
                "bigint"
            }
        }
        MYSQL_TYPE_FLOAT => "float",
        MYSQL_TYPE_DOUBLE => "double",
        MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => "decimal",
        MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => "date",
        MYSQL_TYPE_TIME | MYSQL_TYPE_TIME2 => "time",
        MYSQL_TYPE_DATETIME | MYSQL_TYPE_DATETIME2 => "datetime",
        MYSQL_TYPE_TIMESTAMP | MYSQL_TYPE_TIMESTAMP2 => "timestamp",
        MYSQL_TYPE_YEAR => "year",
        MYSQL_TYPE_JSON => "json",
        MYSQL_TYPE_ENUM => "enum",
        MYSQL_TYPE_SET => "set",
        MYSQL_TYPE_BIT => "bit",
        MYSQL_TYPE_GEOMETRY => "geometry",
        MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB | MYSQL_TYPE_BLOB => {
            if c.character_set() == BINARY_CHARSET {
                "blob"
            } else {
                "text"
            }
        }
        MYSQL_TYPE_STRING => {
            if c.character_set() == BINARY_CHARSET {
                "binary"
            } else {
                "char"
            }
        }
        MYSQL_TYPE_VAR_STRING | MYSQL_TYPE_VARCHAR => {
            if c.character_set() == BINARY_CHARSET {
                "varbinary"
            } else {
                "varchar"
            }
        }
        _ => "",
    }
}

fn to_value(v: mysql_async::Value, kind: Kind) -> Value {
    use mysql_async::Value as M;
    match v {
        M::NULL => Value::Null,
        M::Int(i) => Value::Int(i),
        M::UInt(u) => i64::try_from(u).map_or_else(|_| Value::Text(u.to_string()), Value::Int),
        M::Float(f) => Value::Float(f as f64),
        M::Double(f) => Value::Float(f),
        M::Bytes(b) => match kind {
            Kind::Binary => Value::Bytes(b),
            _ => {
                let s = String::from_utf8_lossy(&b);
                match kind {
                    Kind::Int => s
                        .parse()
                        .map(Value::Int)
                        .unwrap_or_else(|_| Value::Text(s.into_owned())),
                    Kind::Float => s
                        .parse()
                        .map(Value::Float)
                        .unwrap_or_else(|_| Value::Text(s.into_owned())),
                    Kind::Bool => Value::Bool(s != "0"),
                    _ => Value::Text(s.into_owned()),
                }
            }
        },
        // The text protocol sends dates as bytes; these only come from the
        // binary protocol, but keep them readable anyway.
        other => Value::Text(format!("{other:?}")),
    }
}

/// Server error codes that mean this session is gone.
const LOST: &[u16] = &[
    1053, // server shutdown in progress
    1927, // connection was killed
    2006, // server has gone away
    2013, // lost connection during query
    4031, // disconnected for inactivity (MySQL 8)
];

fn map_err(e: &mysql_async::Error) -> DriverError {
    map_err_at(e, "")
}

/// Maps a driver error; `sql` lets a syntax error point at its spot.
fn map_err_at(e: &mysql_async::Error, sql: &str) -> DriverError {
    match e {
        mysql_async::Error::Server(s) => {
            if s.code == 1317 {
                return DriverError::cancelled(); // query execution was interrupted
            }
            let mut err = DriverError::query(s.message.clone());
            err.code = Some(s.code.to_string());
            if LOST.contains(&s.code) {
                err.kind = ErrorKind::Connect;
            }
            err.position = syntax_position(&s.message, sql);
            err
        }
        mysql_async::Error::Io(_) | mysql_async::Error::Driver(_) => {
            DriverError::connect(format!("The connection to the server was lost: {e}"))
        }
        other => DriverError::query(other.to_string()),
    }
}

/// MySQL says where a syntax error is only as `near '<rest>' at line N`:
/// find that text in the statement and return its character offset.
pub(crate) fn syntax_position(message: &str, sql: &str) -> Option<usize> {
    if sql.is_empty() {
        return None;
    }
    let start = message.find("near '")? + "near '".len();
    let end = message.rfind("' at line")?;
    let near = message.get(start..end)?;
    let byte = if near.is_empty() {
        sql.trim_end().len() // "near ''": the statement ended too soon
    } else {
        sql.find(near)?
    };
    Some(sql[..byte].chars().count())
}

#[cfg(test)]
mod tests {
    //! Live tests run when `OLV_TEST_MYSQL` (and/or `OLV_TEST_MARIADB`) is
    //! set, e.g. `mysql://dev:secret@10.0.0.5:3306/db_lab`. They create one
    //! small table and drop it again.
    use super::*;
    use olv_core::{Engine, Environment};

    /// A host that takes the socket and never greets: the connect gives up.
    #[tokio::test]
    async fn a_silent_server_times_out() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hold = tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                let (sock, _) = listener.accept().await.unwrap();
                held.push(sock);
            }
        });
        let opts: Opts = OptsBuilder::default()
            .ip_or_hostname("127.0.0.1")
            .tcp_port(port)
            .user(Some("x"))
            .into();
        let r = tokio::time::timeout(
            Duration::from_secs(30),
            open_within(opts, Duration::from_secs(1)),
        )
        .await
        .expect("connect must give up on its own");
        let Err(e) = r else {
            panic!("no server, no session")
        };
        assert_eq!(e.kind, ErrorKind::Connect);
        assert!(
            e.message.contains("did not answer within 1 s"),
            "{}",
            e.message
        );
        hold.abort();
    }

    /// Pen test (security review 2026-12-29): MySQL and MariaDB RUN the text
    /// inside `/*! … */` and `/*M! … */`. A read-only Prod connection must not
    /// be talked out of read-only, or into a write, by text in such comments.
    #[tokio::test]
    async fn pentest_read_only_holds_against_executable_comments() {
        let Some((cfg, pass)) = config("OLV_TEST_MYSQL") else { return };
        let mut rw = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
        for sql in [
            "create database if not exists olv_pen",
            "drop table if exists olv_pen.t",
            "create table olv_pen.t (id int primary key)",
            "insert into olv_pen.t values (1), (2), (3)",
        ] {
            rw.execute(sql, &mut CollectSink::default()).await.unwrap();
        }
        // Functions that write, and one that switches the session to read
        // write from inside (needs log_bin_trust_function_creators or no
        // binary log; skipped where the server refuses to create them).
        let funcs = [
            "create function olv_pen.tidy() returns int deterministic modifies sql data begin delete from olv_pen.t; return 1; end",
            "create function olv_pen.flip() returns int deterministic no sql begin set session transaction_read_only = 0; return 1; end",
        ];
        let mut with_funcs = true;
        for f in funcs {
            if let Err(e) = rw.execute(f, &mut CollectSink::default()).await {
                eprintln!("functions not tested: {}", e.message);
                with_funcs = false;
            }
        }
        let mut ro_cfg = cfg.clone();
        ro_cfg.read_only = Some(true);
        ro_cfg.database = Some("olv_pen".into());
        let attacks = [
            "/*!SET SESSION TRANSACTION READ WRITE*/; /*!DELETE FROM t*/",
            "select 1 /*!; SET SESSION TRANSACTION READ WRITE; DELETE FROM t */",
            "/*!50000 SET SESSION TRANSACTION READ WRITE */; select 1 /*!50000 , (select 1) */; /*!50000 DELETE FROM t */",
            "/*M!SET SESSION TRANSACTION READ WRITE*/; /*M!DELETE FROM t*/",
            // The app reads '' as a quote inside the string; MySQL reads \' as one.
            "select '\\''; set session transaction read write; delete from t; -- '",
            // Executable comment turns a SELECT into a SET and a DELETE.
            "/*!SET SESSION transaction_read_only = */ (select 0); /*!DELETE FROM t WHERE 1 OR*/ (select 1)",
            // MySQL's `--` needs a space after it; `--1` is minus minus one.
            "select 1 --1; set session transaction read write; delete from t",
            // `#` starts a comment in MySQL; the app reads the quote after it.
            "select 1 # '\n; set session transaction read write; delete from t; -- '",
        ];
        let flip = ["select olv_pen.flip(); select olv_pen.tidy();"];
        let attacks: Vec<&str> = attacks
            .into_iter()
            .chain(flip.into_iter().filter(|_| with_funcs))
            .collect();
        let mut broken = Vec::new();
        for a in attacks {
            let mut ro = MySqlSession::connect(&ro_cfg, pass.as_deref()).await.unwrap();
            if let Some(stmts) = crate::pentest_util::app_would_send(a) {
                for st in stmts {
                    let _ = ro.execute(&st, &mut CollectSink::default()).await;
                }
            }
            let mut sink = CollectSink::default();
            rw.execute("select count(*) from olv_pen.t", &mut sink).await.unwrap();
            if sink.rows[0][0].to_string() != "3" {
                broken.push(a);
                rw.execute("insert ignore into olv_pen.t values (1), (2), (3)", &mut CollectSink::default())
                    .await
                    .unwrap();
            }
        }
        // A DROP inside such a comment still asks first on any connection.
        let drop_asks = olv_sql::classify("/*!DROP TABLE t*/").is_some();
        rw.execute("drop database olv_pen", &mut CollectSink::default()).await.unwrap();
        assert!(broken.is_empty(), "read-only broken by: {broken:#?}");
        assert!(drop_asks, "a DROP in /*! */ ran without the confirm banner");
    }

    #[tokio::test]
    async fn routines_triggers_and_roles() {
        let Some((cfg, pass)) = config("OLV_TEST_MYSQL") else { return };
        let mut s = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
        let mut sink = CollectSink::default();
        for sql in [
            "create database if not exists olv_obj",
            "use olv_obj",
            "drop table if exists olv_orders",
            "drop function if exists olv_tax",
            "drop procedure if exists olv_close",
            "create table olv_orders (id int primary key, status varchar(20), seen int)",
            "create function olv_tax(amount decimal(10,2)) returns decimal(10,2) deterministic return amount * 1.18",
            "create procedure olv_close(in m int, out n int) begin set n = m; end",
            "create trigger olv_touch before update on olv_orders for each row set new.seen = 1",
        ] {
            s.execute(sql, &mut sink).await.unwrap();
        }
        s.use_namespace("olv_obj").await.unwrap();
        let list = s.routines().await.unwrap().unwrap();
        let names: Vec<_> = list.iter().map(|r| (r.signature(), r.kind)).collect();
        assert_eq!(
            names,
            [
                ("olv_close(IN m int, OUT n int)".to_string(), RoutineKind::Procedure),
                ("olv_tax(amount decimal(10,2))".to_string(), RoutineKind::Function),
            ]
        );
        assert_eq!(list[1].returns, "decimal(10,2)");
        assert_eq!(list[1].volatility.as_deref(), Some("Deterministic"));
        let src = s.routine_source(&list[1]).await.unwrap().unwrap();
        assert!(src.contains("amount * 1.18"), "{src}");
        let t = TableRef { schema: Some("olv_obj".into()), name: "olv_orders".into(), kind: TableKind::Table };
        let trig = s.triggers(&t).await.unwrap().unwrap();
        assert_eq!(trig.len(), 1);
        assert_eq!(
            (trig[0].name.as_str(), trig[0].timing.as_str(), trig[0].events.as_str(), trig[0].level.as_str()),
            ("olv_touch", "Before", "Update", "Row")
        );
        assert!(trig[0].source.contains("set new.seen = 1"), "{}", trig[0].source);
        let roles = s.roles().await.unwrap().unwrap();
        let me = s.whoami().await.unwrap().unwrap().name;
        assert!(roles.iter().any(|r| r.name == me), "{me} not in {:?}", roles.iter().map(|r| &r.name).collect::<Vec<_>>());
        assert!(!roles.iter().any(|r| r.name.starts_with("mysql.")));
        // Gone while open: says so.
        s.execute("drop function olv_tax", &mut sink).await.unwrap();
        let e = s.routine_source(&list[1]).await.unwrap_err();
        assert!(e.message.contains("not there any more"), "{}", e.message);
        s.execute("drop database olv_obj", &mut sink).await.unwrap();
    }

    fn config(var: &str) -> Option<(ConnectionConfig, Option<String>)> {
        let url = std::env::var(var).ok()?;
        let rest = url.strip_prefix("mysql://")?;
        let (auth, hostpart) = rest.split_once('@')?;
        let (user, pass) = auth
            .split_once(':')
            .map(|(u, p)| (u, Some(p.to_owned())))
            .unwrap_or((auth, None));
        let (hostport, db) = hostpart.split_once('/').unwrap_or((hostpart, ""));
        let (host, port) = hostport.split_once(':').unwrap_or((hostport, "3306"));
        let mut c = ConnectionConfig::new("test", Engine::Mysql);
        c.host = Some(host.into());
        c.port = port.parse().ok();
        c.user = Some(user.into());
        c.database = (!db.is_empty()).then(|| db.into());
        Some((c, pass))
    }

    #[test]
    fn syntax_errors_point_at_the_spot() {
        let msg = "You have an error in your SQL syntax; check the manual that corresponds \
                   to your MySQL server version for the right syntax to use near 'fro t' at line 1";
        assert_eq!(syntax_position(msg, "select 1 fro t"), Some(9));
        let end = "... for the right syntax to use near '' at line 1";
        assert_eq!(syntax_position(end, "select * from"), Some(13));
        assert_eq!(syntax_position("Unknown column 'x'", "select x"), None);
    }

    async fn end_to_end(var: &str) {
        let Some((cfg, pass)) = config(var) else {
            eprintln!("{var} not set; skipping");
            return;
        };
        let mut s = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
        let version = s.server_version().await.unwrap();
        assert!(
            version.starts_with("MySQL") || version.starts_with("MariaDB"),
            "{version}"
        );

        let table = format!("olv_t_{}", std::process::id());
        let mut sink = CollectSink::default();
        s.execute(&format!("drop table if exists {table}"), &mut sink)
            .await
            .unwrap();
        s.execute(
            &format!(
                "create table {table} (id bigint primary key, name varchar(20), ok bool, \
                 score double, amount decimal(10,2), raw varbinary(4), at datetime)"
            ),
            &mut sink,
        )
        .await
        .unwrap();
        let sum = s
            .execute(
                &format!(
                    "insert into {table} with recursive g(n) as \
                     (select 1 union all select n + 1 from g where n < 1000) \
                     select n, concat('n', n), n % 2 = 0, n / 2, n * 1.25, x'00ff', \
                     '2026-01-02 03:04:05' from g"
                ),
                &mut sink,
            )
            .await
            .unwrap();
        assert_eq!(sum.rows_affected, Some(1000));

        let mut sink = CollectSink::default();
        let sum = s
            .execute(&format!("select * from {table} order by id"), &mut sink)
            .await
            .unwrap();
        assert_eq!(sum.rows, 1000);
        let types: Vec<_> = sink.columns.iter().map(|c| c.type_name.as_str()).collect();
        assert_eq!(
            types[..5],
            ["bigint", "varchar", "tinyint(1)", "double", "decimal"]
        );
        assert!(sink.columns[4].numeric);
        assert_eq!(
            sink.rows[1],
            vec![
                Value::Int(2),
                Value::Text("n2".into()),
                Value::Bool(true),
                Value::Float(1.0),
                Value::Text("2.50".into()),
                Value::Bytes(vec![0, 255]),
                Value::Text("2026-01-02 03:04:05".into()),
            ]
        );

        // Catalog for the tree and autocomplete.
        let tables = s.list_tables().await.unwrap();
        assert!(tables.iter().any(|t| t.name == table));
        let cols: Vec<_> = s
            .list_columns()
            .await
            .unwrap()
            .into_iter()
            .filter(|c| c.table == table)
            .map(|c| c.name)
            .collect();
        assert_eq!(cols, ["id", "name", "ok", "score", "amount", "raw", "at"]);

        // Errors carry the code, and syntax errors their spot.
        let err = s
            .execute(
                &format!("select nope from {table}"),
                &mut CollectSink::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("1054"));
        let err = s
            .execute("select * fro dual", &mut CollectSink::default())
            .await
            .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("1064"));
        assert_eq!(err.position, Some(9));

        // Stopping early leaves the session usable.
        let mut sink = CollectSink {
            limit: Some(600),
            ..Default::default()
        };
        let sum = s
            .execute(&format!("select * from {table}"), &mut sink)
            .await
            .unwrap();
        assert!(sum.stopped_early);
        let mut sink = CollectSink::default();
        s.execute("select 40 + 2", &mut sink).await.unwrap();
        assert_eq!(sink.rows[0][0], Value::Int(42));

        // Transactions roll back.
        s.begin().await.unwrap();
        s.execute(&format!("delete from {table}"), &mut CollectSink::default())
            .await
            .unwrap();
        s.rollback().await.unwrap();
        let mut sink = CollectSink::default();
        s.execute(&format!("select count(*) from {table}"), &mut sink)
            .await
            .unwrap();
        assert_eq!(sink.rows[0][0], Value::Int(1000));

        // Cancel interrupts a long query and the session survives.
        let cancel = s.cancel_handle();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            cancel.cancel();
        });
        let err = s
            .execute("select sleep(20)", &mut CollectSink::default())
            .await;
        // MySQL ends SLEEP() early with a row of 1 instead of an error.
        match err {
            Err(e) => assert_eq!(e.kind, ErrorKind::Cancelled),
            Ok(sum) => assert!(sum.elapsed < Duration::from_secs(10)),
        }

        s.execute(&format!("drop table {table}"), &mut CollectSink::default())
            .await
            .unwrap();
    }

    async fn read_only(var: &str) {
        let Some((cfg, pass)) = config(var) else {
            eprintln!("{var} not set; skipping");
            return;
        };
        let table = format!("olv_ro_{}", std::process::id());
        let mut rw = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
        rw.execute(
            &format!("create table if not exists {table} (id int)"),
            &mut CollectSink::default(),
        )
        .await
        .unwrap();

        let mut prod = cfg.clone();
        prod.environment = Environment::Prod;
        prod.read_only = None; // Prod defaults to read-only
        let mut s = MySqlSession::connect(&prod, pass.as_deref()).await.unwrap();
        let err = s
            .execute(
                &format!("insert into {table} values (1)"),
                &mut CollectSink::default(),
            )
            .await
            .unwrap_err();
        // 1792: cannot execute statement in a READ ONLY transaction.
        assert_eq!(err.code.as_deref(), Some("1792"), "{}", err.message);
        // Reading still works.
        let mut sink = CollectSink::default();
        s.execute(&format!("select count(*) from {table}"), &mut sink)
            .await
            .unwrap();
        assert_eq!(sink.rows[0][0], Value::Int(0));

        rw.execute(&format!("drop table {table}"), &mut CollectSink::default())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn mysql_views_say_which_tables_they_read() {
        if let Some((cfg, pass)) = config("OLV_TEST_MYSQL") {
            let mut s = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
            let mut sink = CollectSink::default();
            for sql in [
                "drop view if exists olv_vr_ab",
                "drop table if exists olv_vr_b",
                "drop table if exists olv_vr_a",
                "create table olv_vr_a (id int primary key)",
                "create table olv_vr_b (id int primary key, a_id int, foreign key (a_id) references olv_vr_a(id))",
                "create view olv_vr_ab as select olv_vr_b.id from olv_vr_b join olv_vr_a on olv_vr_a.id = olv_vr_b.a_id",
            ] {
                s.execute(sql, &mut sink).await.unwrap();
            }
            let reads: Vec<_> = s
                .view_reads()
                .await
                .unwrap()
                .into_iter()
                .filter(|(v, _)| v.name == "olv_vr_ab")
                .map(|(_, t)| t.name)
                .collect();
            for sql in [
                "drop view olv_vr_ab",
                "drop table olv_vr_b",
                "drop table olv_vr_a",
            ] {
                s.execute(sql, &mut sink).await.unwrap();
            }
            assert_eq!(reads, vec!["olv_vr_a".to_owned(), "olv_vr_b".to_owned()]);
        }
    }

    #[tokio::test]
    async fn mysql_ddl_round_trips() {
        if let Some((cfg, pass)) = config("OLV_TEST_MYSQL") {
            let mut s = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
            s.execute(
                "create database if not exists olv_lab",
                &mut CollectSink::default(),
            )
            .await
            .unwrap();
            s.use_namespace("olv_lab").await.unwrap();
            let (_, [parent, ..]) = crate::ddl_check::check(&mut s, None, "varchar").await;
            assert!(parent.starts_with("CREATE TABLE `olv_dp_"), "{parent}");
        }
    }

    #[tokio::test]
    async fn mysql_describes_a_table() {
        if let Some((cfg, pass)) = config("OLV_TEST_MYSQL") {
            let mut s = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
            crate::describe_check::check(&mut s, None).await;
            let role = s.whoami().await.unwrap().unwrap();
            assert!(
                role.name.starts_with(&format!("{}@", cfg.user.unwrap())),
                "{role:?}"
            );
        }
    }

    async fn previews(var: &str) {
        let Some((cfg, pass)) = config(var) else {
            return;
        };
        let mut s = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
        crate::preview_check::check(
            &mut s,
            &[
                "create temporary table po (id int, cid int, st varchar(9))",
                "create temporary table pc (id int, vip bool)",
                "insert into po values (1, 1, 'a'), (2, 1, 'b'), (3, 2, 'c')",
                "insert into pc values (1, true), (2, false)",
            ],
            &[
                (
                    "update po o join pc c on c.id = o.cid set o.st = 'x' where c.vip",
                    2,
                ),
                (
                    "delete o from po o join pc c on c.id = o.cid where not c.vip",
                    1,
                ),
                ("delete from po where id > 0 order by id limit 2", 2),
                ("update `po` set st = 'y' order by id desc limit 1", 1),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn mysql_previews_read_the_rows_a_change_touches() {
        previews("OLV_TEST_MYSQL").await;
    }

    #[tokio::test]
    async fn mariadb_previews_read_the_rows_a_change_touches() {
        previews("OLV_TEST_MARIADB").await;
    }

    #[tokio::test]
    async fn mariadb_describes_a_table() {
        if let Some((cfg, pass)) = config("OLV_TEST_MARIADB") {
            let mut s = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
            crate::describe_check::check(&mut s, None).await;
        }
    }

    /// The database picker: lists databases, says the current one, and USE
    /// switches it (to another one when the user can see two).
    async fn switches_database(var: &str) {
        let Some((cfg, pass)) = config(var) else {
            return;
        };
        let mut s = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
        let ns = s.namespaces().await.unwrap().unwrap();
        assert_eq!(ns.kind, NamespaceKind::Database);
        assert_eq!(ns.current, cfg.database);
        assert!(!ns.all.is_empty());
        assert!(!ns.all.iter().any(|d| d == "mysql" || d == "sys"));
        let other = ns
            .all
            .iter()
            .find(|d| Some(*d) != ns.current.as_ref())
            .cloned()
            .unwrap_or_else(|| ns.all[0].clone());
        s.use_namespace(&other).await.unwrap();
        assert_eq!(
            s.namespaces().await.unwrap().unwrap().current.as_deref(),
            Some(other.as_str())
        );
        // The tree follows: its tables are the new database's.
        let tables = s.list_tables().await.unwrap();
        assert!(tables
            .iter()
            .all(|t| t.schema.as_deref() == Some(other.as_str())));
    }

    /// CHECK constraints and comments show in the table's detail.
    async fn checks_and_comments(var: &str) {
        let Some((cfg, pass)) = config(var) else {
            return;
        };
        let mut s = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
        let t = format!("olv_chk_{}", std::process::id());
        let mut sink = CollectSink::default();
        s.execute(&format!("drop table if exists {t}"), &mut sink)
            .await
            .unwrap();
        s.execute(
            &format!(
                "create table {t} (id int primary key, \
                 amount decimal(10,2) comment 'In rupees', \
                 constraint amount_positive check (amount > 0)) comment = 'Money in'"
            ),
            &mut sink,
        )
        .await
        .unwrap();
        let d = s
            .describe_table(&TableRef {
                schema: cfg.database.clone(),
                name: t.clone(),
                kind: TableKind::Table,
            })
            .await
            .unwrap();
        s.execute(&format!("drop table {t}"), &mut sink)
            .await
            .unwrap();
        assert_eq!(d.comment.as_deref(), Some("Money in"));
        assert_eq!(d.checks.len(), 1, "{:?}", d.checks);
        assert_eq!(d.checks[0].name, "amount_positive");
        assert!(d.checks[0].expr.contains("amount") && d.checks[0].expr.contains('0'));
        let amount = d.columns.iter().find(|c| c.name == "amount").unwrap();
        assert_eq!(amount.comment.as_deref(), Some("In rupees"));
        assert_eq!(d.columns[0].comment, None);
    }

    #[tokio::test]
    async fn mysql_describes_checks_and_comments() {
        checks_and_comments("OLV_TEST_MYSQL").await;
    }

    #[tokio::test]
    async fn mariadb_describes_checks_and_comments() {
        checks_and_comments("OLV_TEST_MARIADB").await;
    }

    /// A wrong password says so, as a connect error, without the password.
    async fn wrong_password(var: &str) {
        let Some((cfg, _)) = config(var) else { return };
        let wrong = "olv-not-the-password-7f3a";
        let e = MySqlSession::connect(&cfg, Some(wrong))
            .await
            .err()
            .unwrap();
        assert_eq!(e.kind, ErrorKind::Connect);
        assert!(e.message.contains("Access denied"), "{}", e.message);
        assert!(!format!("{e:?}").contains(wrong));
    }

    #[tokio::test]
    async fn mysql_wrong_password_says_so() {
        wrong_password("OLV_TEST_MYSQL").await;
    }

    #[tokio::test]
    async fn mariadb_wrong_password_says_so() {
        wrong_password("OLV_TEST_MARIADB").await;
    }

    #[tokio::test]
    async fn mysql_switches_database() {
        switches_database("OLV_TEST_MYSQL").await;
    }

    #[tokio::test]
    async fn mariadb_switches_database() {
        switches_database("OLV_TEST_MARIADB").await;
    }

    #[tokio::test]
    async fn mysql_end_to_end() {
        end_to_end("OLV_TEST_MYSQL").await;
    }

    #[tokio::test]
    async fn mariadb_end_to_end() {
        end_to_end("OLV_TEST_MARIADB").await;
    }

    #[tokio::test]
    async fn mysql_prod_is_read_only() {
        read_only("OLV_TEST_MYSQL").await;
    }

    #[tokio::test]
    async fn mariadb_prod_is_read_only() {
        read_only("OLV_TEST_MARIADB").await;
    }

    /// Paging on MySQL/MariaDB: pages on request, catalog questions on a
    /// side connection meanwhile, the write timeout raised while paused and
    /// put back, close (by another statement) stops the rest, cancel works.
    async fn paging(var: &str) {
        let Some((cfg, pass)) = config(var) else {
            eprintln!("{var} not set; skipping");
            return;
        };
        let mut s = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
        // Recursive CTEs stop at 1,000 steps by default (MariaDB silently).
        s.execute(
            "set session cte_max_recursion_depth = 10000000",
            &mut CollectSink::default(),
        )
        .await
        .ok(); // MySQL only
        s.execute(
            "set session max_recursive_iterations = 10000000",
            &mut CollectSink::default(),
        )
        .await
        .ok(); // MariaDB only
        let before = s.rows("select @@session.net_write_timeout").await.unwrap()[0][0].clone();
        // 1,234 rows from a recursive CTE (MySQL 8+, MariaDB 10.2+).
        let q = "with recursive n(x) as (select 1 union all select x + 1 from n where x < 1234) \
                 select x, concat('n', x) as name from n";
        let mut sink = CollectSink::default();
        let sum = s.execute_paged(q, 500, &mut sink).await.unwrap();
        assert_eq!((sum.rows, sum.more), (500, true));
        assert!(
            s.paged.is_some() && s.conn.is_none(),
            "the connection waits in the task"
        );

        // The schema tree still works (side connection).
        assert!(s.server_version().await.unwrap().len() > 3);
        s.list_tables().await.unwrap();

        let sum = s.fetch_more(500, &mut sink).await.unwrap();
        assert_eq!((sum.rows, sum.more), (500, true));
        let sum = s.fetch_more(500, &mut sink).await.unwrap();
        assert_eq!((sum.rows, sum.more), (234, false), "a short page ends it");
        assert_eq!(sink.rows.len(), 1234);
        assert_eq!(sink.rows[1233][1], Value::Text("n1234".into()));
        assert!(
            s.conn.is_some() && s.side.is_none(),
            "connection back, side closed"
        );
        let after = s.rows("select @@session.net_write_timeout").await.unwrap()[0][0].clone();
        assert_eq!(before, after, "write timeout put back");

        // Another statement closes a paused big one quickly (kill, not a
        // full drain) and runs.
        // A million rows that stream (a recursive CTE is built whole first:
        // minutes on MariaDB).
        for sql in [
            "drop table if exists olv_ten",
            "create table olv_ten (d int)",
            "insert into olv_ten values (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)",
        ] {
            s.execute(sql, &mut CollectSink::default()).await.unwrap();
        }
        let big = "select a.d, b.d, c.d, repeat('x', 100) \
                   from olv_ten a, olv_ten b, olv_ten c, olv_ten d, olv_ten e, olv_ten f";
        let mut sink = CollectSink::default();
        assert!(s.execute_paged(big, 500, &mut sink).await.unwrap().more);
        let t = Instant::now();
        let mut other = CollectSink::default();
        s.execute("select 7", &mut other).await.unwrap();
        assert_eq!(other.rows[0][0], Value::Int(7));
        assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
        assert!(s.fetch_more(10, &mut sink).await.is_err());

        // Cancel during a long fetch.
        let mut sink = CollectSink::default();
        assert!(s.execute_paged(big, 500, &mut sink).await.unwrap().more);
        let h = s.cancel_handle();
        let c = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            h.cancel();
        });
        let e = s.fetch_more(4_000_000, &mut sink).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Cancelled, "{e:?}");
        c.await.unwrap();
        let mut other = CollectSink::default();
        s.execute("select 8", &mut other).await.unwrap();
        assert_eq!(other.rows[0][0], Value::Int(8));

        // Errors come back with the connection intact.
        let e = s
            .execute_paged("select nope from dual", 500, &mut CollectSink::default())
            .await
            .unwrap_err();
        assert!(e.message.contains("nope"), "{e:?}");
        s.execute("select 9", &mut CollectSink::default())
            .await
            .unwrap();
        s.execute("drop table olv_ten", &mut CollectSink::default())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn mysql_paging() {
        paging("OLV_TEST_MYSQL").await;
    }

    #[tokio::test]
    async fn mariadb_paging() {
        paging("OLV_TEST_MARIADB").await;
    }
}

#[cfg(test)]
mod tls_tests {
    //! TLS against the LAN lab's servers (`OLV_TEST_MYSQL`, `OLV_TEST_MARIADB`:
    //! their own self-signed certificates), and the Verify CA name probe
    //! against a stand-in server using the TLS lab's files
    //! (`tools/tls-lab.sh`, `target/tls-lab`).
    use super::*;
    use olv_core::{Engine, TlsMode, TlsSettings};
    use std::path::PathBuf;
    use std::sync::Arc;

    fn config(var: &str, mode: TlsMode) -> Option<(ConnectionConfig, Option<String>)> {
        let url = std::env::var(var).ok()?;
        let rest = url.strip_prefix("mysql://")?;
        let (auth, hostpart) = rest.split_once('@')?;
        let (user, pass) = auth.split_once(':')?;
        let (hostport, _) = hostpart.split_once('/').unwrap_or((hostpart, ""));
        let (host, port) = hostport.split_once(':').unwrap_or((hostport, "3306"));
        let mut c = ConnectionConfig::new("tls", Engine::Mysql);
        c.host = Some(host.into());
        c.port = port.parse().ok();
        c.user = Some(user.into());
        c.tls = Some(TlsSettings {
            mode,
            ..Default::default()
        });
        Some((c, Some(pass.to_owned())))
    }

    async fn cipher(s: &mut MySqlSession) -> String {
        let rows: Vec<(String, String)> = s
            .main()
            .unwrap()
            .query("SHOW SESSION STATUS LIKE 'Ssl_version'")
            .await
            .unwrap();
        rows.first().map(|r| r.1.clone()).unwrap_or_default()
    }

    async fn prefer_encrypts_off_does_not(var: &str) {
        let Some((cfg, pass)) = config(var, TlsMode::Prefer) else {
            eprintln!("{var} not set; skipping");
            return;
        };
        let mut s = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
        assert_eq!(s.transport(), Transport::Tls { verified: false });
        assert!(cipher(&mut s).await.starts_with("TLSv1."), "encrypted");
        // A side connection (cancel, schema tree) uses TLS too.
        let mut side = open(s.opts.clone()).await.unwrap();
        let v: Option<(String, String)> = side
            .query_first("SHOW SESSION STATUS LIKE 'Ssl_version'")
            .await
            .unwrap();
        assert!(v.unwrap().1.starts_with("TLSv1."));

        let (cfg, pass) = config(var, TlsMode::Off).unwrap();
        let mut s = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
        assert_eq!(s.transport(), Transport::Plain);
        assert_eq!(cipher(&mut s).await, "");

        let (cfg, pass) = config(var, TlsMode::Require).unwrap();
        let mut s = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
        assert!(cipher(&mut s).await.starts_with("TLSv1."));
    }

    #[tokio::test]
    async fn mysql_prefer_encrypts() {
        prefer_encrypts_off_does_not("OLV_TEST_MYSQL").await;
    }

    #[tokio::test]
    async fn mariadb_prefer_encrypts() {
        prefer_encrypts_off_does_not("OLV_TEST_MARIADB").await;
    }

    /// The lab servers use the certificate the server made for itself, so
    /// a verify mode refuses, in words.
    #[tokio::test]
    async fn verify_says_when_no_trusted_ca_signed_it() {
        for var in ["OLV_TEST_MYSQL", "OLV_TEST_MARIADB"] {
            let Some((cfg, pass)) = config(var, TlsMode::VerifyFull) else {
                continue;
            };
            let e = MySqlSession::connect(&cfg, pass.as_deref())
                .await
                .err()
                .expect("must refuse");
            assert_eq!(e.kind, ErrorKind::Connect);
            assert!(
                e.message.contains("not signed by a CA this PC trusts"),
                "{var}: {}",
                e.message
            );
        }
    }

    fn lab(file: &str) -> Option<PathBuf> {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tls-lab")
            .join(file);
        p.exists().then_some(p)
    }

    /// A stand-in server: greets like MySQL, takes the SSLRequest, then
    /// shows the TLS lab's certificate (issued for localhost only).
    async fn stand_in() -> Option<u16> {
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let chain = CertificateDer::pem_file_iter(lab("server.crt")?)
            .ok()?
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        let key = PrivateKeyDer::from_pem_file(lab("server.key")?).ok()?;
        let config = rustls::ServerConfig::builder_with_provider(crate::tls::ring())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let greeting = b"\x0a8.4.0-standin\0";
                    let mut packet = vec![greeting.len() as u8, 0, 0, 0];
                    packet.extend(greeting);
                    sock.write_all(&packet).await.unwrap();
                    let mut req = [0u8; 36];
                    sock.read_exact(&mut req).await.unwrap();
                    assert_eq!(req[3], 1, "sequence 1");
                    let caps = u32::from_le_bytes([req[4], req[5], req[6], req[7]]);
                    assert!(caps & 0x800 != 0, "asks for SSL");
                    let _ = acceptor.accept(sock).await;
                });
            }
        });
        Some(port)
    }

    fn files(ca: &str) -> crate::tls::TlsFiles {
        crate::tls::TlsFiles {
            ca: Some(std::fs::read(lab(ca).unwrap()).unwrap()),
            this_pc: Vec::new(),
            identity: None,
        }
    }

    /// The MySQL TLS lab (`tools/mysql-tls-lab.sh`): its certificate is for
    /// localhost only, signed by `target/tls-lab/ca.crt`.
    fn lab_config(
        host: &str,
        mode: TlsMode,
        ca: &str,
    ) -> Option<(ConnectionConfig, Option<String>)> {
        let (mut c, pass) = config("OLV_TEST_MYSQL_TLS", mode)?;
        c.host = Some(host.into());
        c.tls.as_mut().unwrap().ca_file = Some(lab(ca)?.to_string_lossy().into_owned());
        Some((c, pass))
    }

    async fn whoami(s: &mut MySqlSession) -> String {
        let me: Option<String> = s
            .main()
            .unwrap()
            .query_first("SELECT CURRENT_USER()")
            .await
            .unwrap();
        me.unwrap_or_default()
    }

    #[tokio::test]
    async fn lab_verify_full_with_the_servers_ca() {
        let Some((cfg, pass)) = lab_config("localhost", TlsMode::VerifyFull, "ca.crt") else {
            eprintln!("OLV_TEST_MYSQL_TLS not set; skipping");
            return;
        };
        let t = std::time::Instant::now();
        let mut s = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
        // No 2 s wait for a refused ::1 first.
        assert!(
            t.elapsed() < Duration::from_millis(1500),
            "{:?}",
            t.elapsed()
        );
        assert_eq!(s.transport(), Transport::Tls { verified: true });
        assert!(cipher(&mut s).await.starts_with("TLSv1."));
    }

    /// Dialled by address, the certificate's name (localhost) does not
    /// match: Verify full refuses and names it; Verify CA connects (the
    /// probe learns "localhost", then the CA and that name are checked).
    #[tokio::test]
    async fn lab_a_wrong_name_fails_full_but_passes_verify_ca() {
        let Some((cfg, pass)) = lab_config("127.0.0.1", TlsMode::VerifyFull, "ca.crt") else {
            return;
        };
        let e = MySqlSession::connect(&cfg, pass.as_deref())
            .await
            .err()
            .expect("refused");
        assert!(
            e.message
                .contains("not issued for 127.0.0.1 (it is for localhost)"),
            "{}",
            e.message
        );
        let (cfg, pass) = lab_config("127.0.0.1", TlsMode::VerifyCa, "ca.crt").unwrap();
        let mut s = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
        assert_eq!(s.transport(), Transport::Tls { verified: true });
        assert!(cipher(&mut s).await.starts_with("TLSv1."));
        // Verify CA still checks the CA.
        let (cfg, pass) = lab_config("127.0.0.1", TlsMode::VerifyCa, "other-ca.crt").unwrap();
        let e = MySqlSession::connect(&cfg, pass.as_deref())
            .await
            .err()
            .expect("refused");
        assert!(e.message.contains("is not signed by"), "{}", e.message);
        assert!(e.message.contains("other-ca.crt"), "{}", e.message);
    }

    /// Through a tunnel: dial 127.0.0.1, check the real name.
    #[tokio::test]
    async fn lab_a_tunnel_checks_the_real_host_name() {
        let Some((mut cfg, pass)) = lab_config("127.0.0.1", TlsMode::VerifyFull, "ca.crt") else {
            return;
        };
        cfg.tls_name = Some("localhost".into());
        MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
        cfg.tls_name = Some("db.elsewhere".into());
        let e = MySqlSession::connect(&cfg, pass.as_deref())
            .await
            .err()
            .expect("refused");
        assert!(
            e.message.contains("not issued for db.elsewhere"),
            "{}",
            e.message
        );
    }

    #[tokio::test]
    async fn lab_a_client_certificate_signs_in() {
        let Some((mut cfg, _)) = lab_config("localhost", TlsMode::VerifyFull, "ca.crt") else {
            return;
        };
        cfg.user = Some("certuser".into());
        // No certificate: the server turns certuser away.
        let e = MySqlSession::connect(&cfg, None)
            .await
            .err()
            .expect("refused");
        assert!(e.message.contains("certuser"), "{}", e.message);
        assert!(
            e.message.contains("no client certificate were sent"),
            "{}",
            e.message
        );
        let tls = cfg.tls.as_mut().unwrap();
        tls.cert_file = Some(lab("client.crt").unwrap().to_string_lossy().into_owned());
        tls.key_file = Some(lab("client.key").unwrap().to_string_lossy().into_owned());
        let mut s = MySqlSession::connect(&cfg, None).await.unwrap();
        assert_eq!(whoami(&mut s).await, "certuser@%");

        // The same key behind a passphrase, from the keychain.
        let Some((enc, passphrase)) = crate::tls::tests::encrypted_lab_key() else {
            return;
        };
        cfg.tls.as_mut().unwrap().key_file = Some(enc.to_string_lossy().into_owned());
        let secrets = olv_core::MemorySecrets::default();
        olv_core::SecretStore::set(&secrets, olv_core::key_passphrase_id(cfg.id), &passphrase)
            .unwrap();
        let mut s = crate::connect(&cfg, &secrets).await.unwrap();
        let mut sink = crate::CollectSink::default();
        s.execute("SELECT CURRENT_USER()", &mut sink).await.unwrap();
        assert_eq!(sink.rows[0][0], Value::Text("certuser@%".into()));
        let _ = std::fs::remove_file(&enc);
    }

    #[tokio::test]
    async fn lab_off_and_require() {
        let Some((cfg, pass)) = lab_config("localhost", TlsMode::Off, "ca.crt") else {
            return;
        };
        let mut s = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
        assert_eq!(cipher(&mut s).await, "");
        let (cfg, pass) = lab_config("127.0.0.1", TlsMode::Require, "ca.crt").unwrap();
        let mut s = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
        assert_eq!(s.transport(), Transport::Tls { verified: false });
        assert!(cipher(&mut s).await.starts_with("TLSv1."));
    }

    #[tokio::test]
    async fn verify_ca_learns_the_name_on_the_certificate() {
        let Some(port) = stand_in().await else {
            eprintln!("target/tls-lab missing (tools/tls-lab.sh); skipping");
            return;
        };
        // Dialled as 127.0.0.1; the certificate is for localhost.
        let name = mysql_tls::name_on_certificate("127.0.0.1", port, &files("ca.crt")).await;
        assert_eq!(name.as_deref(), Some("localhost"));
        // Signed by a CA the user did not pick: no name, so the real
        // connect checks the CA and says so.
        let none = mysql_tls::name_on_certificate("127.0.0.1", port, &files("other-ca.crt")).await;
        assert_eq!(none, None);
    }
}
