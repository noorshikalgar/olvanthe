//! ClickHouse over its HTTP interface.
//!
//! Each statement is one HTTP request inside a server session (`session_id`),
//! so `USE`, `SET` and temporary tables last, as in clickhouse-client.
//! Catalog questions (the schema tree, completion) go outside the session,
//! naming the database, so they work while a result is paused.
//!
//! Security follows the connection's TLS mode. Off is plain HTTP. Prefer is
//! HTTPS without a check, and on this PC (Docker, or an SSH tunnel, which
//! arrives on 127.0.0.1) plain HTTP too, whichever answers: off this PC it
//! never falls back to HTTP, which would send the password in clear text.
//! Require and the Verify modes are HTTPS only. Saved before the Security
//! row: Prefer on this PC, Verify full elsewhere (as before).
//!
//! Read-only connections run with `readonly=2`: the server itself refuses
//! writes, and the setting cannot be lowered from inside the session.
//!
//! Results stream as JSON lines. ClickHouse drops a reader that stops reading
//! for 30 s (a server setting, not one a query can change), so while a result
//! is paused the rows keep coming into memory, up to [`PAUSE_BUDGET`]. Past
//! that the server may end it; fetching more then says so plainly.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::HeaderValue;
use hyper::{Request, Response};
use hyper_util::client::legacy::connect::dns::{GaiResolver, Name};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use olv_core::{ConnectionConfig, TlsMode, TlsSettings};
use tokio::sync::{mpsc, watch};

use crate::{is_loopback, Transport};
use crate::{
    pageable, CancelHandle, Capabilities, Column, ColumnInfo, ColumnRef, DriverError, ErrorKind,
    IndexInfo, NamespaceKind, Namespaces, ResultSink, Role, Session, Summary, TableDetail,
    RoleInfo, Routine, RoutineKind,
    TableKind, TableRef, TableStats, Value,
};

type Http = Client<hyper_rustls::HttpsConnector<HttpConnector<LocalFirst>>, Full<Bytes>>;

const BATCH: usize = 500;
/// The whole sign-in (TCP, TLS, first answer) gets this long.
const CONNECT_WAIT: Duration = Duration::from_secs(15);
/// Catalog questions and the stop request give up after this.
const SIDE_WAIT: Duration = Duration::from_secs(60);
/// Result bytes kept in memory while a result is paused.
const PAUSE_BUDGET: usize = 64 << 20;
/// An error answer is read up to this size.
const ERROR_MAX: usize = 64 << 10;
/// Format of the user's results: names, types, then one JSON array per row.
const FORMAT: &str = "JSONCompactEachRowWithNamesAndTypes";

pub struct ChSession {
    server: Arc<Server>,
    /// Bumped by the cancel handle; the running query watches it.
    cancel: Arc<watch::Sender<u64>>,
    paged: Option<Paged>,
    /// The session's current database, for questions asked outside it.
    database: String,
    budget: usize,
    /// HTTPS checks the certificate (Verify CA / full).
    verified: bool,
}

/// Where requests go and how they sign in. Shared with a running query,
/// which stops its own work on the server.
struct Server {
    http: Http,
    /// `http://127.0.0.1:8123/`
    base: String,
    user: String,
    password: String,
    session: String,
    read_only: bool,
    /// What a TLS failure is told as.
    why: crate::tls::Explain,
}

/// How a request runs.
#[derive(Clone, Copy)]
enum Mode<'a> {
    /// In the session; `write`: wait for the end, so the summary is final.
    Session { write: bool },
    /// Outside it, against this database.
    Outside(&'a str),
}

struct Paged {
    cmds: mpsc::Sender<Cmd>,
    task: tokio::task::JoinHandle<()>,
}

enum Cmd {
    More(usize, mpsc::Sender<Msg>),
    Close,
}

enum Msg {
    Columns(Vec<Column>),
    Rows(Vec<Vec<Value>>),
    End(Result<Tail, DriverError>),
}

#[derive(Default)]
struct Tail {
    more: bool,
    rows_affected: Option<u64>,
}

impl ChSession {
    pub async fn connect(
        config: &ConnectionConfig,
        password: Option<&str>,
    ) -> Result<Self, DriverError> {
        Self::connect_within(config, password, CONNECT_WAIT).await
    }

    async fn connect_within(
        config: &ConnectionConfig,
        password: Option<&str>,
        wait: Duration,
    ) -> Result<Self, DriverError> {
        let host = config.host.as_deref().unwrap_or("localhost").to_owned();
        let port = config.port.unwrap_or(8123);
        let local = is_loopback(&host);
        let tls = config.tls();
        let mode = tls.mode;
        let schemes = schemes(mode, &host, port);
        let mut session = Self {
            server: Arc::new(Server {
                http: client(&tls, config.tls_name.as_deref())?,
                base: base_url(&host, port, schemes[0]),
                user: config.user.clone().unwrap_or_else(|| "default".into()),
                password: password.unwrap_or("").to_owned(),
                session: format!("olv-{}", uuid::Uuid::new_v4().simple()),
                read_only: config.is_read_only(),
                why: crate::tls::Explain {
                    host: config.tls_server_name(),
                    ca_file: tls.ca_file.clone().filter(|f| !f.trim().is_empty()),
                    cert_file: None,
                },
            }),
            cancel: Arc::new(watch::channel(0u64).0),
            paged: None,
            database: String::new(),
            budget: PAUSE_BUDGET,
            verified: mode.checks_ca(),
        };
        let db = config.database.clone().filter(|d| !d.is_empty());
        let mut result = tokio::time::timeout(wait, session.hello(db.as_deref())).await;
        for &https in &schemes[1..] {
            if !matches!(result, Ok(Err(Hello::Transport(_)))) {
                break;
            }
            let mut s = Arc::try_unwrap(session.server)
                .ok()
                .expect("not shared yet");
            s.base = base_url(&host, port, https);
            session.server = Arc::new(s);
            result = tokio::time::timeout(wait, session.hello(db.as_deref())).await;
        }
        match result {
            Ok(Ok(())) => {}
            Ok(Err(Hello::Tls(mut e) | Hello::Server(mut e))) => {
                e.kind = ErrorKind::Connect;
                return Err(e);
            }
            Ok(Err(Hello::Transport(mut e))) => {
                e.kind = ErrorKind::Connect;
                if !local && mode != TlsMode::Off && e.hint.is_none() {
                    e.hint = Some(
                        "Olvanthe talks to ClickHouse over HTTPS here, so the password never \
                         crosses the network in clear text. Use the server's HTTPS port \
                         (usually 8443), or connect through an SSH host."
                            .into(),
                    );
                }
                return Err(e);
            }
            Err(_) => {
                return Err(DriverError::connect(format!(
                    "{host}:{port} took the connection but did not answer within {} s. \
                     Is it ClickHouse's HTTP port (8123, or 8443 for HTTPS)?",
                    wait.as_secs()
                )))
            }
        }
        if let Some(sql) = &config.init_sql {
            for statement in olv_sql::split(sql) {
                session
                    .run_simple(statement.text(sql))
                    .await
                    .map_err(|mut e| {
                        e.message = format!("Init SQL failed: {}", e.message);
                        e
                    })?;
            }
            session.refresh_database().await?;
        }
        Ok(session)
    }

    /// Signs in: picks the database, then learns which one is in use.
    async fn hello(&mut self, db: Option<&str>) -> Result<(), Hello> {
        if let Some(db) = db {
            let sql = format!("USE {}", quote(db));
            self.server
                .simple(&sql, Mode::Session { write: true })
                .await?;
        }
        let rows = self
            .server
            .simple("SELECT currentDatabase()", Mode::Session { write: false })
            .await?;
        self.database = first_cell(rows).unwrap_or_else(|| "default".into());
        Ok(())
    }

    async fn run_simple(&mut self, sql: &str) -> Result<(), DriverError> {
        self.server
            .simple(sql, Mode::Session { write: true })
            .await
            .map(drop)
            .map_err(Hello::into_error)
    }

    async fn refresh_database(&mut self) -> Result<(), DriverError> {
        let rows = self
            .server
            .simple("SELECT currentDatabase()", Mode::Session { write: false })
            .await
            .map_err(Hello::into_error)?;
        if let Some(db) = first_cell(rows) {
            self.database = db;
        }
        Ok(())
    }

    /// A catalog question, outside the session, with `{name:String}`
    /// placeholders bound from `params` (never pasted into the text).
    async fn catalog(
        &self,
        sql: &str,
        params: &[(&str, &str)],
    ) -> Result<Vec<Vec<Option<String>>>, DriverError> {
        let ask = async {
            let resp = self
                .server
                .call(
                    sql,
                    params,
                    Mode::Outside(&self.database),
                    "JSONCompactEachRow",
                )
                .await?;
            let body = read_all(resp.into_body(), usize::MAX).await?;
            Ok::<_, DriverError>(
                body.split(|&b| b == b'\n')
                    .filter(|l| !l.is_empty())
                    .filter_map(|l| serde_json::from_slice::<Vec<serde_json::Value>>(l).ok())
                    .map(|r| r.into_iter().map(cell_text).collect())
                    .collect(),
            )
        };
        tokio::time::timeout(SIDE_WAIT, ask)
            .await
            .unwrap_or_else(|_| Err(DriverError::query("ClickHouse did not answer in time.")))
    }

