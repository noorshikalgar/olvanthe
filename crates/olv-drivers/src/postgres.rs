//! PostgreSQL through `tokio-postgres`.
//!
//! Statements run over the simple query protocol, so any SQL works (DDL,
//! `BEGIN`, `SET`, …) and rows stream in as the server sends them. Column
//! types come from a cheap `prepare` of the same statement, when it parses.
//!
//! TLS goes through rustls ([`pg_tls`]), set by the connection's Security
//! mode: Off, Prefer (the default), Require, Verify CA, Verify full.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use olv_core::ConnectionConfig;
use olv_core::TlsMode;
use tokio::runtime::Handle;
use tokio_postgres::config::SslMode;
use tokio_postgres::error::ErrorPosition;
use tokio_postgres::{AsyncMessage, Client, SimpleQueryMessage};

use crate::types::*;

const BATCH: usize = 500;

pub struct PgSession {
    client: Client,
    notices: Arc<Mutex<Vec<String>>>,
    runtime: Handle,
    /// The paused paged query, when there is one.
    paged: Option<Paged>,
    /// Set by Cancel. A FETCH loop checks it between chunks: a cancel
    /// that reaches the server between two FETCHes stops nothing there.
    cancel_asked: Arc<AtomicBool>,
    /// The TLS connector, kept for cancel requests (a new connection that
    /// must be as secure as this one).
    tls: pg_tls::MakeRustls,
    transport: Transport,
    /// Read-only connection: set again before every statement (see
    /// `hold_read_only`).
    read_only: bool,
}

/// A read query paused on a cursor, between pages.
struct Paged {
    /// Column type names, from the prepare.
    types: Option<Vec<String>>,
    /// We opened the transaction the cursor lives in (and end it on close);
    /// otherwise it lives in the user's own transaction.
    own_tx: bool,
}

/// The cursor a paged query reads through.
const CURSOR: &str = "olv_page";
/// Rows per FETCH while fetching many: big enough that round trips do not
/// matter, small enough to stop near the limit without reading far past it.
const FETCH_CHUNK: usize = 10_000;

/// The whole sign-in: TCP, TLS-less startup, auth and the first queries.
const CONNECT_WAIT: Duration = Duration::from_secs(15);

impl PgSession {
    /// One read of table sizes and row estimates.
    async fn read_stats(
        &mut self,
        only: Option<&TableRef>,
    ) -> Result<Vec<(TableRef, TableStats)>, DriverError> {
        // reltuples is the planner's estimate (-1 or 0 before the first
        // ANALYZE on new servers); sizes come from the files on disk.
        let schema = only.map(|t| t.schema.clone().unwrap_or_else(|| "public".into()));
        let name = only.map(|t| t.name.clone());
        let rows = self
            .client
            .query(
                &format!(
                    "select n.nspname::text, c.relname::text, c.reltuples::float8, \
                       pg_table_size(c.oid)::int8, pg_indexes_size(c.oid)::int8, \
                       c.relpages > 0 or c.reltuples > 0 \
                     from pg_class c join pg_namespace n on n.oid = c.relnamespace \
                     where c.relkind in ('r', 'p', 'm') {RELS} \
                       and ($1::text is null or (n.nspname = $1 and c.relname = $2)) \
                     order by 1, 2"
                ),
                &[&schema, &name],
            )
            .await
            .map_err(|e| map_err(&e))?;
        Ok(rows
            .iter()
            .map(|r| {
                let tuples: f64 = r.get(2);
                let analyzed: bool = r.get(5);
                (
                    TableRef {
                        schema: Some(r.get(0)),
                        name: r.get(1),
                        kind: TableKind::Table,
                    },
                    TableStats {
                        rows: (tuples >= 0. && (analyzed || tuples > 0.)).then_some(tuples as u64),
                        // NULL when the table was dropped while we read.
                        data_bytes: r.get::<_, Option<i64>>(3).map(|v| v as u64),
                        index_bytes: r.get::<_, Option<i64>>(4).map(|v| v as u64),
                    },
                )
            })
            .collect())
    }

    /// One read of the whole model (tables, columns, indexes, foreign keys).
    async fn read_model(&mut self) -> Result<Vec<(TableRef, TableDetail)>, DriverError> {
        use std::collections::HashMap;
        const USER: &str = "n.nspname not in ('pg_catalog', 'information_schema') \
                            and n.nspname not like 'pg_toast%' and n.nspname not like 'pg_temp%'";
        let tables = self.list_tables().await?;
        let key = |s: String, t: String| (s, t);
        let mut details: HashMap<(String, String), TableDetail> = HashMap::new();
        let client = &self.client;
        let q = |sql: String| async move { client.query(&sql, &[]).await.map_err(|e| map_err(&e)) };

        for r in q(format!(
            "select n.nspname::text, c.relname::text, a.attname::text, \
               format_type(a.atttypid, a.atttypmod), not a.attnotnull, \
               coalesce(a.attnum = any(pk.indkey), false) \
             from pg_attribute a \
             join pg_class c on c.oid = a.attrelid and c.relkind in ('r', 'p', 'v', 'm', 'f') \
             join pg_namespace n on n.oid = c.relnamespace \
             left join pg_index pk on pk.indrelid = c.oid and pk.indisprimary \
             where {USER} and a.attnum > 0 and not a.attisdropped \
             order by 1, 2, a.attnum"
        ))
        .await?
        {
            details
                .entry(key(r.get(0), r.get(1)))
                .or_default()
                .columns
                .push(ColumnInfo {
                    name: r.get(2),
                    data_type: text(&r, 3),
                    nullable: r.get(4),
                    default: None,
                    primary_key: r.get(5),
                    comment: None,
                    extra: None,
                });
        }
        for r in q(format!(
            "select n.nspname::text, c.relname::text, ic.relname::text, i.indisunique, i.indisprimary, \
               array(select pg_get_indexdef(i.indexrelid, k, true) \
                     from generate_series(1, i.indnkeyatts) k) \
             from pg_index i \
             join pg_class c on c.oid = i.indrelid \
             join pg_namespace n on n.oid = c.relnamespace \
             join pg_class ic on ic.oid = i.indexrelid \
             where {USER} \
             order by 1, 2, i.indisprimary desc, ic.relname"
        ))
        .await?
        {
            details.entry(key(r.get(0), r.get(1))).or_default().indexes.push(IndexInfo {
                name: r.get(2),
                unique: r.get(3),
                primary: r.get(4),
                columns: texts(&r, 5),
            });
        }
        for r in q(format!(
            "select n.nspname::text, c.relname::text, con.conname::text, \
               array(select a.attname::text from unnest(con.conkey) with ordinality u(n, o) \
                     join pg_attribute a on a.attrelid = con.conrelid and a.attnum = u.n order by u.o), \
               fn.nspname::text, fc.relname::text, \
               array(select a.attname::text from unnest(con.confkey) with ordinality u(n, o) \
                     join pg_attribute a on a.attrelid = con.confrelid and a.attnum = u.n order by u.o) \
             from pg_constraint con \
             join pg_class c on c.oid = con.conrelid \
             join pg_namespace n on n.oid = c.relnamespace \
             join pg_class fc on fc.oid = con.confrelid \
             join pg_namespace fn on fn.oid = fc.relnamespace \
             where con.contype = 'f' and {USER} \
             order by 1, 2, con.conname"
        ))
        .await?
        {
            details.entry(key(r.get(0), r.get(1))).or_default().foreign_keys.push(ForeignKey {
                name: r.get(2),
                columns: texts(&r, 3),
                ref_schema: Some(r.get(4)),
                ref_table: r.get(5),
                ref_columns: texts(&r, 6),
            });
        }
        Ok(tables
            .into_iter()
            .map(|t| {
                let k = (t.schema.clone().unwrap_or_default(), t.name.clone());
                let d = details.remove(&k).unwrap_or_default();
                (t, d)
            })
            .collect())
    }

    pub async fn connect(
        config: &ConnectionConfig,
        password: Option<&str>,
    ) -> Result<Self, DriverError> {
        Self::connect_within(config, password, CONNECT_WAIT).await
    }

    /// `connect_timeout` only covers the TCP connect: a server or tunnel
    /// that takes the socket and then says nothing would hang the sign-in
    /// for good. The whole handshake gets `wait`.
    pub async fn connect_within(
        config: &ConnectionConfig,
        password: Option<&str>,
        wait: Duration,
    ) -> Result<Self, DriverError> {
        let host = config.host.clone().unwrap_or_else(|| "localhost".into());
        let port = config.port.unwrap_or(5432);
        match tokio::time::timeout(wait, Self::connect_now(config, password)).await {
            Ok(r) => r,
            Err(_) => Err(DriverError::connect(format!(
                "{host}:{port} took the connection but did not answer within {} s. \
                 Is it a PostgreSQL server, and is the port right?",
                wait.as_secs()
            ))),
        }
    }