    async fn start(
        &mut self,
        sql: &str,
        page: usize,
        sink: &mut dyn ResultSink,
    ) -> Result<Summary, DriverError> {
        self.close_paged().await?;
        let started = Instant::now();
        let (cmd_tx, cmd_rx) = mpsc::channel(1);
        let (tx, rx) = mpsc::channel(4);
        let mut cancel = self.cancel.subscribe();
        cancel.borrow_and_update();
        let task = tokio::spawn(query_task(
            self.server.clone(),
            Job {
                sql: sql.to_owned(),
                id: uuid::Uuid::new_v4().to_string(),
                page: page.max(1),
                budget: self.budget,
            },
            tx,
            cmd_rx,
            cancel,
        ));
        self.paged = Some(Paged { cmds: cmd_tx, task });
        let mut summary = Summary::default();
        let end = pump(rx, sink, &mut summary).await;
        let result = self.settle(end, summary, started).await;
        if result.is_ok() && first_word(sql) == "use" {
            self.refresh_database().await?;
        }
        result
    }

    async fn settle(
        &mut self,
        end: Result<Tail, DriverError>,
        mut summary: Summary,
        started: Instant,
    ) -> Result<Summary, DriverError> {
        summary.elapsed = started.elapsed();
        match end {
            Ok(tail) => {
                summary.rows_affected = tail.rows_affected;
                if tail.more && !summary.stopped_early {
                    summary.more = true;
                } else {
                    self.close_paged().await?;
                }
                Ok(summary)
            }
            Err(e) => {
                self.close_paged().await?;
                Err(e)
            }
        }
    }
}

/// How the sign-in failed: no answer at all, or the server said no.
enum Hello {
    Transport(DriverError),
    /// The TLS handshake refused the server's certificate.
    Tls(DriverError),
    Server(DriverError),
}

impl Hello {
    fn into_error(self) -> DriverError {
        match self {
            Hello::Transport(e) | Hello::Tls(e) | Hello::Server(e) => e,
        }
    }
}

impl Server {
    /// Sends `sql`; a non-200 answer becomes the server's error. A session
    /// still busy with a stopped query is waited for, briefly.
    async fn call(
        &self,
        sql: &str,
        params: &[(&str, &str)],
        mode: Mode<'_>,
        format: &str,
    ) -> Result<Response<Incoming>, DriverError> {
        self.call_with_id(sql, params, mode, format, None)
            .await
            .map_err(Hello::into_error)
    }

    async fn call_with_id(
        &self,
        sql: &str,
        params: &[(&str, &str)],
        mode: Mode<'_>,
        format: &str,
        id: Option<&str>,
    ) -> Result<Response<Incoming>, Hello> {
        let mut tries = 0;
        loop {
            let resp = self
                .http
                .request(self.request(sql, params, mode, format, id))
                .await
                .map_err(|e| {
                    // A refused certificate, in words; else where it failed.
                    match self.why.reason(&e) {
                        Some(why) => Hello::Tls(DriverError::connect(why)),
                        None => Hello::Transport(transport_error(&e, &self.base)),
                    }
                })?;
            if resp.status().is_success() {
                return Ok(resp);
            }
            let status = resp.status();
            let code = resp
                .headers()
                .get("x-clickhouse-exception-code")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let body = read_all(resp.into_body(), ERROR_MAX)
                .await
                .map_err(Hello::Transport)?;
            let text = error_text(&body);
            let mut err = if text.trim().is_empty() {
                DriverError::query(format!("ClickHouse answered {status}."))
            } else {
                parse_error(&text, sql)
            };
            if err.code.is_none() {
                err.code = code;
            }
            // 373: the session is still finishing a stopped query.
            if err.code.as_deref() == Some("373") && tries < 50 {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            return Err(Hello::Server(err));
        }
    }

    /// Runs a small statement and reads every row as text.
    async fn simple(&self, sql: &str, mode: Mode<'_>) -> Result<Vec<Vec<Option<String>>>, Hello> {
        let resp = self
            .call_with_id(sql, &[], mode, "JSONCompactEachRow", None)
            .await?;
        let body = read_all(resp.into_body(), usize::MAX)
            .await
            .map_err(Hello::Transport)?;
        Ok(body
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .filter_map(|l| serde_json::from_slice::<Vec<serde_json::Value>>(l).ok())
            .map(|r| r.into_iter().map(cell_text).collect())
            .collect())
    }

    fn request(
        &self,
        sql: &str,
        params: &[(&str, &str)],
        mode: Mode<'_>,
        format: &str,
        id: Option<&str>,
    ) -> Request<Full<Bytes>> {
        let mut q: Vec<(&str, &str)> = vec![
            ("default_format", format),
            ("output_format_json_quote_64bit_integers", "0"),
            ("output_format_json_quote_decimals", "1"),
            ("output_format_json_quote_denormals", "1"),
            ("output_format_json_validate_utf8", "1"),
            // A stopped read ends on the server too, not only here.
            ("cancel_http_readonly_queries_on_client_close", "1"),
        ];
        if self.read_only {
            q.push(("readonly", "2"));
        }
        match mode {
            Mode::Session { write } => {
                q.push(("session_id", &self.session));
                q.push(("session_timeout", "3600"));
                if write {
                    q.push(("wait_end_of_query", "1"));
                }
            }
            Mode::Outside(db) if !db.is_empty() => q.push(("database", db)),
            Mode::Outside(_) => {}
        }
        if let Some(id) = id {
            q.push(("query_id", id));
        }
        let mut url = self.base.clone();
        url.push('?');
        for (i, (k, v)) in q.iter().chain(params.iter()).enumerate() {
            if i > 0 {
                url.push('&');
            }
            url.push_str(&encode(k));
            url.push('=');
            url.push_str(&encode(v));
        }
        let mut key = HeaderValue::from_bytes(self.password.as_bytes())
            .unwrap_or_else(|_| HeaderValue::from_static(""));
        key.set_sensitive(true);
        Request::post(url)
            .header("X-ClickHouse-User", encode_header(&self.user))
            .header("X-ClickHouse-Key", key)
            .body(Full::new(Bytes::from(sql.to_owned())))
            .expect("request parts are valid")
    }

    /// Stops `id` on the server and waits until it has stopped.
    async fn kill(&self, id: &str) {
        let stop = async {
            if let Ok(resp) = self
                .call(
                    "KILL QUERY WHERE query_id = {id:String} SYNC",
                    &[("param_id", id)],
                    Mode::Outside(""),
                    "JSONCompactEachRow",
                )
                .await
            {
                let _ = read_all(resp.into_body(), usize::MAX).await;
            }
        };
        let _ = tokio::time::timeout(SIDE_WAIT, stop).await;
    }
}

#[async_trait]
impl Session for ChSession {
    fn transport(&self) -> Transport {
        if self.server.base.starts_with("https") {
            Transport::Tls {
                verified: self.verified,
            }
        } else {
            Transport::Plain
        }
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            transactions: false,
            cancel: true,
            explain: false,
            schemas: true,
        }
    }

    async fn execute(
        &mut self,
        sql: &str,
        sink: &mut dyn ResultSink,
    ) -> Result<Summary, DriverError> {
        self.start(sql, usize::MAX, sink).await
    }

    fn cancel_handle(&self) -> CancelHandle {
        let cancel = self.cancel.clone();
        CancelHandle::new(move || {
            cancel.send_modify(|n| *n += 1);
        })
    }

    async fn begin(&mut self) -> Result<(), DriverError> {
        Err(no_transactions())
    }
    async fn commit(&mut self) -> Result<(), DriverError> {
        Err(no_transactions())
    }
    async fn rollback(&mut self) -> Result<(), DriverError> {
        Err(no_transactions())
    }

    async fn execute_paged(
        &mut self,
        sql: &str,
        page: usize,
        sink: &mut dyn ResultSink,
    ) -> Result<Summary, DriverError> {
        if !pageable(sql) {
            return self.execute(sql, sink).await;
        }
        self.start(sql, page, sink).await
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
        if let Some(p) = self.paged.take() {
            let _ = p.cmds.send(Cmd::Close).await; // fails when it already ended
            let _ = p.task.await;
        }
        Ok(())
    }

    async fn namespaces(&mut self) -> Result<Option<Namespaces>, DriverError> {
        let all = self
            .catalog(
                "SELECT name FROM system.databases \
                 WHERE lower(name) != 'information_schema' ORDER BY name",
                &[],
            )
            .await?
            .into_iter()
            .filter_map(|r| r.into_iter().next().flatten())
            .collect();
        Ok(Some(Namespaces {
            kind: NamespaceKind::Database,
            current: Some(self.database.clone()),
            all,
        }))
    }

    async fn use_namespace(&mut self, name: &str) -> Result<(), DriverError> {
        self.close_paged().await?;
        self.run_simple(&format!("USE {}", quote(name))).await?;
        self.database = name.to_owned();
        Ok(())
    }

    async fn list_tables(&mut self) -> Result<Vec<TableRef>, DriverError> {
        let db = self.database.clone();
        let rows = self
            .catalog(
                "SELECT name, engine FROM system.tables \
                 WHERE database = {db:String} AND NOT is_temporary ORDER BY name",
                &[("param_db", &db)],
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| TableRef {
                schema: None,
                name: r[0].clone().unwrap_or_default(),
                kind: if r[1].as_deref().is_some_and(|e| e.ends_with("View")) {
                    TableKind::View
                } else {
                    TableKind::Table
                },
            })
            .collect())
    }

    async fn list_columns(&mut self) -> Result<Vec<ColumnRef>, DriverError> {
        let db = self.database.clone();
        let rows = self
            .catalog(
                "SELECT table, name, type FROM system.columns \
                 WHERE database = {db:String} ORDER BY table, position",
                &[("param_db", &db)],
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| ColumnRef {
                schema: None,
                table: r[0].clone().unwrap_or_default(),
                name: r[1].clone().unwrap_or_default(),
                data_type: r[2].clone().unwrap_or_default(),
            })
            .collect())
    }

    async fn table_stats(
        &mut self,
        only: Option<&TableRef>,
    ) -> Result<Vec<(TableRef, TableStats)>, DriverError> {
        // MergeTree keeps exact totals per table; views have none.
        let db = only
            .and_then(|t| t.schema.clone())
            .unwrap_or_else(|| self.database.clone());
        let name = only.map(|t| t.name.clone()).unwrap_or_default();
        let p = [("param_db", db.as_str()), ("param_t", name.as_str())];
        let rows = self
            .catalog(
                "SELECT name, total_rows, total_bytes FROM system.tables \
                 WHERE database = {db:String} AND ({t:String} = '' OR name = {t:String}) \
                   AND NOT is_temporary AND engine NOT LIKE '%View' \
                 ORDER BY name",
                &p,
            )
            .await?;
        let num = |v: &Option<String>| v.as_deref().and_then(|s| s.parse::<u64>().ok());
        Ok(rows
            .iter()
            .map(|r| {
                (
                    TableRef {
                        schema: Some(db.clone()),
                        name: r[0].clone().unwrap_or_default(),
                        kind: TableKind::Table,
                    },
                    TableStats {
                        rows: num(&r[1]),
                        data_bytes: num(&r[2]),
                        index_bytes: None,
                    },
                )
            })
            .collect())
    }

    async fn table_ddl(&mut self, table: &TableRef) -> Result<String, DriverError> {
        let db = table
            .schema
            .clone()
            .unwrap_or_else(|| self.database.clone());
        let rows = self
            .catalog(
                &format!("SHOW CREATE TABLE {}.{}", quote(&db), quote(&table.name)),
                &[],
            )
            .await?;
        match rows
            .into_iter()
            .next()
            .and_then(|r| r.into_iter().next().flatten())
        {
            Some(text) if !text.is_empty() => Ok(crate::types::join_statements([text])),
            _ => Err(DriverError::query(format!("{} was not found.", table.name))),
        }
    }

    async fn describe_table(&mut self, table: &TableRef) -> Result<TableDetail, DriverError> {
        let db = table
            .schema
            .clone()
            .unwrap_or_else(|| self.database.clone());
        let p = [("param_db", db.as_str()), ("param_t", table.name.as_str())];
        let columns = self
            .catalog(
                "SELECT name, type, default_kind, default_expression, is_in_primary_key, comment \
                 FROM system.columns WHERE database = {db:String} AND table = {t:String} \
                 ORDER BY position",
                &p,
            )
            .await?
            .into_iter()
            .map(|r| {
                let ty = r[1].clone().unwrap_or_default();
                let default = match (r[2].as_deref(), r[3].as_deref()) {
                    (Some("DEFAULT"), Some(e)) if !e.is_empty() => Some(e.to_owned()),
                    (Some(k), Some(e)) if !k.is_empty() && !e.is_empty() => {
                        Some(format!("{k} {e}"))
                    }
                    _ => None,
                };
                ColumnInfo {
                    name: r[0].clone().unwrap_or_default(),
                    nullable: ty.starts_with("Nullable("),
                    data_type: ty,
                    default,
                    primary_key: r[4].as_deref() == Some("1"),
                    comment: r[5].clone().filter(|c| !c.is_empty()),
                    extra: None,
                }
            })
            .collect();

        let info = self
            .catalog(
                "SELECT primary_key, sorting_key, comment FROM system.tables \
                 WHERE database = {db:String} AND name = {t:String}",
                &p,
            )
            .await?
            .into_iter()
            .next()
            .unwrap_or_default();
        let text = |i: usize| info.get(i).cloned().flatten().unwrap_or_default();
        let (primary, sorting, comment) = (text(0), text(1), text(2));
        let mut indexes = Vec::new();
        if !primary.is_empty() {
            indexes.push(IndexInfo {
                name: "PRIMARY KEY".into(),
                columns: split_key(&primary),
                unique: false,
                primary: true,
            });
        }
        if !sorting.is_empty() && sorting != primary {
            indexes.push(IndexInfo {
                name: "ORDER BY".into(),
                columns: split_key(&sorting),
                unique: false,
                primary: false,
            });
        }
        for r in self
            .catalog(
                "SELECT name, expr, type FROM system.data_skipping_indices \
                 WHERE database = {db:String} AND table = {t:String} ORDER BY name",
                &p,
            )
            .await?
        {
            indexes.push(IndexInfo {
                name: format!(
                    "{} ({})",
                    r[0].clone().unwrap_or_default(),
                    r[2].clone().unwrap_or_default()
                ),
                columns: vec![r[1].clone().unwrap_or_default()],
                unique: false,
                primary: false,
            });
        }
        Ok(TableDetail {
            columns,
            indexes,
            foreign_keys: Vec::new(),
            checks: Vec::new(),
            comment: (!comment.is_empty()).then_some(comment),
        })
    }

    /// User-defined SQL functions: server-wide, ClickHouse has no other kind.
    async fn routines(&mut self) -> Result<Option<Vec<Routine>>, DriverError> {
        let rows = self
            .catalog(
                "SELECT name, create_query FROM system.functions \
                 WHERE origin = 'SQLUserDefined' ORDER BY name",
                &[],
            )
            .await?;
        Ok(Some(
            rows.into_iter()
                .map(|r| {
                    let name = r.first().cloned().flatten().unwrap_or_default();
                    let src = r.get(1).cloned().flatten().unwrap_or_default();
                    Routine {
                        schema: None,
                        args: ch_lambda_args(&src),
                        key: name.clone(),
                        name,
                        returns: String::new(),
                        kind: RoutineKind::Function,
                        language: "SQL".into(),
                        extension: false,
                        volatility: None,
                        security_definer: false,
                        owner: None,
                    }
                })
                .collect(),
        ))
    }

    async fn routine_source(&mut self, routine: &Routine) -> Result<Option<String>, DriverError> {
        let rows = self
            .catalog(
                "SELECT create_query FROM system.functions \
                 WHERE origin = 'SQLUserDefined' AND name = {n:String}",
                &[("param_n", &routine.name)],
            )
            .await?;
        match rows.into_iter().next() {
            Some(r) => Ok(r.first().cloned().flatten().filter(|t| !t.is_empty())),
            None => Err(DriverError::query(format!("{} is not there any more.", routine.signature()))),
        }
    }

    async fn roles(&mut self) -> Result<Option<Vec<RoleInfo>>, DriverError> {
        let users = self.catalog("SELECT name FROM system.users ORDER BY name", &[]).await?;
        // Missing when this user may not see access management: users only.
        let roles = self
            .catalog("SELECT name FROM system.roles ORDER BY name", &[])
            .await
            .unwrap_or_default();
        let grants = self
            .catalog(
                "SELECT ifNull(user_name, ''), ifNull(role_name, ''), granted_role_name \
                 FROM system.role_grants",
                &[],
            )
            .await
            .unwrap_or_default();
        let admins = self
            .catalog(
                "SELECT DISTINCT ifNull(user_name, ''), ifNull(role_name, ''), access_type \
                 FROM system.grants WHERE database IS NULL \
                 AND access_type IN ('ALL', 'ACCESS MANAGEMENT', 'CREATE DATABASE')",
                &[],
            )
            .await
            .unwrap_or_default();
        let cell = |r: &Vec<Option<String>>, i: usize| r.get(i).cloned().flatten().unwrap_or_default();
        let has = |who: &str, user: bool, what: &[&str]| {
            admins.iter().any(|g| {
                let n = if user { cell(g, 0) } else { cell(g, 1) };
                n == who && what.contains(&cell(g, 2).as_str())
            })
        };
        let mut out = Vec::new();
        for (list, user) in [(&users, true), (&roles, false)] {
            for r in list.iter() {
                let name = cell(r, 0);
                let member_of = grants
                    .iter()
                    .filter(|g| (if user { cell(g, 0) } else { cell(g, 1) }) == name)
                    .map(|g| cell(g, 2))
                    .collect();
                out.push(RoleInfo {
                    can_login: user,
                    superuser: has(&name, user, &["ALL"]),
                    create_db: has(&name, user, &["ALL", "CREATE DATABASE"]),
                    create_role: has(&name, user, &["ALL", "ACCESS MANAGEMENT"]),
                    member_of,
                    conn_limit: None,
                    valid_until: None,
                    name,
                });
            }
        }
        Ok(Some(out))
    }

    async fn whoami(&mut self) -> Result<Option<Role>, DriverError> {
        let row = self
            .catalog(
                "SELECT currentUser(), (SELECT count() FROM system.grants \
                 WHERE user_name = currentUser() AND database IS NULL \
                 AND access_type IN ('ALL', 'ACCESS MANAGEMENT')) > 0",
                &[],
            )
            .await?
            .into_iter()
            .next()
            .unwrap_or_default();
        Ok(row.first().cloned().flatten().map(|name| Role {
            name,
            superuser: row.get(1).cloned().flatten().as_deref() == Some("true"),
        }))
    }

    async fn server_version(&mut self) -> Result<String, DriverError> {
        let v = self
            .catalog("SELECT version()", &[])
            .await?
            .into_iter()
            .next()
            .and_then(|r| r.into_iter().next().flatten())
            .unwrap_or_default();
        Ok(format!("ClickHouse {v}"))
    }
}