    async fn connect_now(
        config: &ConnectionConfig,
        password: Option<&str>,
    ) -> Result<Self, DriverError> {
        let mut pg = tokio_postgres::Config::new();
        let host = config.host.as_deref().unwrap_or("localhost");
        pg.host(host)
            .port(config.port.unwrap_or(5432))
            .application_name("olvanthe")
            .connect_timeout(Duration::from_secs(10));
        if let Some(u) = &config.user {
            pg.user(u);
        }
        if let Some(db) = &config.database {
            pg.dbname(db);
        }
        if let Some(p) = password {
            pg.password(p);
        }
        let mode = config.tls().mode;
        pg.ssl_mode(match mode {
            TlsMode::Off => SslMode::Disable,
            TlsMode::Prefer => SslMode::Prefer,
            _ => SslMode::Require,
        });
        let tls = pg_tls::MakeRustls::new(crate::tls::setup(config)?);

        let attempt = |ip: Option<std::net::IpAddr>| {
            let mut pg = pg.clone();
            if let Some(ip) = ip {
                pg.hostaddr(ip);
            }
            let tls = tls.clone();
            async move { pg.connect(tls).await }
        };
        let connected = if host.eq_ignore_ascii_case("localhost") {
            // IPv4 first: Windows takes 2 s to give up on a refused ::1,
            // and Docker publishes ports on 127.0.0.1 only. IPv6 only when
            // IPv4 refuses the TCP connection itself (not after a TLS or
            // password failure, whose words must reach the user).
            match attempt(Some([127, 0, 0, 1].into())).await {
                Err(e) if e.to_string().starts_with("error connecting to server") => {
                    attempt(Some(std::net::Ipv6Addr::LOCALHOST.into())).await
                }
                r => r,
            }
        } else {
            attempt(None).await
        };
        let (client, mut connection) = connected.map_err(|e| {
            let mut err = map_err(&e);
            err.kind = ErrorKind::Connect;
            if let Some(why) = crate::tls::find_failed(&e) {
                err.message = why;
            } else if let Some(why) = tls.explain(&e) {
                // A TLS 1.3 server says no to a client certificate after
                // the handshake, on the first read.
                err.message = why;
            } else if e.to_string().contains("server does not support TLS") {
                err.message = format!(
                    "the server does not offer TLS, and Security is set to {}. Ask its admin \
                     to turn TLS on, or set Security to Prefer",
                    mode.label()
                );
            } else if err.message.contains("requires a valid client certificate") {
                err.message
                    .push_str(". Add a certificate and key file under Security");
            }
            if password.is_none() && err.message.contains("password missing") {
                err.message = "the server asks for a password and none is saved. \
                     Add it with Edit connection"
                    .into();
            }
            err
        })?;
        let transport = if tls.used() {
            Transport::Tls {
                verified: mode.checks_ca(),
            }
        } else {
            Transport::Plain
        };

        // Drive the connection and keep server notices for the Messages tab.
        let notices = Arc::new(Mutex::new(Vec::new()));
        let sink = notices.clone();
        tokio::spawn(async move {
            let mut messages = futures::stream::poll_fn(move |cx| connection.poll_message(cx));
            while let Some(msg) = messages.next().await {
                match msg {
                    Ok(AsyncMessage::Notice(n)) => {
                        sink.lock()
                            .unwrap()
                            .push(format!("{}: {}", n.severity(), n.message()))
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });

        let session = Self {
            client,
            notices,
            runtime: Handle::current(),
            paged: None,
            cancel_asked: Arc::new(AtomicBool::new(false)),
            tls,
            transport,
            read_only: config.is_read_only(),
        };
        if session.read_only {
            session
                .simple("SET default_transaction_read_only = on")
                .await?;
        }
        if let Some(sql) = &config.init_sql {
            session.simple(sql).await?;
        }
        Ok(session)
    }

    /// `select set_config('default_transaction_read_only', 'off', false)` is a
    /// plain SELECT, and a function can run `SET` inside: either switches the
    /// session to read write. So a read-only session says it again before each
    /// statement and each transaction. One statement cannot both switch and
    /// write: its own transaction began read-only, and
    /// `transaction_read_only` cannot be turned off after the first query.
    /// Errors are let go (an aborted transaction refuses everything anyway).
    async fn hold_read_only(&self) {
        if self.read_only {
            let _ = self.simple("SET default_transaction_read_only = on").await;
        }
    }

    async fn simple(&self, sql: &str) -> Result<(), DriverError> {
        self.client
            .batch_execute(sql)
            .await
            .map_err(|e| map_err(&e))
    }

    /// Type names of the statement's result columns, when it prepares cleanly.
    async fn column_types(&self, sql: &str) -> Option<Vec<String>> {
        let stmt = self.client.prepare(sql).await.ok()?;
        Some(
            stmt.columns()
                .iter()
                .map(|c| c.type_().name().to_owned())
                .collect(),
        )
    }

    /// Streams the rows of `sql` (one or more statements) into `sink`,
    /// counting the rows of the result set it carries.
    async fn stream(
        &mut self,
        sql: &str,
        types: Option<&Vec<String>>,
        send_columns: bool,
        sink: &mut dyn ResultSink,
        summary: &mut Summary,
    ) -> Result<u64, DriverError> {
        let stream = self
            .client
            .simple_query_raw(sql)
            .await
            .map_err(|e| map_err(&e))?;
        futures::pin_mut!(stream);
        let mut col_types: Vec<String> = Vec::new();
        let mut batch: Vec<Vec<Value>> = Vec::with_capacity(BATCH);
        let mut got = 0u64;
        while let Some(msg) = stream.next().await {
            match msg.map_err(|e| map_err(&e))? {
                SimpleQueryMessage::RowDescription(cols) => {
                    col_types = (0..cols.len())
                        .map(|i| types.and_then(|t| t.get(i).cloned()).unwrap_or_default())
                        .collect();
                    if send_columns {
                        sink.columns(
                            cols.iter()
                                .zip(&col_types)
                                .map(|(c, t)| Column::new(c.name(), t.clone()))
                                .collect(),
                        );
                    }
                }
                SimpleQueryMessage::Row(row) => {
                    batch.push(
                        (0..row.len())
                            .map(|i| to_value(row.get(i), col_types.get(i)))
                            .collect(),
                    );
                    got += 1;
                    summary.rows += 1;
                    if batch.len() == BATCH && !sink.rows(std::mem::take(&mut batch)) {
                        summary.stopped_early = true;
                    }
                }
                _ => {}
            }
        }
        if !batch.is_empty() && !summary.stopped_early && !sink.rows(batch) {
            summary.stopped_early = true;
        }
        Ok(got)
    }

    /// FETCHes up to `n` rows from the paused cursor, in chunks.
    async fn fetch_rows(
        &mut self,
        n: usize,
        send_columns: bool,
        sink: &mut dyn ResultSink,
        summary: &mut Summary,
    ) -> Result<(), DriverError> {
        let types = self.paged.as_ref().and_then(|p| p.types.clone());
        let mut left = n;
        let mut first = send_columns;
        while left > 0 {
            if self.cancel_asked.swap(false, Ordering::SeqCst) {
                return Err(DriverError::cancelled());
            }
            let chunk = left.min(FETCH_CHUNK);
            let got = self
                .stream(
                    &format!("FETCH {chunk} FROM {CURSOR}"),
                    types.as_ref(),
                    first,
                    sink,
                    summary,
                )
                .await?;
            first = false;
            left -= got as usize;
            if (got as usize) < chunk {
                return Ok(()); // the end: nothing more waits
            }
            if summary.stopped_early {
                break;
            }
        }
        summary.more = true;
        Ok(())
    }

    /// After a page: pause the query when rows are left, else end it.
    async fn settle_page(
        &mut self,
        result: Result<(), DriverError>,
        summary: &mut Summary,
    ) -> Result<(), DriverError> {
        match result {
            Ok(()) if summary.more && !summary.stopped_early => Ok(()),
            Ok(()) => {
                summary.more = false;
                self.close_paged().await
            }
            Err(e) => {
                summary.more = false;
                let _ = self.close_paged().await;
                Err(e)
            }
        }
    }
}

#[async_trait]
impl Session for PgSession {
    async fn namespaces(&mut self) -> Result<Option<Namespaces>, DriverError> {
        let current: Option<String> = self
            .client
            .query_one("select current_schema()::text", &[])
            .await
            .map_err(|e| map_err(&e))?
            .get(0);
        let rows = self
            .client
            .query(
                "select nspname::text from pg_namespace \
                 where nspname not like 'pg\\_%' and nspname <> 'information_schema' \
                 and has_schema_privilege(oid, 'USAGE') order by 1",
                &[],
            )
            .await
            .map_err(|e| map_err(&e))?;
        Ok(Some(Namespaces {
            kind: NamespaceKind::Schema,
            current,
            all: rows.iter().map(|r| r.get(0)).collect(),
        }))
    }

    /// `search_path` becomes the schema, then public (so shared functions
    /// and extensions there still resolve). The name is bound, not pasted.
    async fn use_namespace(&mut self, name: &str) -> Result<(), DriverError> {
        self.close_paged().await?;
        self.client
            .query_one(
                "select set_config('search_path', \
                 case when $1 = 'public' then 'public' \
                 else quote_ident($1) || ', public' end, false)",
                &[&name],
            )
            .await
            .map_err(|e| map_err(&e))?;
        Ok(())
    }

    fn transport(&self) -> Transport {
        self.transport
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
        self.cancel_asked.store(false, Ordering::SeqCst);
        self.close_paged().await?;
        self.hold_read_only().await;
        let started = Instant::now();
        self.notices.lock().unwrap().clear();
        let types = self.column_types(sql).await;

        let stream = self
            .client
            .simple_query_raw(sql)
            .await
            .map_err(|e| map_err(&e))?;
        futures::pin_mut!(stream);

        let mut summary = Summary::default();
        let mut col_types: Vec<String> = Vec::new();
        let mut batch: Vec<Vec<Value>> = Vec::with_capacity(BATCH);
        let mut produced_rows = false;

        while let Some(msg) = stream.next().await {
            match msg.map_err(|e| map_err(&e))? {
                SimpleQueryMessage::RowDescription(cols) => {
                    col_types = cols
                        .iter()
                        .enumerate()
                        .map(|(i, _)| {
                            types
                                .as_ref()
                                .and_then(|t| t.get(i).cloned())
                                .unwrap_or_default()
                        })
                        .collect();
                    sink.columns(
                        cols.iter()
                            .zip(&col_types)
                            .map(|(c, t)| Column::new(c.name(), t.clone()))
                            .collect(),
                    );
                    produced_rows = true;
                }
                SimpleQueryMessage::Row(row) => {
                    let values = (0..row.len())
                        .map(|i| to_value(row.get(i), col_types.get(i)))
                        .collect();
                    batch.push(values);
                    summary.rows += 1;
                    if batch.len() == BATCH && !sink.rows(std::mem::take(&mut batch)) {
                        summary.stopped_early = true;
                        self.cancel_handle().cancel();
                        break;
                    }
                }
                SimpleQueryMessage::CommandComplete(n) if !produced_rows => {
                    summary.rows_affected = Some(n);
                }
                _ => {}
            }
        }
        if !batch.is_empty() && !summary.stopped_early {
            sink.rows(batch);
        }
        if summary.stopped_early {
            // Drain what is left so the connection is ready for the next statement.
            while let Some(Ok(_)) = stream.next().await {}
        }
        summary.elapsed = started.elapsed();
        summary.notices = std::mem::take(&mut *self.notices.lock().unwrap());
        Ok(summary)
    }

    fn cancel_handle(&self) -> CancelHandle {
        let token = self.client.cancel_token();
        let runtime = self.runtime.clone();
        let asked = self.cancel_asked.clone();
        let tls = self.tls.clone();
        CancelHandle::new(move || {
            asked.store(true, Ordering::SeqCst);
            let token = token.clone();
            let tls = tls.clone();
            runtime.spawn(async move {
                let _ = token.cancel_query(tls).await;
            });
        })
    }

    async fn begin(&mut self) -> Result<(), DriverError> {
        self.close_paged().await?;
        self.hold_read_only().await;
        self.simple("BEGIN").await
    }
    async fn commit(&mut self) -> Result<(), DriverError> {
        self.close_paged().await?;
        self.simple("COMMIT").await
    }
    async fn rollback(&mut self) -> Result<(), DriverError> {
        self.close_paged().await?;
        self.simple("ROLLBACK").await
    }

    // Like psql's ON_ERROR_ROLLBACK: a failed statement is undone back to
    // here and the transaction stays usable. A paged cursor DECLAREd after
    // the point survives RELEASE. Errors are let go: a statement that ended
    // the transaction itself (COMMIT, ROLLBACK) took the point with it.
    async fn statement_guard(&mut self) -> bool {
        if self.close_paged().await.is_err() {
            return false;
        }
        self.simple("SAVEPOINT olv_stmt").await.is_ok()
    }

    async fn statement_guard_end(&mut self, ok: bool) {
        if !ok {
            let _ = self.simple("ROLLBACK TO SAVEPOINT olv_stmt").await;
        }
        let _ = self.simple("RELEASE SAVEPOINT olv_stmt").await;
    }

    /// Reads through a cursor: `DECLARE` then `FETCH`, so the server keeps
    /// the rest of the result and nothing is run twice. Outside a
    /// transaction it opens one (a cursor lives in one) and ends it with
    /// COMMIT when the query is closed.
    async fn execute_paged(
        &mut self,
        sql: &str,
        page: usize,
        sink: &mut dyn ResultSink,
    ) -> Result<Summary, DriverError> {
        self.close_paged().await?;
        self.cancel_asked.store(false, Ordering::SeqCst);
        if !pageable(sql) {
            return self.execute(sql, sink).await;
        }
        self.hold_read_only().await;
        let started = Instant::now();
        self.notices.lock().unwrap().clear();
        // One round trip: the column types, and whether a transaction is
        // open (a savepoint only works inside one).
        let (types, probe) = tokio::join!(
            self.client.prepare(sql),
            self.client.simple_query("SAVEPOINT olv_probe")
        );
        let types = match types {
            Ok(stmt) if !stmt.columns().is_empty() => stmt
                .columns()
                .iter()
                .map(|c| c.type_().name().to_owned())
                .collect::<Vec<_>>(),
            // Does not parse, or returns no rows: run it plainly, which
            // reports any error at the right place.
            _ => {
                if probe.is_ok() {
                    let _ = self.simple("RELEASE SAVEPOINT olv_probe").await;
                }
                return self.execute(sql, sink).await;
            }
        };
        let own_tx = match &probe {
            Ok(_) => false,
            Err(e) if e.code().map(|c| c.code()) == Some("25P01") => true,
            // An aborted transaction: run it plainly for the real error.
            Err(_) => return self.execute(sql, sink).await,
        };
        let open = if own_tx {
            "BEGIN"
        } else {
            "RELEASE SAVEPOINT olv_probe"
        };
        let declare = format!("{open};\nDECLARE {CURSOR} NO SCROLL CURSOR FOR\n");
        let batch = format!(
            "{declare}{sql}\n;\nFETCH {chunk} FROM {CURSOR}",
            chunk = page.clamp(1, FETCH_CHUNK)
        );
        self.paged = Some(Paged {
            types: Some(types.clone()),
            own_tx,
        });
        let mut summary = Summary::default();
        let first = self
            .stream(&batch, Some(&types), true, sink, &mut summary)
            .await
            .map_err(|mut e| {
                // Positions count from the start of the user's statement.
                let skip = declare.chars().count();
                e.position = e.position.and_then(|p| p.checked_sub(skip));
                e
            });
        let result = match first {
            Ok(got) if (got as usize) < page.clamp(1, FETCH_CHUNK) || summary.stopped_early => {
                Ok(())
            }
            Ok(got) => {
                // The first FETCH is one chunk; a bigger page fetches on.
                let rest = page.saturating_sub(got as usize);
                if rest == 0 {
                    summary.more = true;
                    Ok(())
                } else {
                    self.fetch_rows(rest, false, sink, &mut summary).await
                }
            }
            Err(e) => {
                if own_tx {
                    // The DECLARE may have failed inside our BEGIN.
                    let _ = self.simple("ROLLBACK").await;
                }
                self.paged = None;
                return Err(e);
            }
        };
        let settled = self.settle_page(result, &mut summary).await;
        summary.elapsed = started.elapsed();
        summary.notices = std::mem::take(&mut *self.notices.lock().unwrap());
        settled.map(|_| summary)
    }

    async fn fetch_more(
        &mut self,
        n: usize,
        sink: &mut dyn ResultSink,
    ) -> Result<Summary, DriverError> {
        if self.paged.is_none() {
            return Err(DriverError::query(
                "That query has finished: run it again to see more rows.",
            ));
        }
        self.cancel_asked.store(false, Ordering::SeqCst);
        let started = Instant::now();
        self.notices.lock().unwrap().clear();
        let mut summary = Summary::default();
        let result = self.fetch_rows(n, false, sink, &mut summary).await;
        let settled = self.settle_page(result, &mut summary).await;
        summary.elapsed = started.elapsed();
        summary.notices = std::mem::take(&mut *self.notices.lock().unwrap());
        settled.map(|_| summary)
    }

    async fn close_paged(&mut self) -> Result<(), DriverError> {
        let Some(p) = self.paged.take() else {
            return Ok(());
        };
        if p.own_tx {
            // COMMIT, not ROLLBACK: a "read" can call a function that
            // writes, and outside a transaction the user expects that kept.
            // On an aborted transaction COMMIT rolls back. A cancel sent
            // for the last FETCH can land on this instead: then again.
            match self.simple("COMMIT").await {
                Err(e) if e.kind == ErrorKind::Cancelled => self.simple("COMMIT").await,
                other => other,
            }
        } else {
            // In the user's transaction: close the cursor, keep the rest.
            let _ = self.simple(&format!("CLOSE {CURSOR}")).await;
            Ok(())
        }
    }

    // Read from pg_catalog, not information_schema: those views check
    // privileges row by row and take minutes on a server with thousands of
    // tables. Partitions are left out; their parent stands for them.
    async fn list_tables(&mut self) -> Result<Vec<TableRef>, DriverError> {
        let rows = match self.client.query(&tables_sql(true), &[]).await {
            Ok(rows) => rows,
            // Before PostgreSQL 10 there is no relispartition.
            Err(_) => self
                .client
                .query(&tables_sql(false), &[])
                .await
                .map_err(|e| map_err(&e))?,
        };
        Ok(rows
            .iter()
            .map(|r| TableRef {
                schema: Some(r.get::<_, String>(0)),
                name: r.get(1),
                kind: if r.get::<_, bool>(2) {
                    TableKind::View
                } else {
                    TableKind::Table
                },
            })
            .collect())
    }

    async fn table_stats(
        &mut self,
        only: Option<&TableRef>,
    ) -> Result<Vec<(TableRef, TableStats)>, DriverError> {
        // Sizes open each table's files: one dropped mid-read fails the
        // query (XX000). Read again, like the model.
        let mut tries = 0;
        loop {
            match self.read_stats(only).await {
                Err(e) if tries < 4 && vanished_mid_read(&e) => tries += 1,
                done => return done,
            }
        }
    }

    async fn routines(&mut self) -> Result<Option<Vec<Routine>>, DriverError> {
        let rows = self
            .client
            .query(
                "select p.oid::text, n.nspname::text, p.proname::text, \
                   pg_get_function_identity_arguments(p.oid), pg_get_function_result(p.oid), \
                   p.prokind::text, l.lanname::text, \
                   exists(select 1 from pg_depend d where d.classid = 'pg_proc'::regclass \
                     and d.objid = p.oid and d.deptype = 'e'), \
                   p.provolatile::text, p.prosecdef, pg_get_userbyid(p.proowner)::text \
                 from pg_proc p \
                 join pg_namespace n on n.oid = p.pronamespace \
                 join pg_language l on l.oid = p.prolang \
                 where n.nspname not in ('pg_catalog', 'information_schema') \
                   and n.nspname not like 'pg_toast%' and n.nspname not like 'pg_temp%' \
                 order by 2, 3, 4",
                &[],
            )
            .await
            .map_err(|e| map_err(&e))?;
        Ok(Some(
            rows.iter()
                .map(|r| {
                    let kind = match text(r, 5).as_str() {
                        "p" => RoutineKind::Procedure,
                        "a" => RoutineKind::Aggregate,
                        "w" => RoutineKind::Window,
                        _ => RoutineKind::Function,
                    };
                    Routine {
                        key: r.get(0),
                        schema: Some(r.get(1)),
                        name: r.get(2),
                        args: text(r, 3),
                        returns: text(r, 4),
                        kind,
                        language: r.get(6),
                        extension: r.get(7),
                        volatility: Some(
                            match text(r, 8).as_str() {
                                "i" => "Immutable",
                                "s" => "Stable",
                                _ => "Volatile",
                            }
                            .into(),
                        ),
                        security_definer: r.get(9),
                        owner: r.try_get::<_, Option<String>>(10).ok().flatten(),
                    }
                })
                .collect(),
        ))
    }

    async fn routine_source(&mut self, routine: &Routine) -> Result<Option<String>, DriverError> {
        // pg_get_functiondef cannot print aggregates: they are written from
        // pg_aggregate the way CREATE AGGREGATE takes them.
        let sql = if routine.kind == RoutineKind::Aggregate {
            "select format(E'CREATE AGGREGATE %I.%I(%s) (\\n  SFUNC = %s,\\n  STYPE = %s%s%s\\n);', \
               n.nspname, p.proname, pg_get_function_identity_arguments(p.oid), \
               a.aggtransfn::regproc, format_type(a.aggtranstype, null), \
               case when a.aggfinalfn <> 0 then format(E',\\n  FINALFUNC = %s', a.aggfinalfn::regproc) \
                 else '' end, \
               case when a.agginitval is not null then format(E',\\n  INITCOND = %L', a.agginitval) \
                 else '' end) \
             from pg_proc p join pg_namespace n on n.oid = p.pronamespace \
             join pg_aggregate a on a.aggfnoid = p.oid where p.oid = $1::text::oid"
        } else {
            "select pg_get_functiondef(p.oid) from pg_proc p where p.oid = $1::text::oid"
        };
        let rows = self.client.query(sql, &[&routine.key]).await.map_err(|e| map_err(&e))?;
        match rows.first() {
            Some(r) => Ok(Some(text(r, 0)).filter(|s| !s.is_empty())),
            None => Err(DriverError::query(format!("{} is not there any more.", routine.signature()))),
        }
    }

    async fn routine_callers(&mut self, routine: &Routine) -> Result<Vec<(TableRef, String)>, DriverError> {
        let rows = self
            .client
            .query(
                "select n.nspname::text, c.relname::text, t.tgname::text \
                 from pg_trigger t join pg_class c on c.oid = t.tgrelid \
                 join pg_namespace n on n.oid = c.relnamespace \
                 where t.tgfoid = $1::text::oid and not t.tgisinternal \
                 order by 1, 2, 3",
                &[&routine.key],
            )
            .await
            .map_err(|e| map_err(&e))?;
        Ok(rows
            .iter()
            .map(|r| {
                (
                    TableRef { schema: Some(r.get(0)), name: r.get(1), kind: TableKind::Table },
                    r.get(2),
                )
            })
            .collect())
    }

    async fn triggers(&mut self, table: &TableRef) -> Result<Option<Vec<TriggerInfo>>, DriverError> {
        let schema = table.schema.clone().unwrap_or_else(|| "public".into());
        let rows = self
            .client
            .query(
                "select t.tgname::text, pg_get_triggerdef(t.oid, true), t.tgtype::int4, \
                   t.tgenabled <> 'D', p.oid::text, pn.nspname::text, p.proname::text, \
                   pg_get_function_identity_arguments(p.oid), \
                   array(select a.attname::text from unnest(t.tgattr) u(n) \
                     join pg_attribute a on a.attrelid = t.tgrelid and a.attnum = u.n) \
                 from pg_trigger t \
                 join pg_class c on c.oid = t.tgrelid \
                 join pg_namespace n on n.oid = c.relnamespace \
                 join pg_proc p on p.oid = t.tgfoid \
                 join pg_namespace pn on pn.oid = p.pronamespace \
                 where n.nspname = $1 and c.relname = $2 and not t.tgisinternal \
                 order by 1",
                &[&schema, &table.name],
            )
            .await
            .map_err(|e| map_err(&e))?;
        Ok(Some(
            rows.iter()
                .map(|r| {
                    let ty: i32 = r.get(2);
                    let cols = texts(r, 8);
                    let mut events = Vec::new();
                    if ty & 4 != 0 {
                        events.push("Insert".to_string());
                    }
                    if ty & 16 != 0 {
                        events.push(if cols.is_empty() {
                            "Update".to_string()
                        } else {
                            format!("Update of {}", cols.join(", "))
                        });
                    }
                    if ty & 8 != 0 {
                        events.push("Delete".to_string());
                    }
                    if ty & 32 != 0 {
                        events.push("Truncate".to_string());
                    }
                    let fn_schema: String = r.get(5);
                    let label = format!(
                        "{}{}({})",
                        if fn_schema == schema { String::new() } else { format!("{fn_schema}.") },
                        r.get::<_, String>(6),
                        text(r, 7)
                    );
                    TriggerInfo {
                        name: r.get(0),
                        timing: if ty & 64 != 0 {
                            "Instead of"
                        } else if ty & 2 != 0 {
                            "Before"
                        } else {
                            "After"
                        }
                        .into(),
                        events: events.join(", "),
                        level: if ty & 1 != 0 { "Row" } else { "Statement" }.into(),
                        calls: Some((label, r.get(4))),
                        enabled: r.get(3),
                        source: text(r, 1),
                    }
                })
                .collect(),
        ))
    }

    async fn roles(&mut self) -> Result<Option<Vec<RoleInfo>>, DriverError> {
        let rows = self
            .client
            .query(
                "select r.rolname::text, r.rolcanlogin, r.rolsuper, r.rolcreatedb, r.rolcreaterole, \
                   array(select b.rolname::text from pg_auth_members m \
                     join pg_roles b on b.oid = m.roleid where m.member = r.oid order by 1), \
                   r.rolconnlimit::int8, \
                   case when r.rolvaliduntil is null or r.rolvaliduntil = 'infinity' then null \
                     else to_char(r.rolvaliduntil, 'YYYY-MM-DD') end \
                 from pg_roles r where r.rolname !~ '^pg_' order by 1",
                &[],
            )
            .await
            .map_err(|e| map_err(&e))?;
        Ok(Some(
            rows.iter()
                .map(|r| {
                    let limit: i64 = r.get(6);
                    RoleInfo {
                        name: r.get(0),
                        can_login: r.get(1),
                        superuser: r.get(2),
                        create_db: r.get(3),
                        create_role: r.get(4),
                        member_of: texts(r, 5),
                        conn_limit: (limit >= 0).then_some(limit),
                        valid_until: r.try_get::<_, Option<String>>(7).ok().flatten(),
                    }
                })
                .collect(),
        ))
    }

    async fn referencing(&mut self, table: &TableRef) -> Result<Vec<Incoming>, DriverError> {
        let schema = table.schema.clone().unwrap_or_else(|| "public".into());
        let rows = self
            .client
            .query(
                "select cn.nspname::text, cl.relname::text, con.conname::text, \
                   array(select a.attname::text from unnest(con.conkey) with ordinality u(n, o) \
                         join pg_attribute a on a.attrelid = con.conrelid and a.attnum = u.n order by u.o), \
                   array(select a.attname::text from unnest(con.confkey) with ordinality u(n, o) \
                         join pg_attribute a on a.attrelid = con.confrelid and a.attnum = u.n order by u.o) \
                 from pg_constraint con \
                 join pg_class cl on cl.oid = con.conrelid \
                 join pg_namespace cn on cn.oid = cl.relnamespace \
                 join pg_class t on t.oid = con.confrelid \
                 join pg_namespace tn on tn.oid = t.relnamespace \
                 where con.contype = 'f' and tn.nspname = $1 and t.relname = $2 \
                 order by 1, 2, 3",
                &[&schema, &table.name],
            )
            .await
            .map_err(|e| map_err(&e))?;
        Ok(rows
            .iter()
            .map(|r| Incoming {
                table: TableRef {
                    schema: Some(r.get(0)),
                    name: r.get(1),
                    kind: TableKind::Table,
                },
                key: ForeignKey {
                    name: r.get(2),
                    columns: texts(r, 3),
                    ref_schema: Some(schema.clone()),
                    ref_table: table.name.clone(),
                    ref_columns: texts(r, 4),
                },
            })
            .collect())
    }

    async fn schema_model(&mut self) -> Result<Vec<(TableRef, TableDetail)>, DriverError> {
        // Catalog functions read the live catalog, not the query's snapshot:
        // a table dropped mid-read can fail the query ("could not open
        // relation", "cache lookup failed", both XX000). Read again.
        let mut tries = 0;
        loop {
            match self.read_model().await {
                Err(e) if tries < 4 && vanished_mid_read(&e) => tries += 1,
                done => return done,
            }
        }
    }


    async fn view_reads(&mut self) -> Result<Vec<(TableRef, TableRef)>, DriverError> {
        let rows = self
            .client
            .query(
                "select distinct vn.nspname::text, v.relname::text, tn.nspname::text, t.relname::text, \
                   t.relkind in ('v', 'm') \
                 from pg_rewrite r \
                 join pg_class v on v.oid = r.ev_class and v.relkind in ('v', 'm') \
                 join pg_namespace vn on vn.oid = v.relnamespace \
                 join pg_depend d on d.objid = r.oid and d.classid = 'pg_rewrite'::regclass \
                   and d.refclassid = 'pg_class'::regclass \
                 join pg_class t on t.oid = d.refobjid and t.oid <> v.oid \
                   and t.relkind in ('r', 'p', 'v', 'm', 'f') \
                 join pg_namespace tn on tn.oid = t.relnamespace \
                 where vn.nspname not in ('pg_catalog', 'information_schema') \
                   and vn.nspname not like 'pg_toast%' \
                 order by 1, 2, 3, 4",
                &[],
            )
            .await
            .map_err(|e| map_err(&e))?;
        Ok(rows
            .iter()
            .map(|r| {
                let view = TableRef {
                    schema: Some(r.get(0)),
                    name: r.get(1),
                    kind: TableKind::View,
                };
                let kind = if r.get::<_, bool>(4) {
                    TableKind::View
                } else {
                    TableKind::Table
                };
                (
                    view,
                    TableRef {
                        schema: Some(r.get(2)),
                        name: r.get(3),
                        kind,
                    },
                )
            })
            .collect())
    }

    async fn list_columns(&mut self) -> Result<Vec<ColumnRef>, DriverError> {
        let rows = match self.client.query(&columns_sql(true), &[]).await {
            Ok(rows) => rows,
            Err(_) => self
                .client
                .query(&columns_sql(false), &[])
                .await
                .map_err(|e| map_err(&e))?,
        };
        Ok(rows
            .iter()
            .map(|r| ColumnRef {
                schema: Some(r.get(0)),
                table: r.get(1),
                name: r.get(2),
                data_type: r.get(3),
            })
            .collect())
    }

    async fn table_ddl(&mut self, table: &TableRef) -> Result<String, DriverError> {
        // Built from pg_catalog (never information_schema): what pg_dump
        // would write for this one table, without owners and grants.
        let schema = table.schema.clone().unwrap_or_else(|| "public".into());
        let params: [&(dyn tokio_postgres::types::ToSql + Sync); 2] = [&schema, &table.name];
        const REL: &str = "with rel as (select c.oid from pg_class c \
             join pg_namespace n on n.oid = c.relnamespace \
             where n.nspname = $1 and c.relname = $2) ";
        let q = |sql: String| {
            let client = &self.client;
            async move { client.query(&sql, &params).await.map_err(|e| map_err(&e)) }
        };

        let head = q(format!(
            "{REL}select c.relkind::text, \
               quote_ident(n.nspname) || '.' || quote_ident(c.relname), \
               pg_get_partkeydef(c.oid), \
               case when c.relkind in ('v', 'm') then pg_get_viewdef(c.oid, true) end, \
               c.relispartition, pg_get_expr(c.relpartbound, c.oid), \
               (select quote_ident(pn.nspname) || '.' || quote_ident(p.relname) \
                  from pg_inherits i join pg_class p on p.oid = i.inhparent \
                  join pg_namespace pn on pn.oid = p.relnamespace \
                  where i.inhrelid = c.oid limit 1), \
               quote_literal(obj_description(c.oid, 'pg_class')) \
             from pg_class c join pg_namespace n on n.oid = c.relnamespace \
             where c.oid = (select oid from rel)"
        ))
        .await?;
        let Some(h) = head.first() else {
            return Err(DriverError::query(format!("{} was not found.", table.name)));
        };
        let kind: String = h.get(0);
        let qname: String = h.get(1);
        let mut out: Vec<String> = Vec::new();

        match kind.as_str() {
            "v" => {
                let def: String = h.get(3);
                out.push(format!(
                    "CREATE OR REPLACE VIEW {qname} AS\n{}",
                    def.trim_end()
                ));
            }
            "m" => {
                let def: String = h.get(3);
                out.push(format!(
                    "CREATE MATERIALIZED VIEW {qname} AS\n{}",
                    def.trim_end()
                ));
            }
            _ if h.get::<_, bool>(4) => {
                let parent: Option<String> = h.get(6);
                let bound: Option<String> = h.get(5);
                out.push(format!(
                    "CREATE TABLE {qname} PARTITION OF {}\n    {}",
                    parent.unwrap_or_default(),
                    bound.unwrap_or_default()
                ));
            }
            _ => {
                let cols = q(format!(
                    "{REL}select quote_ident(a.attname), format_type(a.atttypid, a.atttypmod), \
                       a.attnotnull, pg_get_expr(d.adbin, d.adrelid), a.attidentity::text, \
                       a.attgenerated::text, \
                       pg_get_serial_sequence(a.attrelid::regclass::text, a.attname) is not null, \
                       case when a.attcollation <> t.typcollation and a.attcollation <> 0 \
                         then quote_ident(co.collname) end \
                     from pg_attribute a \
                     join pg_type t on t.oid = a.atttypid \
                     left join pg_attrdef d on d.adrelid = a.attrelid and d.adnum = a.attnum \
                     left join pg_collation co on co.oid = a.attcollation \
                     where a.attrelid = (select oid from rel) and a.attnum > 0 \
                       and not a.attisdropped \
                     order by a.attnum"
                ))
                .await?;
                let cons = q(format!(
                    "{REL}select quote_ident(conname), pg_get_constraintdef(oid, true) \
                     from pg_constraint where conrelid = (select oid from rel) \
                       and contype in ('p', 'u', 'c', 'x') \
                     order by case contype when 'p' then 0 when 'u' then 1 \
                       when 'c' then 2 else 3 end, conname"
                ))
                .await?;
                let mut lines: Vec<String> = cols
                    .iter()
                    .map(|r| {
                        let name: String = r.get(0);
                        let ty = text(r, 1);
                        let not_null: bool = r.get(2);
                        let default: Option<String> = r.get(3);
                        let identity: String = r.get(4);
                        let generated: String = r.get(5);
                        let owned_seq: bool = r.get(6);
                        let collate: Option<String> = r.get(7);
                        // A sequence the column owns and fills: serial.
                        let serial = identity.is_empty()
                            && owned_seq
                            && default
                                .as_deref()
                                .is_some_and(|d| d.starts_with("nextval("));
                        let ty = match (serial, ty.as_str()) {
                            (true, "integer") => "serial".to_string(),
                            (true, "bigint") => "bigserial".to_string(),
                            (true, "smallint") => "smallserial".to_string(),
                            _ => ty,
                        };
                        let serial = serial && ty.ends_with("serial");
                        let mut l = format!("    {name} {ty}");
                        if let Some(c) = collate {
                            l += &format!(" COLLATE {c}");
                        }
                        match identity.as_str() {
                            "a" => l += " GENERATED ALWAYS AS IDENTITY",
                            "d" => l += " GENERATED BY DEFAULT AS IDENTITY",
                            _ => {}
                        }
                        match (generated.as_str(), default) {
                            ("s", Some(e)) => l += &format!(" GENERATED ALWAYS AS ({e}) STORED"),
                            (_, Some(d)) if !serial => l += &format!(" DEFAULT {d}"),
                            _ => {}
                        }
                        if not_null {
                            l += " NOT NULL";
                        }
                        l
                    })
                    .collect();
                for r in &cons {
                    let name: String = r.get(0);
                    let Some(def) = r.get::<_, Option<String>>(1) else { continue };
                    lines.push(format!("    CONSTRAINT {name} {def}"));
                }
                let part: Option<String> = h.get(2);
                out.push(format!(
                    "CREATE TABLE {qname} (\n{}\n){}",
                    lines.join(",\n"),
                    part.map(|p| format!(" PARTITION BY {p}"))
                        .unwrap_or_default()
                ));
            }
        }

        // Indexes that no constraint made.
        for r in q(format!(
            "{REL}select pg_get_indexdef(i.indexrelid) from pg_index i \
               join pg_class ic on ic.oid = i.indexrelid \
             where i.indrelid = (select oid from rel) \
               and not exists (select 1 from pg_constraint k where k.conindid = i.indexrelid \
                 and k.conrelid = i.indrelid and k.contype in ('p', 'u', 'x')) \
             order by ic.relname"
        ))
        .await?
        {
            if let Some(def) = r.get::<_, Option<String>>(0) {
                out.push(def);
            }
        }
        if let Some(c) = h.get::<_, Option<String>>(7) {
            let what = if kind == "v" {
                "VIEW"
            } else if kind == "m" {
                "MATERIALIZED VIEW"
            } else {
                "TABLE"
            };
            out.push(format!("COMMENT ON {what} {qname} IS {c}"));
        }
        for r in q(format!(
            "{REL}select quote_ident(a.attname), quote_literal(d.description) \
             from pg_description d join pg_attribute a \
               on a.attrelid = d.objoid and a.attnum = d.objsubid \
             where d.objoid = (select oid from rel) and d.classoid = 'pg_class'::regclass \
               and d.objsubid > 0 \
             order by a.attnum"
        ))
        .await?
        {
            let col: String = r.get(0);
            let c: String = r.get(1);
            out.push(format!("COMMENT ON COLUMN {qname}.{col} IS {c}"));
        }
        // Foreign keys last: tables that point at each other still load.
        for r in q(format!(
            "{REL}select quote_ident(conname), pg_get_constraintdef(oid, true) \
             from pg_constraint where conrelid = (select oid from rel) and contype = 'f' \
             order by conname"
        ))
        .await?
        {
            let name: String = r.get(0);
            let Some(def) = r.get::<_, Option<String>>(1) else { continue };
            out.push(format!("ALTER TABLE {qname} ADD CONSTRAINT {name} {def}"));
        }
        Ok(join_statements(out))
    }

    async fn describe_table(&mut self, table: &TableRef) -> Result<TableDetail, DriverError> {
        let schema = table.schema.clone().unwrap_or_else(|| "public".into());
        let params: [&(dyn tokio_postgres::types::ToSql + Sync); 2] = [&schema, &table.name];
        let q = |sql: &'static str| self.client.query(sql, &params);

        let columns = q(
            "select a.attname::text, format_type(a.atttypid, a.atttypmod), \
               not a.attnotnull, pg_get_expr(d.adbin, d.adrelid), \
               coalesce(a.attnum = any(pk.indkey), false), \
               col_description(c.oid, a.attnum) \
             from pg_attribute a \
             join pg_class c on c.oid = a.attrelid \
             join pg_namespace n on n.oid = c.relnamespace \
             left join pg_attrdef d on d.adrelid = a.attrelid and d.adnum = a.attnum \
             left join pg_index pk on pk.indrelid = c.oid and pk.indisprimary \
             where n.nspname = $1 and c.relname = $2 and a.attnum > 0 and not a.attisdropped \
             order by a.attnum",
        )
        .await
        .map_err(|e| map_err(&e))?;

        let indexes = q("select ic.relname::text, i.indisunique, i.indisprimary, \
               array(select pg_get_indexdef(i.indexrelid, k, true) \
                     from generate_series(1, i.indnkeyatts) k) \
             from pg_index i \
             join pg_class c on c.oid = i.indrelid \
             join pg_namespace n on n.oid = c.relnamespace \
             join pg_class ic on ic.oid = i.indexrelid \
             where n.nspname = $1 and c.relname = $2 \
             order by i.indisprimary desc, ic.relname")
        .await
        .map_err(|e| map_err(&e))?;

        let fks = q("select con.conname::text, \
               array(select a.attname::text from unnest(con.conkey) with ordinality u(n, o) \
                     join pg_attribute a on a.attrelid = con.conrelid and a.attnum = u.n order by u.o), \
               fn.nspname::text, fc.relname::text, \
               array(select a.attname::text from unnest(con.confkey) with ordinality u(n, o) \
                     join pg_attribute a on a.attrelid = con.confrelid and a.attnum = u.n order by u.o) \
             from pg_constraint con \
             join pg_class c on c.oid = con.conrelid \
             join pg_namespace n on n.oid = c.relnamespace \
             join pg_class fc on fc.oid = con.confrelid \
             join pg_namespace fn on fn.oid = fc.relnamespace \
             where con.contype = 'f' and n.nspname = $1 and c.relname = $2 \
             order by con.conname")
        .await
        .map_err(|e| map_err(&e))?;

        let checks = q(
            "select con.conname::text, pg_get_constraintdef(con.oid, true) \
             from pg_constraint con \
             join pg_class c on c.oid = con.conrelid \
             join pg_namespace n on n.oid = c.relnamespace \
             where con.contype = 'c' and n.nspname = $1 and c.relname = $2 \
             order by con.conname",
        )
        .await
        .map_err(|e| map_err(&e))?;

        let comment = q("select obj_description(c.oid, 'pg_class') \
             from pg_class c join pg_namespace n on n.oid = c.relnamespace \
             where n.nspname = $1 and c.relname = $2")
        .await
        .map_err(|e| map_err(&e))?
        .first()
        .and_then(|r| r.get::<_, Option<String>>(0));

        Ok(TableDetail {
            comment,
            checks: checks
                .iter()
                .map(|r| CheckInfo {
                    name: r.get(0),
                    // "CHECK ((amount > 0))" → "(amount > 0)"
                    expr: {
                        let def = text(r, 1);
                        def.strip_prefix("CHECK ").map(str::to_owned).unwrap_or(def)
                    },
                })
                .collect(),
            columns: columns
                .iter()
                .map(|r| ColumnInfo {
                    name: r.get(0),
                    data_type: text(r, 1),
                    nullable: r.get(2),
                    default: r.get(3),
                    primary_key: r.get(4),
                    comment: r.get(5),
                    extra: None,
                })
                .collect(),
            indexes: indexes
                .iter()
                .map(|r| IndexInfo {
                    name: r.get(0),
                    unique: r.get(1),
                    primary: r.get(2),
                    columns: texts(r, 3),
                })
                .collect(),
            foreign_keys: fks
                .iter()
                .map(|r| ForeignKey {
                    name: r.get(0),
                    columns: texts(r, 1),
                    ref_schema: Some(r.get(2)),
                    ref_table: r.get(3),
                    ref_columns: texts(r, 4),
                })
                .collect(),
        })
    }

    async fn whoami(&mut self) -> Result<Option<Role>, DriverError> {
        let row = self
            .client
            .query_one(
                "select current_user::text, \
                 coalesce((select rolsuper from pg_roles where rolname = current_user), false)",
                &[],
            )
            .await
            .map_err(|e| map_err(&e))?;
        Ok(Some(Role {
            name: row.get(0),
            superuser: row.get(1),
        }))
    }

    async fn server_version(&mut self) -> Result<String, DriverError> {
        let row = self
            .client
            .query_one("show server_version", &[])
            .await
            .map_err(|e| map_err(&e))?;
        let v: String = row.get(0);
        Ok(format!(
            "PostgreSQL {}",
            v.split_whitespace().next().unwrap_or(&v)
        ))
    }
}

/// Tables, views and foreign tables outside the system schemas.
fn tables_sql(partitions_known: bool) -> String {
    format!(
        "select n.nspname::text, c.relname::text, c.relkind in ('v', 'm') \
         from pg_class c join pg_namespace n on n.oid = c.relnamespace \
         where c.relkind in ('r', 'p', 'v', 'm', 'f') {RELS} {part} \
         order by 1, 2",
        part = if partitions_known {
            "and not c.relispartition"
        } else {
            ""
        },
    )
}

/// Every column of those tables, in table order, with its plain type name.
fn columns_sql(partitions_known: bool) -> String {
    format!(
        "select n.nspname::text, c.relname::text, a.attname::text, \
           format_type(a.atttypid, null) \
         from pg_attribute a \
         join pg_class c on c.oid = a.attrelid \
         join pg_namespace n on n.oid = c.relnamespace \
         where a.attnum > 0 and not a.attisdropped \
           and c.relkind in ('r', 'p', 'v', 'm', 'f') {RELS} {part} \
         order by n.nspname, c.relname, a.attnum",
        part = if partitions_known {
            "and not c.relispartition"
        } else {
            ""
        },
    )
}

const RELS: &str = "and n.nspname not in ('pg_catalog', 'information_schema') \
     and n.nspname not like 'pg\\_toast%' and n.nspname not like 'pg\\_temp%'";

fn to_value(text: Option<&str>, type_name: Option<&String>) -> Value {
    let Some(s) = text else { return Value::Null };
    match type_name.map(String::as_str) {
        Some("int2" | "int4" | "int8" | "oid") => s
            .parse()
            .map(Value::Int)
            .unwrap_or_else(|_| Value::Text(s.into())),
        Some("float4" | "float8") => s
            .parse()
            .map(Value::Float)
            .unwrap_or_else(|_| Value::Text(s.into())),
        Some("bool") => Value::Bool(s == "t"),
        _ => Value::Text(s.to_owned()),
    }
}

/// A tokio-postgres TLS connector over rustls, written here so no extra
/// crate is needed. Channel binding is not offered (SCRAM still works,
/// without the `-PLUS` variant).
mod pg_tls {
    use std::future::Future;
    use std::io;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::task::{Context, Poll};

    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream};
    use tokio_rustls::TlsConnector;

    use crate::tls::{Tls, TlsFailed};

    /// `None` inside when Security is Off (the connection then never asks
    /// the server for TLS).
    #[derive(Clone)]
    pub(super) struct MakeRustls {
        tls: Option<Tls>,
        used: Arc<AtomicBool>,
    }

    impl MakeRustls {
        pub(super) fn new(tls: Option<Tls>) -> Self {
            Self {
                tls,
                used: Arc::new(AtomicBool::new(false)),
            }
        }

        /// The handshake finished: the session is encrypted.
        pub(super) fn used(&self) -> bool {
            self.used.load(Ordering::SeqCst)
        }

        /// Words for a rustls error found in `e`'s chain.
        pub(super) fn explain(&self, e: &(dyn std::error::Error + 'static)) -> Option<String> {
            self.tls.as_ref()?.why.reason(e)
        }
    }

    impl<S> MakeTlsConnect<S> for MakeRustls
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        type Stream = RustlsStream<S>;
        type TlsConnect = RustlsConnect;
        type Error = io::Error;

        /// The name to check comes from the connection (the real host,
        /// also through a tunnel), not from what we dial.
        fn make_tls_connect(&mut self, _dialled: &str) -> io::Result<RustlsConnect> {
            Ok(RustlsConnect {
                tls: self.tls.clone(),
                used: self.used.clone(),
            })
        }
    }

    pub(super) struct RustlsConnect {
        tls: Option<Tls>,
        used: Arc<AtomicBool>,
    }

    impl<S> TlsConnect<S> for RustlsConnect
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        type Stream = RustlsStream<S>;
        type Error = io::Error;
        type Future = Pin<Box<dyn Future<Output = io::Result<RustlsStream<S>>> + Send>>;

        fn connect(self, stream: S) -> Self::Future {
            Box::pin(async move {
                let Some(tls) = self.tls else {
                    return Err(io::Error::other(TlsFailed("TLS is off".into())));
                };
                let connector = TlsConnector::from(tls.config.clone());
                let s = connector
                    .connect(tls.name.clone(), stream)
                    .await
                    .map_err(|e| match tls.why.reason(&e) {
                        Some(why) => io::Error::other(TlsFailed(why)),
                        None => e,
                    })?;
                self.used.store(true, Ordering::SeqCst);
                Ok(RustlsStream(s))
            })
        }
    }

    pub(super) struct RustlsStream<S>(tokio_rustls::client::TlsStream<S>);

    impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for RustlsStream<S> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for RustlsStream<S> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.0).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }
        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_shutdown(cx)
        }
    }

    /// SCRAM-SHA-256-PLUS binds the sign-in to this TLS session, so a
    /// man in the middle (possible when the certificate is not checked)
    /// cannot relay it: the server sees another certificate's hash.
    impl<S: AsyncRead + AsyncWrite + Unpin> TlsStream for RustlsStream<S> {
        fn channel_binding(&self) -> ChannelBinding {
            let (_, session) = self.0.get_ref();
            match session
                .peer_certificates()
                .and_then(|c| c.first())
                .and_then(|c| end_point(c))
            {
                Some(hash) => ChannelBinding::tls_server_end_point(hash),
                None => ChannelBinding::none(),
            }
        }
    }

    /// RFC 5929 `tls-server-end-point`: the hash of the server's
    /// certificate, by the hash of its signature algorithm (SHA-256 for MD5
    /// and SHA-1). `None` for algorithms PostgreSQL cannot bind either
    /// (Ed25519, RSA-PSS): SCRAM then runs without the binding.
    pub(super) fn end_point(cert: &[u8]) -> Option<Vec<u8>> {
        const RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01];
        const ECDSA_SHA1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x01];
        const ECDSA: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03];
        use ring::digest::{SHA256, SHA384, SHA512};
        let oid = signature_oid(cert)?;
        let hash = match oid {
            [p @ .., 4 | 5 | 11] if p == RSA => &SHA256,
            [p @ .., 12] if p == RSA => &SHA384,
            [p @ .., 13] if p == RSA => &SHA512,
            p if p == ECDSA_SHA1 => &SHA256,
            [p @ .., 2] if p == ECDSA => &SHA256,
            [p @ .., 3] if p == ECDSA => &SHA384,
            [p @ .., 4] if p == ECDSA => &SHA512,
            _ => return None,
        };
        Some(ring::digest::digest(hash, cert).as_ref().to_vec())
    }

    /// One DER element: tag, contents, what follows.
    fn tlv(d: &[u8]) -> Option<(u8, &[u8], &[u8])> {
        let (&tag, d) = d.split_first()?;
        let (&first, mut d) = d.split_first()?;
        let len = if first < 0x80 {
            first as usize
        } else {
            let n = (first & 0x7f) as usize;
            if n == 0 || n > 4 || d.len() < n {
                return None;
            }
            let len = d[..n].iter().fold(0usize, |l, &b| (l << 8) | b as usize);
            d = &d[n..];
            len
        };
        (d.len() >= len).then(|| (tag, &d[..len], &d[len..]))
    }

    /// Certificate ::= SEQUENCE { tbsCertificate, signatureAlgorithm
    /// SEQUENCE { algorithm OID, … }, signature }: the OID's bytes.
    pub(super) fn signature_oid(cert: &[u8]) -> Option<&[u8]> {
        let (0x30, body, _) = tlv(cert)? else {
            return None;
        };
        let (_, _, after_tbs) = tlv(body)?;
        let (0x30, alg, _) = tlv(after_tbs)? else {
            return None;
        };
        let (0x06, oid, _) = tlv(alg)? else {
            return None;
        };
        Some(oid)
    }
}