fn no_transactions() -> DriverError {
    DriverError::query("ClickHouse has no transactions: each statement is saved when it runs.")
}

/// One statement for the query task.
struct Job {
    sql: String,
    id: String,
    page: usize,
    budget: usize,
}

async fn query_task(
    server: Arc<Server>,
    job: Job,
    first: mpsc::Sender<Msg>,
    mut cmds: mpsc::Receiver<Cmd>,
    mut cancel: watch::Receiver<u64>,
) {
    if stream_pages(&server, &job, first, &mut cmds, &mut cancel).await {
        server.kill(&job.id).await;
    }
}

/// Feeds one page into `sink`. When the sink stops, the receiver is dropped
/// and the task stops the query.
async fn pump(
    mut rx: mpsc::Receiver<Msg>,
    sink: &mut dyn ResultSink,
    summary: &mut Summary,
) -> Result<Tail, DriverError> {
    while let Some(msg) = rx.recv().await {
        match msg {
            Msg::Columns(c) => sink.columns(c),
            Msg::Rows(r) => {
                summary.rows += r.len() as u64;
                if !sink.rows(r) {
                    summary.stopped_early = true;
                    return Ok(Tail::default());
                }
            }
            Msg::End(end) => return end,
        }
    }
    Err(DriverError::query("The query stopped unexpectedly."))
}

/// Streams the answer in pages. Returns whether the server may still be
/// working on it (then it is told to stop).
async fn stream_pages(
    server: &Server,
    job: &Job,
    first: mpsc::Sender<Msg>,
    cmds: &mut mpsc::Receiver<Cmd>,
    cancel: &mut watch::Receiver<u64>,
) -> bool {
    let mut reply = first;
    let write = !pageable(&job.sql);
    let sent = tokio::select! {
        r = server.call_with_id(&job.sql, &[], Mode::Session { write }, FORMAT, Some(&job.id)) => r,
        _ = cancel.changed() => {
            let _ = reply.send(Msg::End(Err(DriverError::cancelled()))).await;
            return true;
        }
    };
    let resp = match sent {
        Ok(r) => r,
        Err(e) => {
            let mut e = e.into_error();
            if e.code.as_deref() == Some("394") {
                e = DriverError::cancelled();
            }
            let _ = reply.send(Msg::End(Err(e))).await;
            return false;
        }
    };
    let mut tail = Tail::default();
    if first_word(&job.sql) == "insert" {
        tail.rows_affected = written_rows(&resp);
    }
    let mut lines = Lines::new(resp.into_body());
    let mut names: Vec<String> = Vec::new();
    let mut types: Vec<String> = Vec::new();
    let mut raw = false;
    let mut batch: Vec<Vec<Value>> = Vec::with_capacity(BATCH);
    let (mut n, mut count) = (job.page, 0usize);
    let mut header = 0;
    let mut paused = false;
    loop {
        let next = tokio::select! {
            l = lines.next() => l,
            _ = cancel.changed() => {
                let _ = reply.send(Msg::End(Err(DriverError::cancelled()))).await;
                return true;
            }
        };
        let line = match next {
            Ok(Some(l)) => l,
            Ok(None) => {
                if !batch.is_empty() && reply.send(Msg::Rows(batch)).await.is_err() {
                    return false;
                }
                let _ = reply.send(Msg::End(Ok(tail))).await;
                return false;
            }
            Err(why) => {
                if !batch.is_empty() {
                    let _ = reply.send(Msg::Rows(std::mem::take(&mut batch))).await;
                }
                let _ = reply.send(Msg::End(Err(cut_off(&why, paused)))).await;
                return true;
            }
        };
        if line.is_empty() {
            continue;
        }
        if let Some(err) = exception_in(&line, &job.sql) {
            if !batch.is_empty() {
                let _ = reply.send(Msg::Rows(std::mem::take(&mut batch))).await;
            }
            let _ = reply.send(Msg::End(Err(err))).await;
            return false;
        }
        // Names, then types; a FORMAT of the user's own shows as plain lines.
        if header < 2 && !raw {
            match serde_json::from_slice::<Vec<String>>(&line) {
                Ok(list) if header == 0 => {
                    names = list;
                    header = 1;
                    continue;
                }
                Ok(list) => {
                    types = list;
                    header = 2;
                    let cols = names
                        .iter()
                        .zip(&types)
                        .map(|(n, t)| Column::new(n.as_str(), t.as_str()))
                        .collect();
                    if reply.send(Msg::Columns(cols)).await.is_err() {
                        return true;
                    }
                    continue;
                }
                Err(_) if header == 0 => {
                    raw = true;
                    let col = vec![Column::new("output", "String")];
                    if reply.send(Msg::Columns(col)).await.is_err() {
                        return true;
                    }
                }
                Err(_) => {}
            }
        }
        let row = if raw {
            vec![Value::Text(String::from_utf8_lossy(&line).into_owned())]
        } else {
            match serde_json::from_slice::<Vec<serde_json::Value>>(&line) {
                Ok(cells) => cells
                    .into_iter()
                    .enumerate()
                    .map(|(i, c)| to_value(c, types.get(i).map_or("", String::as_str)))
                    .collect(),
                Err(_) => vec![Value::Text(String::from_utf8_lossy(&line).into_owned())],
            }
        };
        batch.push(row);
        count += 1;
        if batch.len() == BATCH
            && reply
                .send(Msg::Rows(std::mem::take(&mut batch)))
                .await
                .is_err()
        {
            return true;
        }
        if count == n {
            if !batch.is_empty()
                && reply
                    .send(Msg::Rows(std::mem::take(&mut batch)))
                    .await
                    .is_err()
            {
                return true;
            }
            let more = Tail {
                more: true,
                ..Tail::default()
            };
            let _ = reply.send(Msg::End(Ok(more))).await;
            // Keep reading while paused, so the server does not give up on
            // us; stop at the budget.
            loop {
                tokio::select! {
                    cmd = cmds.recv() => match cmd {
                        Some(Cmd::More(k, tx)) => {
                            (n, count, reply) = (k, 0, tx);
                            cancel.borrow_and_update();
                            break;
                        }
                        _ => return true,
                    },
                    _ = lines.fill(), if lines.held < job.budget && !lines.done => {}
                }
            }
            // Reading stopped at the budget: the server may give up on us.
            paused |= lines.held >= job.budget;
        }
    }
}

/// Why a result ended early, in words.
fn cut_off(why: &str, paused: bool) -> DriverError {
    if paused {
        let mut e = DriverError::query(
            "ClickHouse ended this result while it was paused. The rows shown are complete \
             up to here.",
        );
        e.hint = Some(
            "ClickHouse stops sending after 30 s without a reader, and Olvanthe keeps at most \
             64 MB waiting. To read on, add LIMIT … OFFSET to the query, or export it."
                .into(),
        );
        e
    } else {
        DriverError::query(format!(
            "The connection to ClickHouse broke while reading the result: {why}"
        ))
    }
}

/// Reads an HTTP body line by line, keeping whole lines ready.
struct Lines {
    body: Incoming,
    partial: Vec<u8>,
    ready: VecDeque<Vec<u8>>,
    /// Bytes waiting in `ready`.
    held: usize,
    done: bool,
    failed: Option<String>,
}

impl Lines {
    fn new(body: Incoming) -> Self {
        Self {
            body,
            partial: Vec::new(),
            ready: VecDeque::new(),
            held: 0,
            done: false,
            failed: None,
        }
    }

    /// Reads one more piece of the body. Safe to drop half-way: nothing is
    /// taken from the body until it is stored here.
    async fn fill(&mut self) {
        if self.done {
            return;
        }
        match self.body.frame().await {
            None => {
                self.done = true;
                if !self.partial.is_empty() {
                    let last = std::mem::take(&mut self.partial);
                    self.held += last.len();
                    self.ready.push_back(last);
                }
            }
            Some(Err(e)) => {
                self.done = true;
                self.failed = Some(e.to_string());
            }
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    let mut start = 0;
                    for (i, &b) in data.iter().enumerate() {
                        if b == b'\n' {
                            self.partial.extend_from_slice(&data[start..i]);
                            let line = std::mem::take(&mut self.partial);
                            self.held += line.len();
                            self.ready.push_back(line);
                            start = i + 1;
                        }
                    }
                    self.partial.extend_from_slice(&data[start..]);
                }
            }
        }
    }

    async fn next(&mut self) -> Result<Option<Vec<u8>>, String> {
        loop {
            if let Some(line) = self.ready.pop_front() {
                self.held -= line.len();
                return Ok(Some(line));
            }
            if self.done {
                return match self.failed.take() {
                    Some(e) => Err(e),
                    None => Ok(None),
                };
            }
            self.fill().await;
        }
    }
}

async fn read_all(mut body: Incoming, max: usize) -> Result<Vec<u8>, DriverError> {
    let mut out = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| {
            DriverError::query(format!("The answer from ClickHouse broke off: {e}"))
        })?;
        if let Ok(data) = frame.into_data() {
            out.extend_from_slice(&data);
            if out.len() >= max {
                break;
            }
        }
    }
    Ok(out)
}

/// The row count of an INSERT, from the final summary header.
fn written_rows(resp: &Response<Incoming>) -> Option<u64> {
    let summary = resp
        .headers()
        .get_all("x-clickhouse-summary")
        .iter()
        .next_back()?;
    let v: serde_json::Value = serde_json::from_slice(summary.as_bytes()).ok()?;
    v.get("written_rows")?.as_str()?.parse().ok()
}

/// The error inside an answer: plain text, or (with a JSON format) a JSON
/// string on its own line.
fn error_text(body: &[u8]) -> String {
    for line in body.split(|&b| b == b'\n') {
        if let Ok(cells) = serde_json::from_slice::<Vec<String>>(line) {
            if let Some(e) = cells.into_iter().find(|c| c.contains("DB::Exception")) {
                return e;
            }
        }
    }
    let text = String::from_utf8_lossy(body);
    match text.find("Code: ") {
        Some(at) => text[at..].to_owned(),
        None => text.into_owned(),
    }
}

/// A server error written into the stream after rows had started.
fn exception_in(line: &[u8], sql: &str) -> Option<DriverError> {
    if !line.windows(13).any(|w| w == b"DB::Exception") {
        return None;
    }
    let text = error_text(line);
    let at = text.find("Code: ")?;
    text[at..]
        .contains("DB::Exception")
        .then(|| parse_error(&text[at..], sql))
}

/// `Code: 62. DB::Exception: Syntax error: failed at position 8 ('fro'): …
/// Expected one of: … (SYNTAX_ERROR) (version 24.8.14.39 (official build))`
fn parse_error(text: &str, sql: &str) -> DriverError {
    let text = text.trim();
    let code = text
        .strip_prefix("Code: ")
        .and_then(|r| r.split('.').next())
        .and_then(|c| c.trim().parse::<u32>().ok());
    let mut msg = text.split_once("DB::Exception: ").map_or(text, |(_, m)| m);
    if let Some(i) = msg.find(" (version ") {
        msg = &msg[..i];
    }
    if msg.ends_with(')') {
        if let Some(i) = msg.rfind(" (") {
            let name = &msg[i + 2..msg.len() - 1];
            if !name.is_empty() && name.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
                msg = &msg[..i];
            }
        }
    }
    // The parser lists every keyword it would have taken: far too long.
    if let Some(i) = msg.find(". Expected ") {
        msg = &msg[..=i];
    }
    let mut err = DriverError::query(msg.trim());
    err.code = code.map(|c| c.to_string());
    err.position = msg
        .split_once("failed at position ")
        .and_then(|(_, r)| {
            r.split(|c: char| !c.is_ascii_digit())
                .next()?
                .parse::<usize>()
                .ok()
        })
        .and_then(|p| byte_to_char(sql, p.checked_sub(1)?));
    match code {
        // Wrong user or password, no access from this address.
        Some(192..=195 | 516) => err.kind = ErrorKind::Connect,
        Some(164) => {
            err.hint = Some(
                "This connection is read-only, and ClickHouse itself refused the statement \
                 (readonly = 2)."
                    .into(),
            )
        }
        _ => {}
    }
    err
}

fn byte_to_char(sql: &str, byte: usize) -> Option<usize> {
    sql.is_char_boundary(byte)
        .then(|| sql[..byte].chars().count())
}

fn transport_error(e: &hyper_util::client::legacy::Error, base: &str) -> DriverError {
    let mut why = e.to_string();
    let mut source = std::error::Error::source(e);
    while let Some(s) = source {
        why = format!("{why}: {s}");
        source = s.source();
    }
    let place = base
        .trim_end_matches('/')
        .split("://")
        .nth(1)
        .unwrap_or(base)
        .to_owned();
    DriverError::connect(format!("Could not reach {place}: {why}"))
}

/// A cell as the catalog reads it: text, or `None` for NULL.
fn cell_text(v: serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) => Some(s),
        other => Some(other.to_string()),
    }
}

fn first_cell(rows: Vec<Vec<Option<String>>>) -> Option<String> {
    rows.into_iter().next()?.into_iter().next().flatten()
}

/// The type inside `Nullable(…)` and `LowCardinality(…)`.
fn base_type(t: &str) -> &str {
    let mut t = t;
    for wrap in ["Nullable(", "LowCardinality("] {
        if let Some(inner) = t.strip_prefix(wrap).and_then(|r| r.strip_suffix(')')) {
            t = inner;
        }
    }
    t
}

fn to_value(v: serde_json::Value, ty: &str) -> Value {
    use serde_json::Value as J;
    match v {
        J::Null => Value::Null,
        J::Bool(b) => Value::Bool(b),
        J::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Int(i)
            } else if n.is_u64() {
                // Past i64 (UInt64): kept exact, as text.
                Value::Text(n.to_string())
            } else {
                n.as_f64()
                    .map_or_else(|| Value::Text(n.to_string()), Value::Float)
            }
        }
        J::String(s) if base_type(ty).starts_with("Float") => match s.as_str() {
            "nan" | "-nan" => Value::Float(f64::NAN),
            "inf" | "+inf" => Value::Float(f64::INFINITY),
            "-inf" => Value::Float(f64::NEG_INFINITY),
            _ => s.parse().map_or(Value::Text(s), Value::Float),
        },
        J::String(s) => Value::Text(s),
        other => Value::Text(other.to_string()),
    }
}

/// `a, toDate(b), c` → `["a", "toDate(b)", "c"]`: commas inside brackets stay.
fn split_key(key: &str) -> Vec<String> {
    let (mut out, mut depth, mut cur) = (Vec::new(), 0i32, String::new());
    for c in key.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            ',' if depth == 0 => {
                out.push(cur.trim().to_owned());
                cur.clear();
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_owned());
    }
    out
}

fn first_word(sql: &str) -> String {
    let mut rest = sql.trim_start();
    // Skip leading comments.
    loop {
        if let Some(r) = rest.strip_prefix("--") {
            rest = r.split_once('\n').map_or("", |(_, r)| r).trim_start();
        } else if let Some(r) = rest.strip_prefix("/*") {
            rest = r.split_once("*/").map_or("", |(_, r)| r).trim_start();
        } else {
            break;
        }
    }
    rest.split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// "CREATE FUNCTION f AS (a, b) -> a + b" → "a, b".
fn ch_lambda_args(create: &str) -> String {
    let Some(at) = create.find(" AS ").or_else(|| create.find(" as ")) else {
        return String::new();
    };
    let rest = create[at + 4..].trim_start();
    match rest.strip_prefix('(').and_then(|r| r.split_once(')')) {
        Some((args, _)) => args.trim().to_owned(),
        None => rest.split("->").next().unwrap_or_default().trim().to_owned(),
    }
}

fn quote(name: &str) -> String {
    olv_sql::quote_ident(name, olv_sql::QuoteStyle::ClickHouse)
}

/// The schemes to try, in order (true: HTTPS). Only Off is plain anywhere;
/// only Prefer on this PC tries both (a tunnel to an HTTPS port arrives on
/// a plain-looking local port). Off this PC Prefer never falls back to
/// HTTP: ClickHouse sends the password with every request.
fn schemes(mode: TlsMode, host: &str, port: u16) -> Vec<bool> {
    match mode {
        TlsMode::Off => vec![false],
        TlsMode::Prefer if is_loopback(host) => {
            let first = https_first(host, port);
            vec![first, !first]
        }
        _ => vec![true],
    }
}

/// HTTPS on the HTTPS ports and anywhere off this PC.
fn https_first(host: &str, port: u16) -> bool {
    matches!(port, 443 | 8443) || !is_loopback(host)
}

fn base_url(host: &str, port: u16, https: bool) -> String {
    let scheme = if https { "https" } else { "http" };
    let h = host.trim_start_matches('[').trim_end_matches(']');
    if h.contains(':') {
        format!("{scheme}://[{h}]:{port}/")
    } else {
        format!("{scheme}://{h}:{port}/")
    }
}

/// Percent-encodes everything but unreserved characters.
fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn encode_header(s: &str) -> HeaderValue {
    HeaderValue::from_bytes(s.as_bytes()).unwrap_or_else(|_| HeaderValue::from_static(""))
}

/// Names as the system resolves them, but `localhost` is 127.0.0.1 before
/// ::1. Windows lists ::1 first, and when nothing listens there (Docker
/// publishes on 127.0.0.1 only) the client waits 300 ms before it tries
/// IPv4. ::1 is still tried when 127.0.0.1 refuses.
#[derive(Clone)]
struct LocalFirst(GaiResolver);

type Addrs = std::vec::IntoIter<std::net::SocketAddr>;

impl tower_service::Service<Name> for LocalFirst {
    type Response = Addrs;
    type Error = std::io::Error;
    type Future =
        std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<Addrs>> + Send>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, name: Name) -> Self::Future {
        if name.as_str().eq_ignore_ascii_case("localhost") {
            let both = vec![
                std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0)),
                std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 0)),
            ];
            return Box::pin(async move { Ok(both.into_iter()) });
        }
        let found = self.0.call(name);
        Box::pin(async move { Ok(found.await?.collect::<Vec<_>>().into_iter()) })
    }
}