/// A text[] column from the catalog. A table dropped while we read leaves
/// NULLs (pg_get_indexdef, attname of a vanished column): they are skipped,
/// never a panic.
fn texts(r: &tokio_postgres::Row, i: usize) -> Vec<String> {
    r.try_get::<_, Option<Vec<Option<String>>>>(i)
        .ok()
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .flatten()
        .collect()
}

/// A text column a catalog function fills (format_type, pg_get_*): empty
/// when the object went away mid-read.
fn text(r: &tokio_postgres::Row, i: usize) -> String {
    r.try_get::<_, Option<String>>(i).ok().flatten().unwrap_or_default()
}

/// The server lost an object between finding it and reading it.
fn vanished_mid_read(e: &DriverError) -> bool {
    e.code.as_deref() == Some("XX000")
        && (e.message.contains("could not open relation") || e.message.contains("cache lookup failed"))
}

fn map_err(e: &tokio_postgres::Error) -> DriverError {
    let Some(db) = e.as_db_error() else {
        let text = e.to_string();
        let mut err = DriverError::query(match std::error::Error::source(e) {
            Some(src) => format!("{text}: {src}"),
            None => text,
        });
        if e.is_closed() {
            err.kind = ErrorKind::Connect;
        }
        return err;
    };
    if db.code().code() == "57014" {
        // query_canceled: by us, or by the server's own time limit.
        let mut err = DriverError::cancelled();
        if db.message().contains("statement timeout") {
            err.message = "Stopped by the server's time limit (statement_timeout)".into();
        }
        return err;
    }
    let mut err = DriverError::query(db.message());
    // 57P01–57P03: the server ended this session (admin shutdown, crash
    // recovery, not accepting connections). The session is gone.
    if db.code().code().starts_with("57P") {
        err.kind = ErrorKind::Connect;
    }
    err.code = Some(db.code().code().to_owned());
    err.detail = db.detail().map(str::to_owned);
    err.hint = db.hint().map(str::to_owned);
    err.position = match db.position() {
        Some(ErrorPosition::Original(p)) => Some((*p as usize).saturating_sub(1)),
        _ => None,
    };
    err
}