/// The HTTP client, its HTTPS checked as the Security mode says (no client
/// certificate: ClickHouse signs in by password). `real_name`: through a
/// tunnel, the name the certificate must carry.
fn client(tls: &TlsSettings, real_name: Option<&str>) -> Result<Http, DriverError> {
    let config = crate::tls::client_config(&TlsSettings {
        mode: if tls.mode == TlsMode::Off {
            TlsMode::Require
        } else {
            tls.mode
        },
        ca_file: tls.ca_file.clone(),
        cert_file: None,
        key_file: None,
        key_passphrase: None,
    })?;
    let builder = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(config)
        .https_or_http();
    let builder = match real_name.filter(|_| tls.mode.checks_ca()) {
        Some(name) => {
            let name = rustls::pki_types::ServerName::try_from(name.to_owned()).map_err(|_| {
                DriverError::connect(format!("{name} is not a host name TLS can check"))
            })?;
            builder.with_server_name_resolver(hyper_rustls::FixedServerNameResolver::new(name))
        }
        None => builder,
    };
    let mut http = HttpConnector::new_with_resolver(LocalFirst(GaiResolver::new()));
    http.enforce_http(false);
    http.set_nodelay(true);
    http.set_connect_timeout(Some(CONNECT_WAIT));
    let connector = builder.enable_http1().wrap_connector(http);
    Ok(Client::builder(TokioExecutor::new())
        .pool_idle_timeout(Duration::from_secs(30))
        .build(connector))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CollectSink;
    use olv_core::{Engine, Environment};

    /// `OLV_TEST_CH=clickhouse://user:password@127.0.0.1:58123/default`
    fn config() -> Option<(ConnectionConfig, String)> {
        let url = std::env::var("OLV_TEST_CH").ok()?;
        let rest = url.strip_prefix("clickhouse://")?;
        let (auth, hostpart) = rest.rsplit_once('@')?;
        let (user, pass) = auth.split_once(':')?;
        let (hostport, db) = hostpart.split_once('/').unwrap_or((hostpart, "default"));
        let (host, port) = hostport.split_once(':')?;
        let mut c = ConnectionConfig::new("lab ch", Engine::ClickHouse);
        c.host = Some(host.into());
        c.port = port.parse().ok();
        c.user = Some(user.into());
        c.database = Some(db.into());
        c.read_only = Some(false);
        Some((c, pass.to_owned()))
    }

    async fn session() -> Option<ChSession> {
        let Some((c, pass)) = config() else {
            eprintln!("OLV_TEST_CH not set; skipping");
            return None;
        };
        Some(ChSession::connect(&c, Some(&pass)).await.unwrap())
    }

    #[tokio::test]
    async fn functions_and_users() {
        let Some(mut s) = session().await else { return };
        run(&mut s, "DROP FUNCTION IF EXISTS olv_tax").await.unwrap();
        run(&mut s, "CREATE FUNCTION olv_tax AS (amount, rate) -> amount * rate").await.unwrap();
        let list = s.routines().await.unwrap().unwrap();
        let tax = list.iter().find(|r| r.name == "olv_tax").expect("olv_tax listed").clone();
        assert_eq!(tax.signature(), "olv_tax(amount, rate)");
        let src = s.routine_source(&tax).await.unwrap().unwrap();
        assert!(src.contains("amount * rate"), "{src}");
        let roles = s.roles().await.unwrap().unwrap();
        let me = s.whoami().await.unwrap().unwrap().name;
        assert!(roles.iter().any(|r| r.name == me && r.can_login));
        assert!(s.triggers(&TableRef { schema: None, name: "x".into(), kind: TableKind::Table }).await.unwrap().is_none());
        run(&mut s, "DROP FUNCTION olv_tax").await.unwrap();
        let e = s.routine_source(&tax).await.unwrap_err();
        assert!(e.message.contains("not there any more"), "{}", e.message);
    }

    async fn run(s: &mut ChSession, sql: &str) -> Result<(Summary, CollectSink), DriverError> {
        let mut sink = CollectSink::default();
        let sum = s.execute(sql, &mut sink).await?;
        Ok((sum, sink))
    }

    #[test]
    fn errors_read_plainly_and_point_at_the_place() {
        let sql = "select 1,\n  frm t";
        let e = parse_error(
            "Code: 62. DB::Exception: Syntax error: failed at position 14 ('t'): t. \
             Expected one of: token, Comma. (SYNTAX_ERROR) (version 24.8.14.39 (official build))",
            sql,
        );
        assert_eq!(e.code.as_deref(), Some("62"));
        assert_eq!(e.message, "Syntax error: failed at position 14 ('t'): t.");
        assert_eq!(e.position, Some(13));
        assert_eq!(e.kind, ErrorKind::Query);
        let e = parse_error(
            "Code: 516. DB::Exception: olv: Authentication failed: password is incorrect, \
             or there is no user with such name. (AUTHENTICATION_FAILED) (version 24.8)",
            "",
        );
        assert_eq!(e.kind, ErrorKind::Connect);
        assert!(e.message.starts_with("olv: Authentication failed"));
    }

    #[test]
    fn https_off_this_pc_plain_http_only_here() {
        assert!(https_first("ch.corp.example", 8123));
        assert!(https_first("10.0.0.5", 8123));
        assert!(!https_first("127.0.0.1", 8123));
        assert_eq!(schemes(TlsMode::Prefer, "localhost", 8123), [false, true]);
        assert_eq!(schemes(TlsMode::Prefer, "127.0.0.1", 8443), [true, false]);
        assert_eq!(
            schemes(TlsMode::Prefer, "ch.corp", 8123),
            [true],
            "never plain off this PC"
        );
        assert_eq!(schemes(TlsMode::Require, "localhost", 8123), [true]);
        assert_eq!(schemes(TlsMode::VerifyCa, "localhost", 8123), [true]);
        assert_eq!(schemes(TlsMode::Off, "ch.corp", 8443), [false]);
        assert!(!https_first("localhost", 40111));
        assert!(https_first("localhost", 8443));
        assert_eq!(base_url("::1", 8123, false), "http://[::1]:8123/");
        assert_eq!(encode("a b&c=d/é"), "a%20b%26c%3Dd%2F%C3%A9");
    }

    #[test]
    fn values_keep_their_exact_text_where_numbers_would_round() {
        use serde_json::json;
        assert_eq!(to_value(json!(5), "UInt8"), Value::Int(5));
        assert_eq!(
            to_value(json!(18446744073709551615u64), "UInt64"),
            Value::Text("18446744073709551615".into())
        );
        assert_eq!(
            to_value(json!("1.500"), "Decimal(18, 3)"),
            Value::Text("1.500".into())
        );
        assert!(
            matches!(to_value(json!("nan"), "Nullable(Float64)"), Value::Float(f) if f.is_nan())
        );
        assert_eq!(
            to_value(json!("-inf"), "Float32"),
            Value::Float(f64::NEG_INFINITY)
        );
        assert_eq!(
            to_value(json!([1, 2]), "Array(UInt8)"),
            Value::Text("[1,2]".into())
        );
        assert_eq!(to_value(json!(null), "Nullable(String)"), Value::Null);
        assert_eq!(
            split_key("a, toDate(b, 'UTC'), c"),
            ["a", "toDate(b, 'UTC')", "c"]
        );
        assert_eq!(first_word("-- note\n/* x */ INSERT into t"), "insert");
    }

    /// A server on ::1 only is still found by `localhost`.
    #[tokio::test]
    async fn localhost_falls_back_to_ipv6() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let Ok(listener) = tokio::net::TcpListener::bind("[::1]:0").await else {
            eprintln!("no IPv6 on this PC; skipping");
            return;
        };
        let port = listener.local_addr().unwrap().port();
        let serve = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await;
        });
        let http = client(
            &TlsSettings {
                mode: TlsMode::Prefer,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        let url = format!("http://localhost:{port}/");
        let got = tokio::time::timeout(
            Duration::from_secs(5),
            http.request(Request::get(url).body(Full::new(Bytes::new())).unwrap()),
        )
        .await
        .expect("must not hang")
        .expect("::1 must be tried when 127.0.0.1 refuses");
        assert_eq!(got.status(), 200);
        serve.abort();
    }

    #[tokio::test]
    async fn a_silent_server_times_out() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        let mut c = ConnectionConfig::new("silent", Engine::ClickHouse);
        c.host = Some("127.0.0.1".into());
        c.port = Some(port);
        let started = Instant::now();
        let err = ChSession::connect_within(&c, None, Duration::from_secs(1))
            .await
            .err()
            .expect("must fail");
        assert_eq!(err.kind, ErrorKind::Connect);
        assert!(err.message.contains("did not answer"), "{}", err.message);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// Windows lists ::1 first for `localhost`; the client waited 300 ms
    /// on it before trying 127.0.0.1, where Docker publishes.
    #[tokio::test]
    async fn localhost_does_not_wait_for_ipv6() {
        let Some((mut c, pass)) = config() else {
            return;
        };
        c.host = Some("localhost".into());
        let started = std::time::Instant::now();
        ChSession::connect(&c, Some(&pass)).await.unwrap();
        let took = started.elapsed();
        assert!(took < Duration::from_millis(250), "took {took:?}");
    }

    #[tokio::test]
    async fn end_to_end() {
        let Some(mut s) = session().await else { return };
        assert!(s
            .server_version()
            .await
            .unwrap()
            .starts_with("ClickHouse 24."));
        let role = s.whoami().await.unwrap().unwrap();
        assert!(!role.name.is_empty());
        let (_, sink) = run(
            &mut s,
            "select 1 as a, toUInt64(18446744073709551615) as b, toDecimal64(1.5, 3) as d, \
             nan as n, [1, 2] as arr, 'x\ty' as s, NULL as z, true as bo, toNullable(2) as nn",
        )
        .await
        .unwrap();
        let names: Vec<_> = sink.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "d", "n", "arr", "s", "z", "bo", "nn"]);
        assert_eq!(sink.columns[2].type_name, "Decimal(18, 3)");
        let r = &sink.rows[0];
        assert_eq!(r[0], Value::Int(1));
        assert_eq!(r[1], Value::Text("18446744073709551615".into()));
        assert_eq!(r[2], Value::Text("1.5".into()));
        assert!(matches!(r[3], Value::Float(f) if f.is_nan()));
        assert_eq!(r[4], Value::Text("[1,2]".into()));
        assert_eq!(r[5], Value::Text("x\ty".into()));
        assert_eq!(r[6], Value::Null);
        assert_eq!(r[7], Value::Bool(true));
        assert_eq!(r[8], Value::Int(2));
        // A trailing semicolon is fine; a FORMAT of the user's own shows as lines.
        let (_, sink) = run(&mut s, "select 7;").await.unwrap();
        assert_eq!(sink.rows[0][0], Value::Int(7));
        let (_, sink) = run(&mut s, "select 1 as a, 'b' as b format CSV")
            .await
            .unwrap();
        assert_eq!(sink.columns[0].name, "output");
        assert_eq!(sink.rows[0][0], Value::Text("1,\"b\"".into()));
    }

    #[tokio::test]
    async fn errors_point_at_their_place() {
        let Some(mut s) = session().await else { return };
        let sql = "select 1,\n  2 frm t";
        let e = run(&mut s, "select 1 from no_such_table_olv")
            .await
            .err()
            .unwrap();
        assert_eq!(e.code.as_deref(), Some("60"), "{}", e.message);
        let e = run(&mut s, sql).await.err().unwrap();
        assert_eq!(e.code.as_deref(), Some("62"));
        assert!(e.message.len() < 300, "trimmed: {}", e.message);
        // At the stray `t` (character 18; ClickHouse says position 19).
        assert_eq!(e.position, Some(18), "{}", e.message);
        // The session still works.
        assert_eq!(
            run(&mut s, "select 3").await.unwrap().1.rows[0][0],
            Value::Int(3)
        );
    }

    #[tokio::test]
    async fn writes_get_their_row_count() {
        let Some(mut s) = session().await else { return };
        run(&mut s, "drop table if exists olv_writes")
            .await
            .unwrap();
        run(
            &mut s,
            "create table olv_writes (id UInt32) engine = MergeTree order by id",
        )
        .await
        .unwrap();
        let (sum, _) = run(
            &mut s,
            "insert into olv_writes select number from numbers(10)",
        )
        .await
        .unwrap();
        assert_eq!(sum.rows_affected, Some(10));
        let (sum, _) = run(&mut s, "insert into olv_writes values (1), (2)")
            .await
            .unwrap();
        assert_eq!(sum.rows_affected, Some(2));
        run(&mut s, "drop table olv_writes").await.unwrap();
    }

    #[tokio::test]
    async fn ddl_round_trips() {
        let Some(mut s) = session().await else { return };
        let t = format!("olv_dd_{}", std::process::id());
        let _ = run(&mut s, &format!("DROP TABLE IF EXISTS {t}")).await;
        run(
            &mut s,
            &format!(
                "CREATE TABLE {t} (id UInt64, note String DEFAULT 'it''s', at DateTime) \
                 ENGINE = MergeTree ORDER BY id"
            ),
        )
        .await
        .unwrap();
        let r = TableRef {
            schema: None,
            name: t.clone(),
            kind: TableKind::Table,
        };
        let ddl = s.table_ddl(&r).await.unwrap();
        assert!(ddl.contains("ENGINE = MergeTree"), "{ddl}");
        let stats = s.table_stats(Some(&r)).await.unwrap();
        assert_eq!(stats.len(), 1, "{stats:?}");
        assert_eq!(stats[0].1.rows, Some(0));
        assert!(ddl.contains('\n'), "real line breaks, not \\n:\n{ddl}");
        run(&mut s, &format!("DROP TABLE {t}")).await.unwrap();
        run(&mut s, ddl.trim_end_matches(';')).await.unwrap();
        assert_eq!(s.table_ddl(&r).await.unwrap(), ddl);
        run(&mut s, &format!("DROP TABLE {t}")).await.unwrap();
        if std::env::var("OLV_SHOW_DDL").is_ok() {
            eprintln!("{ddl}");
        }
    }

    #[tokio::test]
    async fn session_state_lasts() {
        let Some(mut s) = session().await else { return };
        run(&mut s, "set max_threads = 3").await.unwrap();
        let (_, sink) = run(&mut s, "select getSetting('max_threads')")
            .await
            .unwrap();
        assert_eq!(sink.rows[0][0].to_string(), "3");
        run(&mut s, "create temporary table olv_tmp (a UInt8)")
            .await
            .unwrap();
        run(&mut s, "insert into olv_tmp values (1), (2)")
            .await
            .unwrap();
        let (_, sink) = run(&mut s, "select count() from olv_tmp").await.unwrap();
        assert_eq!(sink.rows[0][0], Value::Int(2));
        // USE moves the session and the catalog with it.
        run(&mut s, "use system").await.unwrap();
        let ns = s.namespaces().await.unwrap().unwrap();
        assert_eq!(ns.current.as_deref(), Some("system"));
        assert!(ns.all.iter().any(|d| d == "default"));
        assert!(s
            .list_tables()
            .await
            .unwrap()
            .iter()
            .any(|t| t.name == "processes"));
        s.use_namespace("default").await.unwrap();
        let (_, sink) = run(&mut s, "select currentDatabase()").await.unwrap();
        assert_eq!(sink.rows[0][0].to_string(), "default");
    }

    #[tokio::test]
    async fn describes_a_table() {
        let Some(mut s) = session().await else { return };
        run(&mut s, "drop table if exists olv_desc").await.unwrap();
        run(
            &mut s,
            "create table olv_desc (id UInt64 comment 'key', day Date default today(), \
             note Nullable(String), index note_idx note type bloom_filter granularity 1) \
             engine = MergeTree order by (id, day) primary key id comment 'the table'",
        )
        .await
        .unwrap();
        let t = s
            .list_tables()
            .await
            .unwrap()
            .into_iter()
            .find(|t| t.name == "olv_desc")
            .unwrap();
        let d = s.describe_table(&t).await.unwrap();
        let cols: Vec<_> = d.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(cols, ["id", "day", "note"]);
        assert!(d.columns[0].primary_key);
        assert_eq!(d.columns[0].comment.as_deref(), Some("key"));
        assert_eq!(d.columns[1].default.as_deref(), Some("today()"));
        assert!(d.columns[2].nullable);
        assert_eq!(d.comment.as_deref(), Some("the table"));
        let idx: Vec<_> = d
            .indexes
            .iter()
            .map(|i| (i.name.as_str(), i.columns.clone()))
            .collect();
        assert_eq!(idx[0], ("PRIMARY KEY", vec!["id".to_string()]));
        assert_eq!(
            idx[1],
            ("ORDER BY", vec!["id".to_string(), "day".to_string()])
        );
        assert_eq!(idx[2].0, "note_idx (bloom_filter)");
        let cols = s.list_columns().await.unwrap();
        assert!(cols
            .iter()
            .any(|c| c.table == "olv_desc" && c.name == "note"));
        run(&mut s, "drop table olv_desc").await.unwrap();
    }

    #[tokio::test]
    async fn previews_read_the_rows_a_change_touches() {
        let Some(mut s) = session().await else { return };
        crate::preview_check::check(
            &mut s,
            &[
                "create temporary table po (id UInt32, cid UInt32, st String)",
                "insert into po values (1, 1, 'a'), (2, 1, 'b'), (3, 2, 'c')",
            ],
            &[
                ("delete from po where cid = 1", 2),
                ("update po set st = 'x' where id = 3", 1),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn paging_pauses_and_resumes() {
        let Some(mut s) = session().await else { return };
        let mut sink = CollectSink::default();
        let q = "select number from numbers(2500)";
        let sum = s.execute_paged(q, 1000, &mut sink).await.unwrap();
        assert!(sum.more);
        assert_eq!(sink.rows.len(), 1000);
        // The tree still works while the result is paused.
        assert!(!s.namespaces().await.unwrap().unwrap().all.is_empty());
        let sum = s.fetch_more(1000, &mut sink).await.unwrap();
        assert!(sum.more);
        let sum = s.fetch_more(1000, &mut sink).await.unwrap();
        assert!(!sum.more);
        assert_eq!(sink.rows.len(), 2500);
        assert_eq!(sink.rows[2499][0], Value::Int(2499));
        // Another statement ends a paused one and the session is free again.
        let mut sink = CollectSink::default();
        assert!(
            s.execute_paged("select number from numbers(100000000)", 10, &mut sink)
                .await
                .unwrap()
                .more
        );
        assert_eq!(
            run(&mut s, "select 5").await.unwrap().1.rows[0][0],
            Value::Int(5)
        );
    }

    /// ClickHouse drops a reader after 30 s: a paused result keeps reading
    /// into memory. With a tiny budget the cut is reported, never silent.
    #[tokio::test]
    #[ignore = "takes 40 s; run with --ignored"]
    async fn a_long_pause_keeps_rows_or_says_it_was_cut() {
        let Some(mut s) = session().await else { return };
        let mut sink = CollectSink::default();
        let q = "select number, repeat('x', 100) from numbers(50000000)";
        assert!(s.execute_paged(q, 1000, &mut sink).await.unwrap().more);
        tokio::time::sleep(Duration::from_secs(40)).await;
        // Under the real budget the next pages just come.
        let sum = s.fetch_more(1000, &mut sink).await.unwrap();
        assert!(sum.more);
        s.close_paged().await.unwrap();

        s.budget = 64 << 10;
        let mut sink = CollectSink::default();
        assert!(s.execute_paged(q, 1000, &mut sink).await.unwrap().more);
        tokio::time::sleep(Duration::from_secs(40)).await;
        let mut got = Ok(Summary::default());
        for _ in 0..100_000 {
            got = s.fetch_more(1000, &mut sink).await;
            if got.is_err() {
                break;
            }
        }
        let e = got.expect_err("the cut is reported");
        assert!(
            e.message.contains("ended this result while it was paused"),
            "{}",
            e.message
        );
        assert_eq!(
            run(&mut s, "select 6").await.unwrap().1.rows[0][0],
            Value::Int(6)
        );
    }

    #[tokio::test]
    async fn cancel_anywhere_never_mixes_up_answers() {
        let Some(mut s) = session().await else { return };
        for round in 0..12u64 {
            let cancel = s.cancel_handle();
            let delay = Duration::from_millis(50 + (round * 37) % 400);
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                cancel.cancel();
            });
            let mut sink = CollectSink::default();
            let r = s
                .execute("select count() from numbers(100000000000)", &mut sink)
                .await;
            assert_eq!(
                r.err().map(|e| e.kind),
                Some(ErrorKind::Cancelled),
                "round {round}"
            );
            let (_, sink) = run(&mut s, &format!("select {round} + 1000"))
                .await
                .unwrap();
            assert_eq!(sink.rows[0][0], Value::Int(round as i64 + 1000));
        }
        // Nothing of ours is left running.
        let (_, sink) = run(
            &mut s,
            "select count() from system.processes where query like '%numbers(100000000000)%' \
             and query not like '%system.processes%'",
        )
        .await
        .unwrap();
        assert_eq!(sink.rows[0][0], Value::Int(0));
    }

    #[tokio::test]
    async fn prod_refuses_writes_on_the_server() {
        let Some((mut c, pass)) = config() else {
            return;
        };
        c.environment = Environment::Prod;
        c.read_only = None;
        let mut s = ChSession::connect(&c, Some(&pass)).await.unwrap();
        assert_eq!(
            run(&mut s, "select 1").await.unwrap().1.rows[0][0],
            Value::Int(1)
        );
        run(&mut s, "set max_threads = 2").await.unwrap();
        let e = run(&mut s, "create table olv_ro (a UInt8) engine = Memory")
            .await
            .err()
            .unwrap();
        assert_eq!(e.code.as_deref(), Some("164"));
        assert!(e.hint.unwrap().contains("read-only"));
        let e = run(&mut s, "set readonly = 0").await.err().unwrap();
        assert_eq!(e.code.as_deref(), Some("164"));
        // Pen test 2026-12-29: nor in a query's own SETTINGS clause.
        let e = run(&mut s, "select 1 settings readonly = 0").await.err();
        assert_eq!(e.and_then(|e| e.code).as_deref(), Some("164"), "SETTINGS readonly = 0 was taken");
    }

    #[tokio::test]
    async fn wrong_password_says_so() {
        let Some((c, _)) = config() else { return };
        let e = ChSession::connect(&c, Some("not-the-password"))
            .await
            .err()
            .expect("refused");
        assert_eq!(e.kind, ErrorKind::Connect);
        assert!(e.message.contains("Authentication failed"), "{}", e.message);
        assert!(!e.message.contains("not-the-password"));
    }
}