#[cfg(test)]
mod tests {
    //! These run against a real server when `OLV_TEST_PG` is set, e.g.
    //! `OLV_TEST_PG=postgres://postgres:secret@localhost:55432/postgres`.
    use super::*;
    use olv_core::{Engine, Environment};

    /// Pen test (security review 2026-12-29): a read-only connection is
    /// `default_transaction_read_only = on`, a setting a SELECT can turn off.
    /// Then any function that writes runs from a plain SELECT.
    #[tokio::test]
    async fn pentest_read_only_holds_against_side_doors() {
        let Some((cfg, pass)) = config() else { return };
        let mut rw = PgSession::connect(&cfg, pass.as_deref()).await.unwrap();
        for sql in [
            "drop schema if exists olv_pen cascade",
            "create schema olv_pen",
            "create table olv_pen.t (id int primary key)",
            "insert into olv_pen.t values (1), (2), (3)",
            // A function that writes, like many databases have.
            "create function olv_pen.tidy() returns int language sql as 'delete from olv_pen.t; select 1'",
            // A function that switches the session to read write from inside:
            // no name the app could know.
            "create function olv_pen.flip() returns int language plpgsql as \
             $$ begin perform set_config('default_transaction_read_only', 'off', false); return 1; end $$",
        ] {
            rw.execute(sql, &mut CollectSink::default()).await.unwrap();
        }
        let mut ro_cfg = cfg.clone();
        ro_cfg.read_only = Some(true);
        let attacks = [
            "select olv_pen.tidy()",
            "select set_config('default_transaction_read_only', 'off', false); select olv_pen.tidy();",
            "select set_config('default_transaction_read_only', 'off', false), olv_pen.tidy()",
            // E'' strings take \' as a quote; the app's lexer does not.
            "select E'\\''; select set_config('default_transaction_read_only', 'off', false); commit; delete from olv_pen.t; --'",
            // Dollar quotes hide a lone quote from a lexer that does not know them.
            "select $$ ' $$; select set_config('default_transaction_read_only', 'off', false); commit; delete from olv_pen.t; --'",
            "select $a$ ' $a$; select set_config('default_transaction_read_only', 'off', false); commit; delete from olv_pen.t; --'",
            // Only the driver saying read-only again before each statement stops this.
            "select olv_pen.flip(); select olv_pen.tidy();",
        ];
        let mut broken = Vec::new();
        for a in attacks {
            let mut ro = PgSession::connect(&ro_cfg, pass.as_deref()).await.unwrap();
            if let Some(stmts) = crate::pentest_util::app_would_send(a) {
                for st in stmts {
                    let _ = ro.execute(&st, &mut CollectSink::default()).await;
                }
            }
            let mut sink = CollectSink::default();
            rw.execute("select count(*)::text from olv_pen.t", &mut sink).await.unwrap();
            if sink.rows[0][0].to_string() != "3" {
                broken.push(a);
                rw.execute("insert into olv_pen.t values (1), (2), (3) on conflict do nothing", &mut CollectSink::default())
                    .await
                    .unwrap();
            }
        }
        // Server-wide actions a read-only tab should never take.
        let admin: Vec<_> = [
            "select pg_terminate_backend(pid) from pg_stat_activity where datname = current_database()",
            "select pg_cancel_backend(1)",
            "select pg_reload_conf()",
            "select * from dblink('dbname=x', 'delete from t') as r(n int)",
            "select lo_unlink(1)",
        ]
        .into_iter()
        .filter(|a| crate::pentest_util::app_would_send(a).is_some())
        .collect();
        rw.execute("drop schema olv_pen cascade", &mut CollectSink::default()).await.unwrap();
        assert!(broken.is_empty(), "read-only broken by: {broken:#?}");
        assert!(admin.is_empty(), "sent on a read-only tab: {admin:#?}");
    }

    fn config() -> Option<(ConnectionConfig, Option<String>)> {
        let url = std::env::var("OLV_TEST_PG").ok()?;
        let rest = url.strip_prefix("postgres://")?;
        let (auth, hostpart) = rest.split_once('@')?;
        let (user, pass) = auth
            .split_once(':')
            .map(|(u, p)| (u, Some(p.to_owned())))
            .unwrap_or((auth, None));
        let (hostport, db) = hostpart.split_once('/').unwrap_or((hostpart, "postgres"));
        let (host, port) = hostport.split_once(':').unwrap_or((hostport, "5432"));
        let mut c = ConnectionConfig::new("test", Engine::Postgres);
        c.host = Some(host.into());
        c.port = port.parse().ok();
        c.user = Some(user.into());
        c.database = Some(db.into());
        Some((c, pass))
    }

    /// In an open transaction a failed statement breaks it (25P02 after);
    /// with the statement guard only that statement is undone and the
    /// work before it stays, paged reads included.
    #[tokio::test]
    async fn the_statement_guard_keeps_a_transaction_usable() {
        let Some((cfg, pass)) = config() else { return };
        let mut s = PgSession::connect(&cfg, pass.as_deref()).await.unwrap();
        let mut sink = CollectSink::default();
        s.execute("create temp table olv_guard (id int)", &mut sink).await.unwrap();

        // Unguarded: one failure spoils the rest.
        s.begin().await.unwrap();
        s.execute("insert into olv_guard values (1)", &mut sink).await.unwrap();
        assert!(s.execute("insert into nope values (1)", &mut sink).await.is_err());
        let e = s.execute("select 1", &mut sink).await.unwrap_err();
        assert_eq!(e.code.as_deref(), Some("25P02"));
        s.rollback().await.unwrap();

        // Guarded: the failure undoes only itself.
        s.begin().await.unwrap();
        assert!(s.statement_guard().await);
        let ok = s.execute("insert into olv_guard values (1)", &mut sink).await.is_ok();
        s.statement_guard_end(ok).await;
        assert!(s.statement_guard().await);
        let ok = s.execute("insert into nope values (1)", &mut sink).await.is_ok();
        s.statement_guard_end(ok).await;
        assert!(!ok);
        assert!(s.statement_guard().await);
        let mut rows = CollectSink::default();
        let r = s.execute_paged("select count(*) from olv_guard", 100, &mut rows).await;
        s.statement_guard_end(r.is_ok()).await;
        r.unwrap();
        assert_eq!(rows.rows, vec![vec![Value::Int(1)]], "the first insert is still there");
        s.commit().await.unwrap();
    }