#[cfg(test)]
mod tls_tests {
    //! Against the ClickHouse TLS lab (`tools/clickhouse-tls-lab.sh`: HTTPS
    //! on 127.0.0.1:58443, HTTP on :58124):
    //! `OLV_TEST_CH_TLS=clickhouse://olv:<pw>@localhost:58443/default`.
    //! Its certificate is for localhost only, signed by `target/tls-lab/ca.crt`.
    use super::*;
    use olv_core::Engine;
    use std::path::PathBuf;

    fn lab(file: &str) -> Option<String> {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tls-lab")
            .join(file);
        p.exists().then(|| p.to_string_lossy().into_owned())
    }

    fn lab_config(
        host: &str,
        port: u16,
        mode: TlsMode,
        ca: &str,
    ) -> Option<(ConnectionConfig, String)> {
        let Ok(url) = std::env::var("OLV_TEST_CH_TLS") else {
            eprintln!("OLV_TEST_CH_TLS not set; skipping");
            return None;
        };
        let rest = url.strip_prefix("clickhouse://")?;
        let (auth, _) = rest.rsplit_once('@')?;
        let (user, pass) = auth.split_once(':')?;
        let mut c = ConnectionConfig::new("lab ch tls", Engine::ClickHouse);
        c.host = Some(host.into());
        c.port = Some(port);
        c.user = Some(user.into());
        c.tls = Some(TlsSettings {
            mode,
            ca_file: lab(ca),
            ..Default::default()
        });
        Some((c, pass.to_owned()))
    }