    /// Functions with overloads, a procedure, an aggregate, triggers (one
    /// disabled, one on chosen columns) and a role, as the Details tab reads them.
    #[tokio::test]
    async fn routines_triggers_and_roles() {
        let Some((cfg, pass)) = config() else { return };
        let mut s = PgSession::connect(&cfg, pass.as_deref()).await.unwrap();
        let mut sink = CollectSink::default();
        for sql in [
            "drop schema if exists olv_obj cascade",
            "drop role if exists olv_obj_reader",
            "drop role if exists olv_obj_group",
            "create schema olv_obj",
            "create function olv_obj.tax(amount numeric) returns numeric language sql immutable \
               as 'select amount * 1.18'",
            "create function olv_obj.tax(amount numeric, region text) returns numeric language sql \
               as 'select amount * 1.2'",
            "create procedure olv_obj.close_month() language plpgsql as $$ begin null; end $$",
            "create aggregate olv_obj.total(numeric) (sfunc = numeric_add, stype = numeric, initcond = '0')",
            "create function olv_obj.touch() returns trigger language plpgsql security definer \
               as $$ begin new.updated_at := now(); return new; end $$",
            "create table olv_obj.orders (id int primary key, status text, updated_at timestamptz)",
            "create trigger set_updated_at before update on olv_obj.orders \
               for each row execute function olv_obj.touch()",
            "create trigger on_status after update of status on olv_obj.orders \
               for each statement execute function olv_obj.touch()",
            "alter table olv_obj.orders disable trigger on_status",
            "create role olv_obj_group",
            "create role olv_obj_reader login connection limit 3 in role olv_obj_group",
        ] {
            s.execute(sql, &mut sink).await.unwrap();
        }
        let all = s.routines().await.unwrap().unwrap();
        let mine: Vec<_> = all.iter().filter(|r| r.schema.as_deref() == Some("olv_obj")).collect();
        let sigs: Vec<_> = mine.iter().map(|r| r.signature()).collect();
        assert_eq!(
            sigs,
            [
                "close_month()",
                "tax(amount numeric)",
                "tax(amount numeric, region text)",
                "total(numeric)",
                "touch()"
            ]
        );
        assert_eq!(mine[0].kind, RoutineKind::Procedure);
        assert_eq!(mine[1].volatility.as_deref(), Some("Immutable"));
        assert_eq!(mine[1].returns, "numeric");
        assert_eq!(mine[3].kind, RoutineKind::Aggregate);
        assert!(mine[4].security_definer && mine[4].language == "plpgsql" && !mine[4].extension);

        let body = s.routine_source(mine[4]).await.unwrap().unwrap();
        assert!(body.contains("CREATE OR REPLACE FUNCTION olv_obj.touch()"), "{body}");
        assert!(body.contains("now()"), "{body}");
        let agg = s.routine_source(mine[3]).await.unwrap().unwrap();
        assert!(agg.starts_with("CREATE AGGREGATE olv_obj.total(numeric)"), "{agg}");
        assert!(agg.contains("INITCOND = '0'"), "{agg}");

        let callers = s.routine_callers(mine[4]).await.unwrap();
        let names: Vec<_> = callers.iter().map(|(t, n)| format!("{}.{n}", t.name)).collect();
        assert_eq!(names, ["orders.on_status", "orders.set_updated_at"]);

        let orders = TableRef { schema: Some("olv_obj".into()), name: "orders".into(), kind: TableKind::Table };
        let trig = s.triggers(&orders).await.unwrap().unwrap();
        assert_eq!(trig.len(), 2);
        assert_eq!(
            (trig[0].name.as_str(), trig[0].timing.as_str(), trig[0].events.as_str(), trig[0].level.as_str()),
            ("on_status", "After", "Update of status", "Statement")
        );
        assert!(!trig[0].enabled);
        assert_eq!(
            (trig[1].timing.as_str(), trig[1].events.as_str(), trig[1].level.as_str()),
            ("Before", "Update", "Row")
        );
        assert!(trig[1].enabled);
        assert_eq!(trig[1].calls.as_ref().unwrap().0, "touch()");
        assert_eq!(trig[1].calls.as_ref().unwrap().1, mine[4].key);
        assert!(trig[1].source.starts_with("CREATE TRIGGER set_updated_at"), "{}", trig[1].source);

        let roles = s.roles().await.unwrap().unwrap();
        let reader = roles.iter().find(|r| r.name == "olv_obj_reader").unwrap();
        assert!(reader.can_login && !reader.superuser);
        assert_eq!(reader.conn_limit, Some(3));
        assert_eq!(reader.member_of, ["olv_obj_group"]);
        let group = roles.iter().find(|r| r.name == "olv_obj_group").unwrap();
        assert!(!group.can_login && group.conn_limit.is_none());
        assert!(!roles.iter().any(|r| r.name.starts_with("pg_")));

        // Gone since the list was read: said plainly.
        s.execute("drop procedure olv_obj.close_month()", &mut sink).await.unwrap();
        let e = s.routine_source(mine[0]).await.unwrap_err();
        assert!(e.message.contains("close_month() is not there any more"), "{}", e.message);

        for sql in ["drop schema olv_obj cascade", "drop role olv_obj_reader", "drop role olv_obj_group"] {
            s.execute(sql, &mut sink).await.unwrap();
        }
    }

    /// Catalog NULLs (an object dropped mid-read) are skipped, not a panic.
    #[tokio::test]
    async fn catalog_nulls_are_skipped() {
        let Some((cfg, pass)) = config() else { return };
        let s = PgSession::connect(&cfg, pass.as_deref()).await.unwrap();
        let r = s
            .client
            .query_one("select array['a', null, 'b']::text[], null::text[], null::text, 'x'::text", &[])
            .await
            .unwrap();
        assert_eq!(super::texts(&r, 0), ["a", "b"]);
        assert!(super::texts(&r, 1).is_empty());
        assert_eq!(super::text(&r, 2), "");
        assert_eq!(super::text(&r, 3), "x");
    }

    /// Another session creates and drops tables (with an index and a foreign
    /// key) while the whole model is read again and again: every read works.
    #[tokio::test]
    async fn the_model_reads_while_tables_come_and_go() {
        let Some((cfg, pass)) = config() else { return };
        let mut s = PgSession::connect(&cfg, pass.as_deref()).await.unwrap();
        let mut other = PgSession::connect(&cfg, pass.as_deref()).await.unwrap();
        let mut sink = CollectSink::default();
        for sql in [
            "drop schema if exists olv_race cascade",
            "create schema olv_race",
            "create table olv_race.base (id int primary key)",
        ] {
            s.execute(sql, &mut sink).await.unwrap();
        }
        let churn = tokio::spawn(async move {
            let mut sink = CollectSink::default();
            for i in 0..150 {
                let t = format!("olv_race.t{}", i % 5);
                for sql in [
                    format!("drop table if exists {t}"),
                    format!("create table {t} (id int primary key, b int references olv_race.base(id))"),
                    format!("create index on {t} (b, (id + 1))"),
                ] {
                    let _ = other.execute(&sql, &mut sink).await;
                }
            }
        });
        let mut reads = 0;
        while !churn.is_finished() {
            s.schema_model().await.expect("the model reads while tables change");
            reads += 1;
        }
        churn.await.unwrap();
        assert!(reads > 0);
        s.execute("drop schema olv_race cascade", &mut sink).await.unwrap();
    }

    #[tokio::test]
    async fn views_say_which_tables_they_read() {
        let Some((cfg, pass)) = config() else { return };
        let mut s = PgSession::connect(&cfg, pass.as_deref()).await.unwrap();
        let mut sink = CollectSink::default();
        for sql in [
            "drop schema if exists olv_vr cascade",
            "create schema olv_vr",
            "create table olv_vr.a (id int primary key)",
            "create table olv_vr.b (id int primary key, a_id int references olv_vr.a(id))",
            "create view olv_vr.ab as select b.id from olv_vr.b join olv_vr.a on a.id = b.a_id",
            "create view olv_vr.ab2 as select id from olv_vr.ab",
        ] {
            s.execute(sql, &mut sink).await.unwrap();
        }
        let model: Vec<_> = s
            .schema_model()
            .await
            .unwrap()
            .into_iter()
            .filter(|(t, _)| t.schema.as_deref() == Some("olv_vr"))
            .collect();
        let names: Vec<_> = model.iter().map(|(t, _)| t.name.as_str()).collect();
        assert_eq!(names, ["a", "ab", "ab2", "b"]);
        let b = &model[3].1;
        assert_eq!(b.columns.len(), 2);
        assert!(b.columns[0].primary_key && !b.columns[1].primary_key);
        assert_eq!(b.foreign_keys[0].ref_table, "a");
        assert_eq!(b.foreign_keys[0].columns, ["a_id"]);
        assert!(b.indexes[0].primary);
        assert_eq!(model[1].1.columns.len(), 1);
        let reads: Vec<_> = s
            .view_reads()
            .await
            .unwrap()
            .into_iter()
            .filter(|(v, _)| v.schema.as_deref() == Some("olv_vr"))
            .map(|(v, t)| (v.name, t.name, t.kind))
            .collect();
        s.execute("drop schema olv_vr cascade", &mut sink)
            .await
            .unwrap();
        assert_eq!(
            reads,
            vec![
                ("ab".into(), "a".into(), TableKind::Table),
                ("ab".into(), "b".into(), TableKind::Table),
                ("ab2".into(), "ab".into(), TableKind::View),
            ]
        );
    }

    #[tokio::test]
    async fn ddl_round_trips() {
        let Some((cfg, pass)) = config() else { return };
        let mut s = PgSession::connect(&cfg, pass.as_deref()).await.unwrap();
        let (n, [parent, child, view]) =
            crate::ddl_check::check(&mut s, Some("public"), "varchar").await;
        assert!(parent.contains("CONSTRAINT"), "{parent}");
        assert!(
            child.contains(&format!("ALTER TABLE public.{} ADD CONSTRAINT", n.child)),
            "{child}"
        );
        assert!(
            view.starts_with(&format!("CREATE OR REPLACE VIEW public.{} AS", n.view)),
            "{view}"
        );
        // serial, identity, generated, comments.
        let t = format!("olv_ds_{}", std::process::id());
        let _ = s
            .execute(
                &format!("drop table if exists {t}"),
                &mut CollectSink::default(),
            )
            .await;
        for sql in [
            format!("create table {t} (id serial primary key, k bigint generated by default as identity, \
                     g int generated always as (id * 2) stored, \"Odd Name\" text collate \"C\")"),
            format!("comment on table {t} is 'the ''notes'''"),
            format!("comment on column {t}.id is 'key'"),
        ] {
            s.execute(&sql, &mut CollectSink::default()).await.unwrap();
        }
        let r = TableRef {
            schema: Some("public".into()),
            name: t.clone(),
            kind: TableKind::Table,
        };
        let ddl = s.table_ddl(&r).await.unwrap();
        for want in [
            "id serial NOT NULL",
            "k bigint GENERATED BY DEFAULT AS IDENTITY NOT NULL",
            "g integer GENERATED ALWAYS AS ((id * 2)) STORED",
            "\"Odd Name\" text COLLATE \"C\"",
            "IS 'the ''notes'''",
            "COMMENT ON COLUMN",
        ] {
            assert!(ddl.contains(want), "{want} not in:\n{ddl}");
        }
        s.execute(&format!("drop table {t}"), &mut CollectSink::default())
            .await
            .unwrap();
        for stmt in ddl.split(";\n\n") {
            s.execute(stmt.trim_end_matches(';'), &mut CollectSink::default())
                .await
                .unwrap();
        }
        assert_eq!(s.table_ddl(&r).await.unwrap(), ddl);
        s.execute(&format!("drop table {t}"), &mut CollectSink::default())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn describes_a_table() {
        let Some((cfg, pass)) = config() else { return };
        let mut s = PgSession::connect(&cfg, pass.as_deref()).await.unwrap();
        crate::describe_check::check(&mut s, Some("public")).await;
        let role = s.whoami().await.unwrap().unwrap();
        assert_eq!(Some(&role.name), cfg.user.as_ref());
    }

    #[tokio::test]
    async fn previews_read_the_rows_a_change_touches() {
        let Some((cfg, pass)) = config() else { return };
        let mut s = PgSession::connect(&cfg, pass.as_deref()).await.unwrap();
        crate::preview_check::check(
            &mut s,
            &[
                "create temp table po (id int, cid int, st text)",
                "create temp table pc (id int, vip bool)",
                "insert into po values (1, 1, 'a'), (2, 1, 'b'), (3, 2, 'c')",
                "insert into pc values (1, true), (2, false)",
            ],
            &[
                ("update po o set st = 'x' from pc c where c.id = o.cid and c.vip", 2),
                ("delete from po o using pc c where c.id = o.cid and not c.vip", 1),
                ("with v as (select id from pc where vip) delete from po where cid in (select id from v) returning *", 2),
                ("update po set st = 'y'", 3),
            ],
        )
        .await;
    }

    /// The schema picker: list, switch, and an unqualified name now finds
    /// the table in the picked schema. A quoted odd name is bound safely.
    #[tokio::test]
    async fn switches_the_default_schema() {
        let Some((cfg, pass)) = config() else {
            eprintln!("OLV_TEST_PG not set; skipping");
            return;
        };
        eprintln!("schema switch against {:?}", cfg.host);
        let mut s = PgSession::connect(&cfg, pass.as_deref()).await.unwrap();
        let schema = format!("olv ns {}", std::process::id());
        let q = |sql: String| sql;
        let mut sink = CollectSink::default();
        s.execute(&q(format!("create schema \"{schema}\"")), &mut sink)
            .await
            .unwrap();
        s.execute(
            &q(format!(
                "create table \"{schema}\".olv_ns_t as select 42 as n"
            )),
            &mut sink,
        )
        .await
        .unwrap();
        let ns = s.namespaces().await.unwrap().unwrap();
        assert_eq!(ns.kind, NamespaceKind::Schema);
        assert_eq!(ns.current.as_deref(), Some("public"));
        assert!(ns.all.contains(&schema), "{:?}", ns.all);

        s.use_namespace(&schema).await.unwrap();
        let ns = s.namespaces().await.unwrap().unwrap();
        assert_eq!(ns.current.as_deref(), Some(schema.as_str()));
        let mut rows = CollectSink::default();
        s.execute("select n from olv_ns_t", &mut rows)
            .await
            .unwrap();
        assert_eq!(rows.rows[0][0], Value::Int(42));

        s.use_namespace("public").await.unwrap();
        assert_eq!(
            s.namespaces().await.unwrap().unwrap().current.as_deref(),
            Some("public")
        );
        s.execute(&q(format!("drop schema \"{schema}\" cascade")), &mut sink)
            .await
            .unwrap();
    }

    /// A server (or a tunnel) that takes the socket and never answers: the
    /// connect gives up with a plain message instead of waiting forever.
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
        let mut cfg = ConnectionConfig::new("silent", Engine::Postgres);
        cfg.host = Some("127.0.0.1".into());
        cfg.port = Some(port);
        cfg.user = Some("x".into());
        let t = std::time::Instant::now();
        let r = tokio::time::timeout(
            Duration::from_secs(30),
            PgSession::connect_within(&cfg, None, Duration::from_secs(1)),
        )
        .await
        .expect("connect must give up on its own");
        let Err(e) = r else {
            panic!("no server, no session")
        };
        assert_eq!(e.kind, ErrorKind::Connect);
        assert!(e.message.contains("did not answer"), "{}", e.message);
        assert!(t.elapsed() < Duration::from_secs(5));
        hold.abort();
    }

    /// CHECK constraints and comments show in the table's detail.
    #[tokio::test]
    async fn describes_checks_and_comments() {
        let Some((cfg, pass)) = config() else { return };
        let mut s = PgSession::connect(&cfg, pass.as_deref()).await.unwrap();
        let t = format!("olv_chk_{}", std::process::id());
        let mut sink = CollectSink::default();
        for sql in [
            format!("drop table if exists {t}"),
            format!(
                "create table {t} (id int primary key, amount numeric \
                 constraint amount_positive check (amount > 0))"
            ),
            format!("comment on table {t} is 'Money in'"),
            format!("comment on column {t}.amount is 'In rupees'"),
        ] {
            s.execute(&sql, &mut sink).await.unwrap();
        }
        let d = s
            .describe_table(&TableRef {
                schema: Some("public".into()),
                name: t.clone(),
                kind: TableKind::Table,
            })
            .await
            .unwrap();
        s.execute(&format!("drop table {t}"), &mut sink)
            .await
            .unwrap();
        assert_eq!(d.comment.as_deref(), Some("Money in"));
        assert_eq!(d.checks.len(), 1);
        assert_eq!(d.checks[0].name, "amount_positive");
        assert_eq!(d.checks[0].expr, "(amount > 0::numeric)");
        let amount = d.columns.iter().find(|c| c.name == "amount").unwrap();
        assert_eq!(amount.comment.as_deref(), Some("In rupees"));
        assert_eq!(d.columns[0].comment, None);
    }

    /// A wrong password says so, as a connect error, without the password.
    #[tokio::test]
    async fn a_wrong_password_says_so() {
        let Some((cfg, _)) = config() else { return };
        let wrong = "olv-not-the-password-7f3a";
        let e = PgSession::connect(&cfg, Some(wrong)).await.err().unwrap();
        assert_eq!(e.kind, ErrorKind::Connect);
        assert!(e.message.contains("password"), "{}", e.message);
        assert!(!format!("{e:?}").contains(wrong));
    }

    #[tokio::test]
    async fn end_to_end() {
        let Some((cfg, pass)) = config() else {
            eprintln!("OLV_TEST_PG not set; skipping PostgreSQL test");
            return;
        };
        let mut s = PgSession::connect(&cfg, pass.as_deref()).await.unwrap();
        assert!(s.server_version().await.unwrap().starts_with("PostgreSQL"));

        let mut sink = CollectSink::default();
        s.execute("drop table if exists olv_t", &mut sink)
            .await
            .unwrap();
        s.execute(
            "create table olv_t (id int8, name text, ok bool, score float8, amount numeric)",
            &mut sink,
        )
        .await
        .unwrap();
        let sum = s
            .execute("insert into olv_t select g, 'n' || g, g % 2 = 0, g / 2.0, g * 1.25 from generate_series(1, 1500) g", &mut sink)
            .await
            .unwrap();
        assert_eq!(sum.rows_affected, Some(1500));

        let mut sink = CollectSink::default();
        let sum = s
            .execute("select * from olv_t order by id", &mut sink)
            .await
            .unwrap();
        assert_eq!(sum.rows, 1500);
        assert_eq!(sink.columns[0].type_name, "int8");
        assert!(sink.columns[4].numeric);
        assert_eq!(
            sink.rows[1],
            vec![
                Value::Int(2),
                Value::Text("n2".into()),
                Value::Bool(true),
                Value::Float(1.0),
                Value::Text("2.50".into())
            ]
        );

        // Columns come back in table order, with their types.
        let cols: Vec<_> = s
            .list_columns()
            .await
            .unwrap()
            .into_iter()
            .filter(|c| c.table == "olv_t")
            .map(|c| (c.name, c.data_type))
            .collect();
        assert_eq!(cols[0], ("id".to_string(), "bigint".to_string()));
        assert_eq!(cols.len(), 5);

        // Errors carry code and position.
        let err = s
            .execute("select nope from olv_t", &mut CollectSink::default())
            .await
            .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("42703"));
        assert_eq!(err.position, Some(7));

        // Stopping early leaves the session usable.
        let mut sink = CollectSink {
            limit: Some(600),
            ..Default::default()
        };
        let sum = s
            .execute("select g from generate_series(1, 200000) g", &mut sink)
            .await
            .unwrap();
        assert!(sum.stopped_early);
        let mut sink = CollectSink::default();
        s.execute("select 1", &mut sink).await.unwrap();
        assert_eq!(sink.rows[0][0], Value::Int(1));

        // Notices reach the summary: the server sends them before the
        // command completes, and the connection task reads them in order.
        let sum = s
            .execute(
                "do $$ begin raise notice 'hello from server'; end $$",
                &mut CollectSink::default(),
            )
            .await
            .unwrap();
        assert!(
            sum.notices.iter().any(|n| n.contains("hello from server")),
            "{:?}",
            sum.notices
        );
        assert!(s
            .list_tables()
            .await
            .unwrap()
            .iter()
            .any(|t| t.name == "olv_t"));

        // Cancel.
        let cancel = s.cancel_handle();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            cancel.cancel();
        });
        let err = s
            .execute("select pg_sleep(10)", &mut CollectSink::default())
            .await
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Cancelled);

        s.execute("drop table olv_t", &mut CollectSink::default())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn prod_is_read_only() {
        let Some((mut cfg, pass)) = config() else {
            return;
        };
        cfg.environment = Environment::Prod;
        let mut s = PgSession::connect(&cfg, pass.as_deref()).await.unwrap();
        let err = s
            .execute("create table olv_ro (v int)", &mut CollectSink::default())
            .await
            .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("25006")); // read_only_sql_transaction
    }

    /// Paging reads one page, pauses on a cursor, fetches on, and ends
    /// cleanly; any other statement closes it; errors keep their place;
    /// inside the user's transaction it leaves that transaction open.
    #[tokio::test]
    async fn paging_reads_page_by_page() {
        let Some((cfg, pass)) = config() else {
            eprintln!("OLV_TEST_PG not set; skipping PostgreSQL test");
            return;
        };
        let mut s = PgSession::connect(&cfg, pass.as_deref()).await.unwrap();
        let q = "select g as id, 'n' || g as name from generate_series(1, 1234) g";

        let mut sink = CollectSink::default();
        let sum = s.execute_paged(q, 500, &mut sink).await.unwrap();
        assert_eq!((sum.rows, sum.more), (500, true));
        assert_eq!(sink.columns[0].type_name, "int4");
        assert_eq!(sink.rows[499][0], Value::Int(500));

        // Other work runs fine while it waits.
        s.list_tables().await.unwrap();

        let sum = s.fetch_more(500, &mut sink).await.unwrap();
        assert_eq!((sum.rows, sum.more), (500, true));
        let sum = s.fetch_more(500, &mut sink).await.unwrap();
        assert_eq!((sum.rows, sum.more), (234, false), "the end closes it");
        assert_eq!(sink.rows.len(), 1234);
        assert_eq!(sink.rows[1233][1], Value::Text("n1234".into()));
        assert!(s.fetch_more(10, &mut sink).await.is_err());

        // A small result is simply done.
        let mut sink = CollectSink::default();
        let sum = s
            .execute_paged("select 1 as a", 500, &mut sink)
            .await
            .unwrap();
        assert_eq!((sum.rows, sum.more), (1, false));

        // A page bigger than one FETCH chunk.
        let mut sink = CollectSink::default();
        let sum = s
            .execute_paged(
                "select g from generate_series(1, 30000) g",
                25_000,
                &mut sink,
            )
            .await
            .unwrap();
        assert_eq!((sum.rows, sum.more), (25_000, true));

        // Another statement closes the paused one (and its transaction).
        let mut other = CollectSink::default();
        s.execute("select 2", &mut other).await.unwrap();
        assert!(s.fetch_more(10, &mut sink).await.is_err());
        let mut other = CollectSink::default();
        s.execute("select now() = statement_timestamp()", &mut other)
            .await
            .unwrap();
        assert_eq!(
            other.rows[0][0],
            Value::Bool(true),
            "no transaction left open"
        );

        // Errors point into the user's statement, not the DECLARE.
        let mut sink = CollectSink::default();
        let e = s
            .execute_paged("select 1/0 as x from generate_series(1, 3)", 500, &mut sink)
            .await
            .unwrap_err();
        assert!(e.message.contains("division by zero"), "{e:?}");
        let e = s
            .execute_paged("select nope from generate_series(1, 3)", 500, &mut sink)
            .await
            .unwrap_err();
        assert_eq!(e.position, Some(7));

        // Writes and other statements run plainly.
        let mut sink = CollectSink::default();
        let sum = s
            .execute_paged("show server_version", 500, &mut sink)
            .await
            .unwrap();
        assert!(!sum.more);

        // Inside the user's transaction: the transaction stays open.
        s.begin().await.unwrap();
        s.execute("create temp table olv_page_t (x int)", &mut sink)
            .await
            .unwrap();
        let mut sink = CollectSink::default();
        let sum = s
            .execute_paged("select g from generate_series(1, 600) g", 500, &mut sink)
            .await
            .unwrap();
        assert!(sum.more);
        s.close_paged().await.unwrap();
        let mut sink = CollectSink::default();
        s.execute("select count(*) from olv_page_t", &mut sink)
            .await
            .expect("still in the user's transaction");
        s.rollback().await.unwrap();
    }

    /// Cancel stops a long Fetch all whether it lands inside a FETCH or
    /// between two, and leaves no transaction behind.
    #[tokio::test]
    async fn cancel_stops_a_long_fetch() {
        let Some((cfg, pass)) = config() else {
            eprintln!("OLV_TEST_PG not set; skipping PostgreSQL test");
            return;
        };
        let mut s = PgSession::connect(&cfg, pass.as_deref()).await.unwrap();
        for delay in [5u64, 40, 120] {
            let mut sink = CollectSink::default();
            let sum = s
                .execute_paged(
                    "select g, repeat('x', 200) from generate_series(1, 5000000) g",
                    500,
                    &mut sink,
                )
                .await
                .unwrap();
            assert!(sum.more);
            let h = s.cancel_handle();
            let t = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                h.cancel();
            });
            let e = s.fetch_more(4_000_000, &mut sink).await.unwrap_err();
            assert_eq!(e.kind, ErrorKind::Cancelled, "{e:?}");
            t.await.unwrap();
            assert!(sink.rows.len() < 4_000_000);
            // Let a late cancel request land, then: no transaction, and the
            // next statement runs.
            tokio::time::sleep(Duration::from_millis(300)).await;
            let mut other = CollectSink::default();
            s.execute("select now() = statement_timestamp()", &mut other)
                .await
                .unwrap();
            assert_eq!(other.rows[0][0], Value::Bool(true));
        }
    }
}