    async fn connect(c: &ConnectionConfig, pass: &str) -> Result<ChSession, DriverError> {
        ChSession::connect(c, Some(pass)).await
    }

    #[tokio::test]
    async fn lab_verify_full_with_the_servers_ca() {
        let Some((c, pass)) = lab_config("localhost", 58443, TlsMode::VerifyFull, "ca.crt") else {
            return;
        };
        let s = connect(&c, &pass).await.unwrap();
        assert_eq!(s.transport(), Transport::Tls { verified: true });
    }

    /// Dialled by address, the certificate's name (localhost) does not
    /// match: Verify full refuses in words, Verify CA takes it, and a CA
    /// that did not sign it is named.
    #[tokio::test]
    async fn lab_a_wrong_name_fails_full_but_passes_verify_ca() {
        let Some((c, pass)) = lab_config("127.0.0.1", 58443, TlsMode::VerifyFull, "ca.crt") else {
            return;
        };
        let e = connect(&c, &pass).await.err().expect("wrong name");
        assert!(
            e.message
                .contains("not issued for 127.0.0.1 (it is for localhost)"),
            "{}",
            e.message
        );
        assert!(
            e.hint.is_none(),
            "no HTTPS-port hint for a refused certificate"
        );
        let (c, pass) = lab_config("127.0.0.1", 58443, TlsMode::VerifyCa, "ca.crt").unwrap();
        let s = connect(&c, &pass).await.unwrap();
        assert_eq!(s.transport(), Transport::Tls { verified: true });
        let (c, pass) = lab_config("127.0.0.1", 58443, TlsMode::VerifyCa, "other-ca.crt").unwrap();
        let e = connect(&c, &pass).await.err().expect("other CA");
        assert!(e.message.contains("other-ca.crt"), "{}", e.message);
    }

    /// Through a tunnel: dial 127.0.0.1, check the real name.
    #[tokio::test]
    async fn lab_a_tunnel_checks_the_real_host_name() {
        let Some((mut c, pass)) = lab_config("127.0.0.1", 58443, TlsMode::VerifyFull, "ca.crt")
        else {
            return;
        };
        c.tls_name = Some("localhost".into());
        connect(&c, &pass).await.unwrap();
        c.tls_name = Some("ch.example.com".into());
        let e = connect(&c, &pass).await.err().expect("wrong real name");
        assert!(e.message.contains("ch.example.com"), "{}", e.message);
    }

    /// Off is plain HTTP; Prefer on this PC takes whichever answers;
    /// Require is HTTPS only.
    #[tokio::test]
    async fn lab_off_prefer_and_require() {
        let Some((c, pass)) = lab_config("localhost", 58124, TlsMode::Off, "ca.crt") else {
            return;
        };
        let s = connect(&c, &pass).await.unwrap();
        assert_eq!(s.transport(), Transport::Plain);
        for (port, want) in [
            (58124, Transport::Plain),
            (58443, Transport::Tls { verified: false }),
        ] {
            let (c, pass) = lab_config("localhost", port, TlsMode::Prefer, "ca.crt").unwrap();
            let s = connect(&c, &pass).await.unwrap();
            assert_eq!(s.transport(), want, "prefer on {port}");
        }
        let (c, pass) = lab_config("localhost", 58443, TlsMode::Require, "ca.crt").unwrap();
        let s = connect(&c, &pass).await.unwrap();
        assert_eq!(s.transport(), Transport::Tls { verified: false });
        let (c, pass) = lab_config("localhost", 58124, TlsMode::Require, "ca.crt").unwrap();
        assert!(
            connect(&c, &pass).await.is_err(),
            "Require never speaks plain HTTP"
        );
    }
}