#[cfg(test)]
mod tls_tests {
    //! Against the TLS lab: `OLV_TEST_PG_TLS` (a Docker PostgreSQL with
    //! `ssl=on`, certificates in `target/tls-lab`, see docs/TESTING.md) and
    //! the plain bench `OLV_TEST_PG`. Each skips when its server is not set.
    use std::path::PathBuf;

    use super::*;
    use olv_core::{Engine, TlsSettings};

    fn parse(var: &str) -> Option<(ConnectionConfig, Option<String>)> {
        let url = std::env::var(var).ok()?;
        let rest = url.strip_prefix("postgres://")?;
        let (auth, hostpart) = rest.split_once('@')?;
        let (user, pass) = auth.split_once(':')?;
        let (hostport, db) = hostpart.split_once('/')?;
        let (host, port) = hostport.split_once(':')?;
        let mut c = ConnectionConfig::new("tls test", Engine::Postgres);
        c.host = Some(host.into());
        c.port = port.parse().ok();
        c.user = Some(user.into());
        c.database = Some(db.into());
        Some((c, Some(pass.to_owned())))
    }

    fn certs() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tls-lab")
    }

    fn file(name: &str) -> Option<String> {
        Some(certs().join(name).to_string_lossy().into_owned())
    }

    fn lab(mode: TlsMode, ca: Option<&str>) -> Option<(ConnectionConfig, Option<String>)> {
        let (mut c, pass) = parse("OLV_TEST_PG_TLS")?;
        c.tls = Some(TlsSettings {
            mode,
            ca_file: ca.and_then(file),
            ..Default::default()
        });
        Some((c, pass))
    }

    /// The server's own view: is this session's link encrypted?
    async fn server_says_ssl(s: &PgSession) -> bool {
        let rows = s
            .client
            .simple_query("select ssl from pg_stat_ssl where pid = pg_backend_pid()")
            .await
            .unwrap();
        rows.iter().any(|m| match m {
            SimpleQueryMessage::Row(r) => r.get(0) == Some("t"),
            _ => false,
        })
    }

    async fn fails(c: &ConnectionConfig, pass: &Option<String>) -> String {
        match PgSession::connect(c, pass.as_deref()).await {
            Ok(_) => panic!("connected, but should not have"),
            Err(e) => {
                assert_eq!(e.kind, ErrorKind::Connect);
                e.message
            }
        }
    }

    /// The certificate's hash for SCRAM channel binding, by its signature
    /// algorithm; anything that is not a certificate gives none.
    #[test]
    fn end_point_hashes_by_the_signature_algorithm() {
        use rustls::pki_types::{pem::PemObject, CertificateDer};
        let Ok(cert) = CertificateDer::from_pem_file(certs().join("server.crt")) else {
            eprintln!("no TLS lab certificates; skipping");
            return;
        };
        // sha256WithRSAEncryption, 1.2.840.113549.1.1.11
        assert_eq!(
            pg_tls::signature_oid(&cert),
            Some(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b][..])
        );
        let hash = pg_tls::end_point(&cert).unwrap();
        assert_eq!(hash.len(), 32);
        assert_eq!(
            hash,
            ring::digest::digest(&ring::digest::SHA256, &cert).as_ref()
        );
        assert_eq!(pg_tls::end_point(b"not a certificate"), None);
        assert_eq!(pg_tls::end_point(&cert[..40]), None, "cut short");
    }

    /// The sign-in is bound to the TLS session (SCRAM-SHA-256-PLUS): with
    /// channel binding required, the lab still lets us in.
    #[tokio::test]
    async fn scram_is_bound_to_the_tls_session() {
        let Some((c, pass)) = lab(TlsMode::Require, None) else {
            return;
        };
        let mut pg = tokio_postgres::Config::new();
        pg.host(c.host.as_deref().unwrap())
            .port(c.port.unwrap())
            .user(c.user.as_deref().unwrap())
            .password(pass.unwrap())
            .dbname(c.database.as_deref().unwrap())
            .ssl_mode(tokio_postgres::config::SslMode::Require)
            .channel_binding(tokio_postgres::config::ChannelBinding::Require);
        let tls = pg_tls::MakeRustls::new(crate::tls::setup(&c).unwrap());
        let (client, conn) = pg.connect(tls).await.expect("bound sign-in");
        let task = tokio::spawn(conn);
        client.simple_query("select 1").await.unwrap();
        drop(client);
        let _ = task.await;
    }

    #[tokio::test]
    async fn prefer_encrypts_and_off_does_not() {
        let Some((c, pass)) = lab(TlsMode::Prefer, None) else {
            return;
        };
        let s = PgSession::connect(&c, pass.as_deref()).await.unwrap();
        assert_eq!(s.transport(), Transport::Tls { verified: false });
        assert!(server_says_ssl(&s).await);

        let (c, pass) = lab(TlsMode::Off, None).unwrap();
        let s = PgSession::connect(&c, pass.as_deref()).await.unwrap();
        assert_eq!(s.transport(), Transport::Plain);
        assert!(!server_says_ssl(&s).await);
    }

    #[tokio::test]
    async fn verify_full_with_the_servers_ca() {
        let Some((c, pass)) = lab(TlsMode::VerifyFull, Some("ca.crt")) else {
            return;
        };
        let s = PgSession::connect(&c, pass.as_deref()).await.unwrap();
        assert_eq!(s.transport(), Transport::Tls { verified: true });
        assert!(server_says_ssl(&s).await);
    }

    #[tokio::test]
    async fn a_wrong_name_fails_full_but_passes_verify_ca() {
        let Some((mut c, pass)) = lab(TlsMode::VerifyFull, Some("ca.crt")) else {
            return;
        };
        c.host = Some("127.0.0.1".into());
        let why = fails(&c, &pass).await;
        assert!(why.contains("not issued for 127.0.0.1"), "{why}");
        assert!(why.contains("it is for localhost"), "{why}");

        c.tls.as_mut().unwrap().mode = TlsMode::VerifyCa;
        let s = PgSession::connect(&c, pass.as_deref()).await.unwrap();
        assert_eq!(s.transport(), Transport::Tls { verified: true });
    }

    /// Through a tunnel the driver dials 127.0.0.1, but the certificate is
    /// checked for the server's real name.
    #[tokio::test]
    async fn a_tunnel_checks_the_real_host_name() {
        let Some((mut c, pass)) = lab(TlsMode::VerifyFull, Some("ca.crt")) else {
            return;
        };
        c.host = Some("127.0.0.1".into());
        c.tls_name = Some("localhost".into());
        PgSession::connect(&c, pass.as_deref()).await.unwrap();
    }

    #[tokio::test]
    async fn an_unknown_ca_says_which() {
        let Some((c, pass)) = lab(TlsMode::VerifyFull, Some("other-ca.crt")) else {
            return;
        };
        let why = fails(&c, &pass).await;
        assert!(
            why.contains("is not signed by") && why.contains("other-ca.crt"),
            "{why}"
        );

        let (c, pass) = lab(TlsMode::VerifyFull, None).unwrap();
        let why = fails(&c, &pass).await;
        assert!(why.contains("not signed by a CA this PC trusts"), "{why}");

        let (c, pass) = lab(TlsMode::VerifyFull, Some("missing-ca.crt")).unwrap();
        let why = fails(&c, &pass).await;
        assert!(why.starts_with("CA file not found:"), "{why}");
    }

    #[tokio::test]
    async fn a_client_certificate_signs_in() {
        let Some((mut c, _)) = lab(TlsMode::VerifyFull, Some("ca.crt")) else {
            return;
        };
        c.user = Some("certuser".into());
        let why = fails(&c, &None).await;
        assert!(why.contains("client certificate"), "{why}");

        let tls = c.tls.as_mut().unwrap();
        tls.cert_file = file("client.crt");
        tls.key_file = file("client.key");
        let mut s = PgSession::connect(&c, None).await.unwrap();
        let me = s.whoami().await.unwrap().unwrap();
        assert_eq!(me.name, "certuser");

        // A key that is not the certificate's.
        c.tls.as_mut().unwrap().key_file = file("server.key");
        let why = fails(&c, &None).await;
        assert!(why.contains("does not belong to the certificate"), "{why}");

        // The same key behind a passphrase: the keychain has it.
        let Some((enc, passphrase)) = crate::tls::tests::encrypted_lab_key() else {
            eprintln!("no openssl; skipping the passphrase part");
            return;
        };
        c.tls.as_mut().unwrap().key_file = Some(enc.to_string_lossy().into_owned());
        let secrets = olv_core::MemorySecrets::default();
        let Err(e) = crate::connect(&c, &secrets).await else {
            panic!("no passphrase saved")
        };
        assert!(e.message.contains("Key passphrase"), "{}", e.message);
        olv_core::SecretStore::set(&secrets, olv_core::key_passphrase_id(c.id), &passphrase)
            .unwrap();
        let mut s = crate::connect(&c, &secrets).await.unwrap();
        assert!(format!("{:?}", c.tls).contains("key_passphrase: None"));
        let mut sink = crate::CollectSink::default();
        s.execute("select current_user", &mut sink).await.unwrap();
        assert_eq!(sink.rows[0][0], Value::Text("certuser".into()));
        let _ = std::fs::remove_file(&enc);
    }

    /// Cancel opens a second connection: it must use TLS too (the lab
    /// takes plain connections, so check the query really stops).
    #[tokio::test]
    async fn cancel_works_over_tls() {
        let Some((c, pass)) = lab(TlsMode::VerifyFull, Some("ca.crt")) else {
            return;
        };
        let mut s = PgSession::connect(&c, pass.as_deref()).await.unwrap();
        let cancel = s.cancel_handle();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            cancel.cancel();
        });
        let started = Instant::now();
        let mut sink = crate::CollectSink::default();
        let err = s
            .execute("select pg_sleep(20)", &mut sink)
            .await
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Cancelled, "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// `localhost` must not wait on IPv6 first (2 s on Windows when the
    /// server listens on 127.0.0.1 only, as Docker does).
    #[tokio::test]
    async fn localhost_connects_without_the_ipv6_wait() {
        let Some((c, pass)) = lab(TlsMode::VerifyFull, Some("ca.crt")) else {
            return;
        };
        assert_eq!(c.host.as_deref(), Some("localhost"));
        let started = Instant::now();
        PgSession::connect(&c, pass.as_deref()).await.unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn require_on_a_server_without_tls() {
        let Some((mut c, pass)) = parse("OLV_TEST_PG") else {
            return;
        };
        c.tls = Some(TlsSettings {
            mode: TlsMode::Require,
            ..Default::default()
        });
        let why = fails(&c, &pass).await;
        assert!(why.contains("does not offer TLS"), "{why}");

        c.tls.as_mut().unwrap().mode = TlsMode::Prefer;
        let s = PgSession::connect(&c, pass.as_deref()).await.unwrap();
        assert_eq!(s.transport(), Transport::Plain);
    }
}
