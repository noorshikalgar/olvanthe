//! SQL Server over TDS (`tiberius`).
//!
//! Statements go to the server as plain batches, so `USE`, `SET` and
//! `#temp` tables last for the session, as in SSMS. (`sp_executesql`, the
//! parameterised path, would scope them to one call.) A batch may hold
//! several statements with no `;` between them; the first result is shown.
//!
//! Security follows the connection's TLS mode, checked by the shared
//! rustls set-up (`crate::tls`) through a hook in the vendored tiberius.
//! Off still encrypts the sign-in (SQL Server always does). Saved before
//! the Security row: Require on this PC, Verify full elsewhere.
//!
//! SQL Server has no read-only session, so read-only connections refuse
//! statements that change data here, before they are sent.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::TryStreamExt;
use olv_core::{ConnectionConfig, TlsMode};
use tiberius::{AuthMethod, Client, ColumnData, ColumnType, Config, EncryptionLevel, QueryItem};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

use crate::Transport;
use crate::types::sentence_case;
use crate::{
    pageable, CancelHandle, Capabilities, CheckInfo, Column, ColumnInfo, ColumnRef, DriverError,
    ErrorKind, ForeignKey, Incoming, IndexInfo, NamespaceKind, Namespaces, ResultSink, Role,
    RoleInfo, Routine, RoutineKind, TriggerInfo,
    Session, Summary, TableDetail, TableKind, TableRef, TableStats, Value,
};

type Conn = Client<Compat<TcpStream>>;

const BATCH: usize = 500;
/// The whole sign-in (TCP, TLS, login) gets this long.
const CONNECT_WAIT: Duration = Duration::from_secs(15);
/// Name of the hidden result that carries a write's row count.
const ROWCOUNT: &str = "__olv_rowcount";

pub struct MsSqlSession {
    /// `None` while a running or paused query holds it in its task.
    conn: Option<Conn>,
    /// Kept to open the side connection for the schema tree while paused.
    config: Config,
    /// Bumped by the cancel handle; the running query watches it.
    cancel: Arc<watch::Sender<u64>>,
    paged: Option<Paged>,
    side: Option<Conn>,
    read_only: bool,
    transport: Transport,
}

/// A query running in its own task, which owns the connection while it
/// reads and hands it back at the end.
struct Paged {
    cmds: mpsc::Sender<Cmd>,
    /// `None` back: the connection could not be trusted after a cancel.
    task: tokio::task::JoinHandle<Option<Conn>>,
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

/// How a page ended.
#[derive(Default)]
struct Tail {
    /// A full page came: more rows may be waiting.
    more: bool,
    rows_affected: Option<u64>,
    notices: Vec<String>,
}

fn lost() -> DriverError {
    DriverError::connect("The connection was lost while a query was running.")
}

impl MsSqlSession {
    pub async fn connect(
        config: &ConnectionConfig,
        password: Option<&str>,
    ) -> Result<Self, DriverError> {
        let host = config.host.as_deref().unwrap_or("localhost");
        let mut c = Config::new();
        c.host(host);
        c.port(config.port.unwrap_or(1433));
        if let Some(db) = config.database.as_deref().filter(|d| !d.is_empty()) {
            c.database(db);
        }
        c.application_name("Olvanthe");
        c.authentication(AuthMethod::sql_server(
            config.user.as_deref().unwrap_or("sa"),
            password.unwrap_or(""),
        ));
        let tls = config.tls();
        let mode = tls.mode;
        // SQL Server signs in over TLS even when Off, without a check; it
        // takes no client certificate.
        let (rustls, refusal) = crate::tls::recording_config(
            &olv_core::TlsSettings {
                mode: if mode == TlsMode::Off {
                    TlsMode::Require
                } else {
                    mode
                },
                ca_file: tls.ca_file.clone(),
                cert_file: None,
                key_file: None,
                key_passphrase: None,
            },
            true,
        )?;
        c.rustls_client_config(Arc::new(rustls));
        let name = config.tls_server_name();
        c.hostname_in_certificate(&name);
        c.encryption(match mode {
            TlsMode::Off => EncryptionLevel::Off,
            TlsMode::Prefer => EncryptionLevel::On,
            _ => EncryptionLevel::Required,
        });
        let read_only = config.is_read_only();
        if read_only {
            // Routes to a readable secondary in an availability group.
            c.readonly(true);
        }
        let why = crate::tls::Explain {
            host: name,
            ca_file: tls.ca_file.clone().filter(|f| !f.trim().is_empty()),
            cert_file: None,
        };
        let said = |mut e: DriverError| {
            if let Some(cert) = refusal.lock().ok().and_then(|mut r| r.take()) {
                e.message = why.say(&cert);
                e.hint = None;
            }
            e
        };
        let mut transport = match mode {
            TlsMode::Off => Transport::Plain,
            m => Transport::Tls {
                verified: m.checks_ca(),
            },
        };
        let conn = match open(&c).await.map_err(said) {
            Err(e) if not_offered(&e) && mode == TlsMode::Prefer => {
                // Prefer: plain when the server offers no TLS at all.
                c.encryption(EncryptionLevel::NotSupported);
                transport = Transport::Plain;
                open(&c).await.map_err(said)?
            }
            Err(mut e) if not_offered(&e) => {
                e.message = format!(
                    "the server does not offer TLS, and Security is set to {}. Ask its admin \
                     to turn TLS on, or set Security to Prefer",
                    mode.label()
                );
                return Err(e);
            }
            r => r?,
        };
        let (cancel, _) = watch::channel(0u64);
        let mut session = Self {
            conn: Some(conn),
            config: c,
            cancel: Arc::new(cancel),
            paged: None,
            side: None,
            read_only,
            transport,
        };
        if let Some(sql) = &config.init_sql {
            session.batch(sql).await?;
        }
        Ok(session)
    }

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
            self.side = Some(open(&self.config).await?);
        }
        self.side.as_mut().ok_or_else(lost)
    }

    /// Runs a batch that returns nothing we need.
    async fn batch(&mut self, sql: &str) -> Result<(), DriverError> {
        let stream = self
            .main()?
            .simple_query(sql)
            .await
            .map_err(|e| map_err(&e, sql))?;
        stream
            .into_results()
            .await
            .map(drop)
            .map_err(|e| map_err(&e, sql))
    }

    /// A small catalog query, with names bound as `@P1`, `@P2` (never pasted
    /// into the text). Cells come back as text, NULL as `None`.
    async fn rows(
        &mut self,
        sql: &str,
        params: &[&str],
    ) -> Result<Vec<Vec<Option<String>>>, DriverError> {
        let conn = self.catalog().await?;
        let params: Vec<&dyn tiberius::ToSql> =
            params.iter().map(|p| p as &dyn tiberius::ToSql).collect();
        let rows = conn
            .query(sql, &params)
            .await
            .map_err(|e| map_err(&e, sql))?
            .into_first_result()
            .await
            .map_err(|e| map_err(&e, sql))?;
        Ok(rows
            .into_iter()
            .map(|r| {
                r.into_iter()
                    .map(|d| match to_value(d) {
                        Value::Null => None,
                        v => Some(v.to_string()),
                    })
                    .collect()
            })
            .collect())
    }

    fn refuse_writes(&self, sql: &str) -> Result<(), DriverError> {
        if self.read_only && !olv_sql::is_read_only(sql) {
            let mut e =
                DriverError::query("This connection is read-only, so this statement was not sent.");
            e.hint = Some(
                "SQL Server has no read-only session: Olvanthe checks each statement. \
                 For a hard guarantee, sign in with a login that can only read."
                    .into(),
            );
            return Err(e);
        }
        Ok(())
    }

    /// Starts `sql` in a task that sends pages of `page` rows.
    async fn start(
        &mut self,
        sql: &str,
        page: usize,
        sink: &mut dyn ResultSink,
    ) -> Result<Summary, DriverError> {
        self.close_paged().await?;
        self.refuse_writes(sql)?;
        let started = Instant::now();
        let conn = self.conn.take().ok_or_else(lost)?;
        let (cmd_tx, cmd_rx) = mpsc::channel(1);
        let (tx, rx) = mpsc::channel(4);
        let task = tokio::spawn(query_task(
            conn,
            with_rowcount(sql),
            page.max(1),
            tx,
            cmd_rx,
            self.cancel.subscribe(),
        ));
        self.paged = Some(Paged { cmds: cmd_tx, task });
        let mut summary = Summary::default();
        let end = pump(rx, sink, &mut summary).await;
        self.settle(end, summary, started).await
    }

    /// After a page: keep the query paused when rows may be left, else take
    /// the connection back.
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
                summary.notices = tail.notices;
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

#[async_trait]
impl Session for MsSqlSession {
    fn transport(&self) -> Transport {
        self.transport
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            transactions: true,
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
        self.close_paged().await?;
        self.batch("BEGIN TRANSACTION").await
    }
    async fn commit(&mut self) -> Result<(), DriverError> {
        self.close_paged().await?;
        self.batch("IF @@TRANCOUNT > 0 COMMIT").await
    }
    async fn rollback(&mut self) -> Result<(), DriverError> {
        self.close_paged().await?;
        self.batch("IF @@TRANCOUNT > 0 ROLLBACK").await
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
        let Some(p) = self.paged.take() else {
            return Ok(());
        };
        let _ = p.cmds.send(Cmd::Close).await; // fails when it already ended
        let back = p.task.await.ok().flatten();
        if let Some(side) = self.side.take() {
            let _ = side.close().await;
        }
        match back {
            Some(conn) => {
                self.conn = Some(conn);
                Ok(())
            }
            None => Err(DriverError::connect(
                "The connection was reset after stopping the query, so nothing it \
                 returns could be mixed up. Anything not committed was rolled back.",
            )),
        }
    }

    async fn namespaces(&mut self) -> Result<Option<Namespaces>, DriverError> {
        let current = self
            .rows("select db_name()", &[])
            .await?
            .into_iter()
            .next()
            .and_then(|r| r.into_iter().next().flatten());
        let all = self
            .rows(
                "select name from sys.databases \
                 where state = 0 and has_dbaccess(name) = 1 \
                 and name not in ('model', 'msdb', 'tempdb') order by name",
                &[],
            )
            .await?
            .into_iter()
            .filter_map(|r| r.into_iter().next().flatten())
            .collect();
        Ok(Some(Namespaces {
            kind: NamespaceKind::Database,
            current,
            all,
        }))
    }

    async fn use_namespace(&mut self, name: &str) -> Result<(), DriverError> {
        self.close_paged().await?;
        let sql = format!(
            "USE {}",
            olv_sql::quote_ident(name, olv_sql::QuoteStyle::Bracket)
        );
        self.batch(&sql).await?;
        self.config.database(name);
        Ok(())
    }

    async fn view_reads(&mut self) -> Result<Vec<(TableRef, TableRef)>, DriverError> {
        let Ok(rows) = self
            .rows(
                "select distinct vs.name, v.name, ts.name, t.name, t.type \
                 from sys.sql_expression_dependencies d \
                 join sys.objects v on v.object_id = d.referencing_id and v.type = 'V' \
                 join sys.schemas vs on vs.schema_id = v.schema_id \
                 join sys.objects t on t.object_id = d.referenced_id and t.type in ('U', 'V') \
                 join sys.schemas ts on ts.schema_id = t.schema_id \
                 where v.is_ms_shipped = 0 \
                 order by 1, 2, 3, 4",
                &[],
            )
            .await
        else {
            return Ok(Vec::new());
        };
        Ok(rows
            .into_iter()
            .map(|r| {
                let view = TableRef {
                    schema: r[0].clone(),
                    name: r[1].clone().unwrap_or_default(),
                    kind: TableKind::View,
                };
                let kind = if r[4].as_deref().map(str::trim) == Some("V") {
                    TableKind::View
                } else {
                    TableKind::Table
                };
                (
                    view,
                    TableRef {
                        schema: r[2].clone(),
                        name: r[3].clone().unwrap_or_default(),
                        kind,
                    },
                )
            })
            .collect())
    }

    async fn list_tables(&mut self) -> Result<Vec<TableRef>, DriverError> {
        let rows = self
            .rows(
                "select s.name, o.name, o.type from sys.objects o \
                 join sys.schemas s on s.schema_id = o.schema_id \
                 where o.type in ('U', 'V') and o.is_ms_shipped = 0 \
                 order by s.name, o.name",
                &[],
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| TableRef {
                schema: r[0].clone(),
                name: r[1].clone().unwrap_or_default(),
                kind: if r[2].as_deref().map(str::trim) == Some("V") {
                    TableKind::View
                } else {
                    TableKind::Table
                },
            })
            .collect())
    }

    async fn list_columns(&mut self) -> Result<Vec<ColumnRef>, DriverError> {
        let rows = self
            .rows(
                "select s.name, o.name, c.name, type_name(c.user_type_id) from sys.columns c \
                 join sys.objects o on o.object_id = c.object_id \
                 join sys.schemas s on s.schema_id = o.schema_id \
                 where o.type in ('U', 'V') and o.is_ms_shipped = 0 \
                 order by s.name, o.name, c.column_id",
                &[],
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| ColumnRef {
                schema: r[0].clone(),
                table: r[1].clone().unwrap_or_default(),
                name: r[2].clone().unwrap_or_default(),
                data_type: r[3].clone().unwrap_or_default(),
            })
            .collect())
    }

    async fn table_stats(
        &mut self,
        only: Option<&TableRef>,
    ) -> Result<Vec<(TableRef, TableStats)>, DriverError> {
        // Row counts kept by the storage engine (exact for committed rows);
        // 8 KB pages: heap or clustered index = data, the rest = indexes.
        let schema = only.map(|t| t.schema.clone().unwrap_or_else(|| "dbo".into()));
        let name = only.map(|t| t.name.clone());
        let filter = if only.is_some() {
            "and s.name = @P1 and t.name = @P2"
        } else {
            ""
        };
        let p: Vec<&str> = match (&schema, &name) {
            (Some(s), Some(n)) => vec![s.as_str(), n.as_str()],
            _ => Vec::new(),
        };
        let rows = self
            .rows(
                &format!(
                    "select s.name, t.name, \
                       cast(sum(case when ps.index_id in (0, 1) then ps.row_count else 0 end) as bigint), \
                       cast(sum(case when ps.index_id in (0, 1) then ps.used_page_count else 0 end) * 8192 as bigint), \
                       cast(sum(case when ps.index_id > 1 then ps.used_page_count else 0 end) * 8192 as bigint) \
                     from sys.tables t join sys.schemas s on s.schema_id = t.schema_id \
                     join sys.dm_db_partition_stats ps on ps.object_id = t.object_id \
                     where t.is_ms_shipped = 0 {filter} \
                     group by s.name, t.name order by s.name, t.name"
                ),
                &p,
            )
            .await?;
        let num = |v: &Option<String>| v.as_deref().and_then(|s| s.parse::<u64>().ok());
        Ok(rows
            .iter()
            .map(|r| {
                (
                    TableRef {
                        schema: r[0].clone(),
                        name: r[1].clone().unwrap_or_default(),
                        kind: TableKind::Table,
                    },
                    TableStats {
                        rows: num(&r[2]),
                        data_bytes: num(&r[3]),
                        index_bytes: num(&r[4]),
                    },
                )
            })
            .collect())
    }

    async fn referencing(&mut self, table: &TableRef) -> Result<Vec<Incoming>, DriverError> {
        let schema = table.schema.clone().unwrap_or_else(|| "dbo".into());
        let p = [schema.as_str(), table.name.as_str()];
        let rows = self
            .rows(
                "select object_schema_name(f.parent_object_id), object_name(f.parent_object_id), \
                   f.name, \
                   string_agg(col_name(fc.parent_object_id, fc.parent_column_id), char(31)) \
                     within group (order by fc.constraint_column_id), \
                   string_agg(col_name(fc.referenced_object_id, fc.referenced_column_id), char(31)) \
                     within group (order by fc.constraint_column_id) \
                 from sys.foreign_keys f \
                 join sys.foreign_key_columns fc on fc.constraint_object_id = f.object_id \
                 where f.referenced_object_id = object_id(quotename(@P1) + '.' + quotename(@P2)) \
                 group by f.parent_object_id, f.name order by 1, 2, 3",
                &p,
            )
            .await?;
        let split = |v: &Option<String>| -> Vec<String> {
            v.as_deref()
                .unwrap_or_default()
                .split('\u{1f}')
                .map(str::to_owned)
                .collect()
        };
        Ok(rows
            .iter()
            .map(|r| Incoming {
                table: TableRef {
                    schema: r[0].clone(),
                    name: r[1].clone().unwrap_or_default(),
                    kind: TableKind::Table,
                },
                key: ForeignKey {
                    name: r[2].clone().unwrap_or_default(),
                    columns: split(&r[3]),
                    ref_schema: Some(schema.clone()),
                    ref_table: table.name.clone(),
                    ref_columns: split(&r[4]),
                },
            })
            .collect())
    }

    async fn table_ddl(&mut self, table: &TableRef) -> Result<String, DriverError> {
        // Views: the server keeps the text. Tables: built from sys.* (never
        // INFORMATION_SCHEMA), the way SSMS scripts them, without GO.
        let schema = table.schema.clone().unwrap_or_else(|| "dbo".into());
        let p = [schema.as_str(), table.name.as_str()];
        let object = "object_id(quotename(@P1) + '.' + quotename(@P2))";
        let cell =
            |r: &Vec<Option<String>>, i: usize| r.get(i).cloned().flatten().unwrap_or_default();

        let head = self
            .rows(
                &format!(
                    "select rtrim(o.type), quotename(s.name) + '.' + quotename(o.name), \
                       object_definition(o.object_id) \
                     from sys.objects o join sys.schemas s on s.schema_id = o.schema_id \
                     where o.object_id = {object}"
                ),
                &p,
            )
            .await?;
        let Some(h) = head.first() else {
            return Err(DriverError::query(format!("{} was not found.", table.name)));
        };
        let qname = cell(h, 1);
        if cell(h, 0) == "V" {
            return match h.get(2).cloned().flatten() {
                Some(def) => Ok(crate::types::join_statements([def])),
                None => Err(DriverError::query(format!(
                    "{} is encrypted: the server will not show its text.",
                    table.name
                ))),
            };
        }

        let cols = self
            .rows(
                &format!(
                    "select quotename(c.name), {TYPE_TEXT}, cast(c.is_nullable as int), \
                       cast(c.is_identity as int), cast(ic.seed_value as nvarchar(40)), \
                       cast(ic.increment_value as nvarchar(40)), \
                       cast(c.is_computed as int), cc.definition, cast(cc.is_persisted as int), \
                       quotename(dc.name), dc.definition, \
                       case when c.collation_name <> \
                         cast(databasepropertyex(db_name(), 'Collation') as nvarchar(128)) \
                         then c.collation_name end \
                     from sys.columns c \
                     left join sys.identity_columns ic \
                       on ic.object_id = c.object_id and ic.column_id = c.column_id \
                     left join sys.computed_columns cc \
                       on cc.object_id = c.object_id and cc.column_id = c.column_id \
                     left join sys.default_constraints dc on dc.object_id = c.default_object_id \
                     where c.object_id = {object} order by c.column_id"
                ),
                &p,
            )
            .await?;
        let mut lines: Vec<String> = cols
            .iter()
            .map(|r| {
                let name = cell(r, 0);
                if cell(r, 6) == "1" {
                    let persisted = if cell(r, 8) == "1" { " PERSISTED" } else { "" };
                    return format!("    {name} AS {}{persisted}", cell(r, 7));
                }
                let mut l = format!("    {name} {}", cell(r, 1));
                if let Some(c) = r.get(11).cloned().flatten() {
                    l += &format!(" COLLATE {c}");
                }
                if cell(r, 3) == "1" {
                    l += &format!(" IDENTITY({},{})", cell(r, 4), cell(r, 5));
                }
                l += if cell(r, 2) == "1" {
                    " NULL"
                } else {
                    " NOT NULL"
                };
                if let Some(def) = r.get(10).cloned().flatten() {
                    l += &format!(" CONSTRAINT {} DEFAULT {def}", cell(r, 9));
                }
                l
            })
            .collect();

        let agg = |cols: &str, filter: &str| {
            format!(
                "(select string_agg(quotename(col_name(ic.object_id, ic.column_id)) \
                   + case when ic.is_descending_key = 1 then ' DESC' else '' end, ', ') \
                   within group (order by {cols}) \
                 from sys.index_columns ic \
                 where ic.object_id = i.object_id and ic.index_id = i.index_id and {filter})"
            )
        };
        let keys = self
            .rows(
                &format!(
                    "select quotename(k.name), rtrim(k.type), i.type_desc, {} \
                     from sys.key_constraints k \
                     join sys.indexes i on i.object_id = k.parent_object_id \
                       and i.index_id = k.unique_index_id \
                     where k.parent_object_id = {object} \
                     order by case k.type when 'PK' then 0 else 1 end, k.name",
                    agg("ic.key_ordinal", "ic.key_ordinal > 0")
                ),
                &p,
            )
            .await?;
        for r in &keys {
            let what = if cell(r, 1) == "PK" {
                "PRIMARY KEY"
            } else {
                "UNIQUE"
            };
            lines.push(format!(
                "    CONSTRAINT {} {what} {} ({})",
                cell(r, 0),
                cell(r, 2),
                cell(r, 3)
            ));
        }
        for r in self
            .rows(
                &format!(
                    "select quotename(name), definition from sys.check_constraints \
                     where parent_object_id = {object} order by name"
                ),
                &p,
            )
            .await?
        {
            lines.push(format!(
                "    CONSTRAINT {} CHECK {}",
                cell(&r, 0),
                cell(&r, 1)
            ));
        }
        let mut out = vec![format!("CREATE TABLE {qname} (\n{}\n)", lines.join(",\n"))];

        for r in self
            .rows(
                &format!(
                    "select quotename(i.name), cast(i.is_unique as int), i.type_desc, {}, {}, \
                       i.filter_definition \
                     from sys.indexes i \
                     where i.object_id = {object} and i.is_primary_key = 0 \
                       and i.is_unique_constraint = 0 and i.type > 0 \
                     order by i.name",
                    agg(
                        "ic.key_ordinal",
                        "ic.key_ordinal > 0 and ic.is_included_column = 0"
                    ),
                    agg("ic.index_column_id", "ic.is_included_column = 1")
                ),
                &p,
            )
            .await?
        {
            let unique = if cell(&r, 1) == "1" { "UNIQUE " } else { "" };
            let mut l = format!(
                "CREATE {unique}{} INDEX {} ON {qname}",
                cell(&r, 2),
                cell(&r, 0)
            );
            let (k, inc) = (cell(&r, 3), cell(&r, 4));
            if !k.is_empty() {
                l += &format!(" ({k})");
            }
            if !inc.is_empty() {
                l += &format!(" INCLUDE ({inc})");
            }
            if let Some(f) = r.get(5).cloned().flatten() {
                l += &format!(" WHERE {f}");
            }
            out.push(l);
        }

        // Foreign keys last: tables that point at each other still load.
        for r in self
            .rows(
                &format!(
                    "select quotename(f.name), \
                       string_agg(quotename(col_name(fc.parent_object_id, fc.parent_column_id)), ', ') \
                         within group (order by fc.constraint_column_id), \
                       quotename(object_schema_name(f.referenced_object_id)) + '.' \
                         + quotename(object_name(f.referenced_object_id)), \
                       string_agg(quotename(col_name(fc.referenced_object_id, fc.referenced_column_id)), ', ') \
                         within group (order by fc.constraint_column_id), \
                       f.delete_referential_action_desc, f.update_referential_action_desc \
                     from sys.foreign_keys f \
                     join sys.foreign_key_columns fc on fc.constraint_object_id = f.object_id \
                     where f.parent_object_id = {object} \
                     group by f.name, f.referenced_object_id, \
                       f.delete_referential_action_desc, f.update_referential_action_desc \
                     order by f.name"
                ),
                &p,
            )
            .await?
        {
            let mut l = format!(
                "ALTER TABLE {qname} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
                cell(&r, 0),
                cell(&r, 1),
                cell(&r, 2),
                cell(&r, 3)
            );
            for (on, act) in [("DELETE", cell(&r, 4)), ("UPDATE", cell(&r, 5))] {
                if !act.is_empty() && act != "NO_ACTION" {
                    l += &format!(" ON {on} {}", act.replace('_', " "));
                }
            }
            out.push(l);
        }
        Ok(crate::types::join_statements(out))
    }

    async fn describe_table(&mut self, table: &TableRef) -> Result<TableDetail, DriverError> {
        let schema = table.schema.clone().unwrap_or_else(|| "dbo".into());
        let p = [schema.as_str(), table.name.as_str()];
        let object = "object_id(quotename(@P1) + '.' + quotename(@P2))";

        let columns = self
            .rows(
                &format!(
                    "select c.name, \
                       type_name(c.user_type_id) + case \
                         when type_name(c.user_type_id) in ('varchar', 'char', 'varbinary', 'binary') \
                           then '(' + case when c.max_length = -1 then 'max' else cast(c.max_length as varchar) end + ')' \
                         when type_name(c.user_type_id) in ('nvarchar', 'nchar') \
                           then '(' + case when c.max_length = -1 then 'max' else cast(c.max_length / 2 as varchar) end + ')' \
                         when type_name(c.user_type_id) in ('decimal', 'numeric') \
                           then '(' + cast(c.precision as varchar) + ',' + cast(c.scale as varchar) + ')' \
                         else '' end, \
                       c.is_nullable, dc.definition, \
                       case when exists (select 1 from sys.index_columns ic \
                         join sys.indexes i on i.object_id = ic.object_id and i.index_id = ic.index_id \
                         where i.is_primary_key = 1 and ic.object_id = c.object_id \
                           and ic.column_id = c.column_id) then 1 else 0 end, \
                       cast(ep.value as nvarchar(4000)) \
                     from sys.columns c \
                     left join sys.default_constraints dc on dc.object_id = c.default_object_id \
                     left join sys.extended_properties ep on ep.major_id = c.object_id \
                       and ep.minor_id = c.column_id and ep.class = 1 and ep.name = 'MS_Description' \
                     where c.object_id = {object} order by c.column_id"
                ),
                &p,
            )
            .await?
            .into_iter()
            .map(|r| ColumnInfo {
                name: r[0].clone().unwrap_or_default(),
                data_type: r[1].clone().unwrap_or_default(),
                nullable: r[2].as_deref() == Some("true"),
                default: r[3].clone(),
                primary_key: r[4].as_deref() == Some("1"),
                comment: r[5].clone(),
                extra: None,
            })
            .collect();

        let mut indexes: Vec<IndexInfo> = Vec::new();
        for r in self
            .rows(
                &format!(
                    "select i.name, col_name(ic.object_id, ic.column_id), i.is_unique, i.is_primary_key \
                     from sys.indexes i join sys.index_columns ic \
                       on ic.object_id = i.object_id and ic.index_id = i.index_id \
                     where i.object_id = {object} and i.name is not null and ic.is_included_column = 0 \
                     order by i.is_primary_key desc, i.name, ic.key_ordinal"
                ),
                &p,
            )
            .await?
        {
            let name = r[0].clone().unwrap_or_default();
            let column = r[1].clone().unwrap_or_default();
            match indexes.last_mut() {
                Some(last) if last.name == name => last.columns.push(column),
                _ => indexes.push(IndexInfo {
                    name,
                    columns: vec![column],
                    unique: r[2].as_deref() == Some("true"),
                    primary: r[3].as_deref() == Some("true"),
                }),
            }
        }

        let mut foreign_keys: Vec<ForeignKey> = Vec::new();
        for r in self
            .rows(
                &format!(
                    "select fk.name, col_name(fkc.parent_object_id, fkc.parent_column_id), \
                       object_schema_name(fkc.referenced_object_id), object_name(fkc.referenced_object_id), \
                       col_name(fkc.referenced_object_id, fkc.referenced_column_id) \
                     from sys.foreign_keys fk join sys.foreign_key_columns fkc \
                       on fkc.constraint_object_id = fk.object_id \
                     where fk.parent_object_id = {object} \
                     order by fk.name, fkc.constraint_column_id"
                ),
                &p,
            )
            .await?
        {
            let name = r[0].clone().unwrap_or_default();
            let (col, ref_col) = (
                r[1].clone().unwrap_or_default(),
                r[4].clone().unwrap_or_default(),
            );
            match foreign_keys.last_mut() {
                Some(last) if last.name == name => {
                    last.columns.push(col);
                    last.ref_columns.push(ref_col);
                }
                _ => foreign_keys.push(ForeignKey {
                    name,
                    columns: vec![col],
                    ref_schema: r[2].clone(),
                    ref_table: r[3].clone().unwrap_or_default(),
                    ref_columns: vec![ref_col],
                }),
            }
        }

        let checks = self
            .rows(
                &format!(
                    "select name, definition from sys.check_constraints \
                     where parent_object_id = {object} order by name"
                ),
                &p,
            )
            .await?
            .into_iter()
            .map(|r| CheckInfo {
                name: r[0].clone().unwrap_or_default(),
                expr: r[1].clone().unwrap_or_default(),
            })
            .collect();

        let comment = self
            .rows(
                &format!(
                    "select cast(value as nvarchar(4000)) from sys.extended_properties \
                     where major_id = {object} and minor_id = 0 and class = 1 \
                     and name = 'MS_Description'"
                ),
                &p,
            )
            .await?
            .into_iter()
            .next()
            .and_then(|r| r.into_iter().next().flatten());

        Ok(TableDetail {
            columns,
            indexes,
            foreign_keys,
            checks,
            comment,
        })
    }

    async fn routines(&mut self) -> Result<Option<Vec<Routine>>, DriverError> {
        let rows = self
            .rows(
                "select s.name, o.name, o.type, cast(o.object_id as nvarchar(20)), \
                   isnull((select string_agg(p.name + ' ' + type_name(p.user_type_id), ', ') \
                             within group (order by p.parameter_id) \
                           from sys.parameters p where p.object_id = o.object_id and p.parameter_id > 0), ''), \
                   isnull((select type_name(p.user_type_id) from sys.parameters p \
                           where p.object_id = o.object_id and p.parameter_id = 0), \
                          case when o.type in ('IF', 'TF', 'FT') then 'table' else '' end), \
                   user_name(objectproperty(o.object_id, 'OwnerId')) \
                 from sys.objects o join sys.schemas s on s.schema_id = o.schema_id \
                 where o.type in ('FN', 'IF', 'TF', 'P', 'PC', 'FS', 'FT', 'AF') and o.is_ms_shipped = 0 \
                 order by s.name, o.name",
                &[],
            )
            .await?;
        Ok(Some(
            rows.into_iter()
                .map(|r| {
                    let t = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
                    let ty = t(2).trim().to_owned();
                    Routine {
                        schema: r[0].clone(),
                        name: t(1),
                        args: t(4),
                        returns: t(5),
                        kind: match ty.as_str() {
                            "P" | "PC" => RoutineKind::Procedure,
                            "AF" => RoutineKind::Aggregate,
                            _ => RoutineKind::Function,
                        },
                        language: if matches!(ty.as_str(), "PC" | "FS" | "FT" | "AF") { "CLR" } else { "T-SQL" }
                            .into(),
                        key: t(3),
                        extension: false,
                        volatility: None,
                        security_definer: false,
                        owner: r.get(6).cloned().flatten(),
                    }
                })
                .collect(),
        ))
    }

    async fn routine_source(&mut self, routine: &Routine) -> Result<Option<String>, DriverError> {
        let row = self
            .rows(
                "select object_definition(cast(@P1 as int)), object_name(cast(@P1 as int))",
                &[routine.key.as_str()],
            )
            .await?
            .into_iter()
            .next()
            .unwrap_or_default();
        match (row.first().cloned().flatten(), row.get(1).cloned().flatten()) {
            (Some(text), _) => Ok(Some(text.trim().to_owned())),
            // There, but this login may not see its text (VIEW DEFINITION).
            (None, Some(_)) => Ok(None),
            (None, None) => Err(DriverError::query(format!("{} is not there any more.", routine.signature()))),
        }
    }

    async fn triggers(&mut self, table: &TableRef) -> Result<Option<Vec<TriggerInfo>>, DriverError> {
        let schema = table.schema.clone().unwrap_or_else(|| "dbo".into());
        let rows = self
            .rows(
                "select t.name, cast(t.is_instead_of_trigger as int), cast(t.is_disabled as int), \
                   isnull((select string_agg(e.type_desc, ', ') from sys.trigger_events e \
                           where e.object_id = t.object_id), ''), \
                   object_definition(t.object_id) \
                 from sys.triggers t \
                 where t.parent_id = object_id(quotename(@P1) + '.' + quotename(@P2)) \
                 order by t.name",
                &[schema.as_str(), table.name.as_str()],
            )
            .await?;
        Ok(Some(
            rows.into_iter()
                .map(|r| {
                    let t = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
                    TriggerInfo {
                        name: t(0),
                        timing: if t(1) == "1" { "Instead of" } else { "After" }.into(),
                        events: t(3).split(", ").map(sentence_case).collect::<Vec<_>>().join(", "),
                        level: "Statement".into(),
                        calls: None,
                        enabled: t(2) != "1",
                        source: t(4).trim().to_owned(),
                    }
                })
                .collect(),
        ))
    }

    /// Logins and server roles: who can reach this server. A login without
    /// VIEW ANY DEFINITION sees itself and the fixed roles only.
    async fn roles(&mut self) -> Result<Option<Vec<RoleInfo>>, DriverError> {
        let rows = self
            .rows(
                "select p.name, p.type, cast(isnull(p.is_disabled, 0) as int), \
                   cast(isnull(is_srvrolemember('sysadmin', p.name), 0) as int), \
                   cast(isnull(is_srvrolemember('dbcreator', p.name), 0) as int), \
                   cast(isnull(is_srvrolemember('securityadmin', p.name), 0) as int), \
                   isnull((select string_agg(r.name, char(31)) from sys.server_role_members m \
                           join sys.server_principals r on r.principal_id = m.role_principal_id \
                           where m.member_principal_id = p.principal_id), '') \
                 from sys.server_principals p \
                 where p.type in ('S', 'U', 'G', 'R', 'E', 'X') and p.name not like '##%' \
                   and p.name not like 'NT %' and p.name <> 'public' \
                 order by p.name",
                &[],
            )
            .await?;
        Ok(Some(
            rows.into_iter()
                .map(|r| {
                    let t = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
                    let role = t(1).trim() == "R";
                    RoleInfo {
                        name: t(0),
                        can_login: !role && t(2) != "1",
                        superuser: t(3) == "1",
                        create_db: t(4) == "1",
                        create_role: t(5) == "1",
                        member_of: t(6).split('\u{1f}').filter(|s| !s.is_empty()).map(str::to_owned).collect(),
                        conn_limit: None,
                        valid_until: None,
                    }
                })
                .collect(),
        ))
    }

    async fn whoami(&mut self) -> Result<Option<Role>, DriverError> {
        let row = self
            .rows("select suser_sname(), is_srvrolemember('sysadmin')", &[])
            .await?
            .into_iter()
            .next()
            .unwrap_or_default();
        Ok(row.first().cloned().flatten().map(|name| Role {
            name,
            superuser: row.get(1).cloned().flatten().as_deref() == Some("1"),
        }))
    }

    async fn server_version(&mut self) -> Result<String, DriverError> {
        let row = self
            .rows(
                "select cast(serverproperty('ProductVersion') as nvarchar(64)), \
                        cast(serverproperty('Edition') as nvarchar(128))",
                &[],
            )
            .await?
            .into_iter()
            .next()
            .unwrap_or_default();
        let version = row.first().cloned().flatten().unwrap_or_default();
        Ok(version_label(
            &version,
            row.get(1).cloned().flatten().as_deref(),
        ))
    }
}

/// `SQL Server 2022 (16.0.4135.4, Developer Edition (64-bit))`.
fn version_label(version: &str, edition: Option<&str>) -> String {
    let year = match version
        .split('.')
        .next()
        .and_then(|m| m.parse::<u32>().ok())
    {
        Some(17) => "2025 ",
        Some(16) => "2022 ",
        Some(15) => "2019 ",
        Some(14) => "2017 ",
        Some(13) => "2016 ",
        Some(12) => "2014 ",
        _ => "",
    };
    match edition {
        Some(e) => format!("SQL Server {year}({version}, {e})"),
        None => format!("SQL Server {year}({version})"),
    }
}

/// A write gets `SELECT @@ROWCOUNT` after it, read and hidden, because a
/// batch reports no count otherwise. Anything else is sent as it is (a
/// CREATE PROCEDURE must be alone in its batch).
fn with_rowcount(sql: &str) -> String {
    let first = sql
        .trim_start()
        .split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(first.as_str(), "insert" | "update" | "delete" | "merge") {
        format!("{sql}\n;SELECT @@ROWCOUNT AS [{ROWCOUNT}]")
    } else {
        sql.to_owned()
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

/// Owns the connection while `sql` runs: streams it in pages, then hands
/// the connection back. When it stops with work left on the server (a
/// cancel, a closed pause, a sink that had enough), it sends an Attention
/// so the server stops too and the connection is ready again.
async fn query_task(
    mut conn: Conn,
    sql: String,
    page: usize,
    first: mpsc::Sender<Msg>,
    mut cmds: mpsc::Receiver<Cmd>,
    mut cancel: watch::Receiver<u64>,
) -> Option<Conn> {
    let stop = stream_pages(&mut conn, &sql, page, first, &mut cmds, &mut cancel).await;
    if stop && !resync(&mut conn).await {
        // Never reuse a connection that might answer the wrong query.
        return None;
    }
    Some(conn)
}

/// Stops the server's work (Attention) and proves the connection is in step
/// again: a marked `SELECT` must come back as the very next answer. A cancel
/// that cut a row in half can leave it out of step; then it is dropped.
async fn resync(conn: &mut Conn) -> bool {
    let check = async {
        conn.cancel_query().await.ok()?;
        let rows = conn
            .simple_query(format!("SELECT {SYNC} AS [__olv_sync]"))
            .await
            .ok()?
            .into_results()
            .await
            .ok()?;
        let ok = rows.len() == 1
            && rows[0].len() == 1
            && rows[0][0].columns()[0].name() == "__olv_sync"
            && rows[0][0].get::<i32, _>(0) == Some(SYNC);
        ok.then_some(())
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(10), check).await,
        Ok(Some(()))
    )
}

/// Marker the resync check asks for.
const SYNC: i32 = 271_828;

/// Returns whether the server must be told to stop.
async fn stream_pages(
    conn: &mut Conn,
    sql: &str,
    page: usize,
    first: mpsc::Sender<Msg>,
    cmds: &mut mpsc::Receiver<Cmd>,
    cancel: &mut watch::Receiver<u64>,
) -> bool {
    let mut reply = first;
    let started = tokio::select! {
        r = conn.simple_query(sql) => r,
        _ = cancel.changed() => {
            let _ = reply.send(Msg::End(Err(DriverError::cancelled()))).await;
            return true;
        }
    };
    let mut stream = match started {
        Ok(s) => s,
        Err(e) => {
            let _ = reply.send(Msg::End(Err(map_err(&e, sql)))).await;
            return false;
        }
    };
    let mut tail = Tail::default();
    let mut batch: Vec<Vec<Value>> = Vec::with_capacity(BATCH);
    let (mut n, mut sent) = (page, 0usize);
    // Which result we are in: the first is shown, later ones still run.
    let mut shown: Option<usize> = None;
    let mut extra = 0usize;
    let mut in_count = false;
    loop {
        let item = tokio::select! {
            it = stream.try_next() => it,
            _ = cancel.changed() => {
                drop(stream);
                let _ = reply.send(Msg::End(Err(DriverError::cancelled()))).await;
                return true;
            }
        };
        match item {
            Err(e) => {
                let err = map_err(&e, sql);
                if !batch.is_empty() {
                    let _ = reply.send(Msg::Rows(std::mem::take(&mut batch))).await;
                }
                let _ = reply.send(Msg::End(Err(err))).await;
                return false;
            }
            Ok(None) => {
                if !batch.is_empty() && reply.send(Msg::Rows(batch)).await.is_err() {
                    return false;
                }
                if extra > 0 {
                    tail.notices.push(format!(
                        "The batch returned {} results; the first is shown. \
                         Run the statements one at a time to see the others.",
                        extra + 1
                    ));
                }
                let _ = reply.send(Msg::End(Ok(tail))).await;
                return false;
            }
            Ok(Some(QueryItem::Metadata(m))) => {
                let cols = m.columns();
                in_count = cols.len() == 1 && cols[0].name() == ROWCOUNT;
                if in_count {
                    continue;
                }
                if shown.is_none() {
                    shown = Some(m.result_index());
                    let columns = cols
                        .iter()
                        .map(|c| Column::new(c.name(), type_name(c.column_type())))
                        .collect();
                    if reply.send(Msg::Columns(columns)).await.is_err() {
                        return true;
                    }
                } else {
                    extra += 1;
                }
            }
            Ok(Some(QueryItem::Row(row))) => {
                if in_count {
                    tail.rows_affected = row.into_iter().next().and_then(|d| match to_value(d) {
                        Value::Int(i) => u64::try_from(i).ok(),
                        _ => None,
                    });
                    continue;
                }
                if extra > 0 {
                    continue; // a later result: read, not shown
                }
                batch.push(row.into_iter().map(to_value).collect());
                sent += 1;
                if batch.len() == BATCH
                    && reply
                        .send(Msg::Rows(std::mem::take(&mut batch)))
                        .await
                        .is_err()
                {
                    return true;
                }
                if sent == n {
                    if !batch.is_empty()
                        && reply
                            .send(Msg::Rows(std::mem::take(&mut batch)))
                            .await
                            .is_err()
                    {
                        return true;
                    }
                    let paused = Tail {
                        more: true,
                        ..Tail::default()
                    };
                    let _ = reply.send(Msg::End(Ok(paused))).await;
                    match cmds.recv().await {
                        Some(Cmd::More(k, tx)) => (n, sent, reply) = (k, 0, tx),
                        _ => return true, // closed while paused
                    }
                }
            }
        }
    }
}

/// Opens a connection, giving the whole sign-in [`CONNECT_WAIT`]: a host
/// that takes the socket and then says nothing must not hang the app.
async fn open(c: &Config) -> Result<Conn, DriverError> {
    open_within(c, CONNECT_WAIT).await
}

async fn open_within(c: &Config, wait: Duration) -> Result<Conn, DriverError> {
    let addr = c.get_addr();
    let sign_in = async {
        let tcp = dial(&addr)
            .await
            .map_err(|e| DriverError::connect(format!("Could not reach {addr}: {e}")))?;
        let _ = tcp.set_nodelay(true);
        Client::connect(c.clone(), tcp.compat_write())
            .await
            .map_err(|e| {
                let mut err = map_err(&e, "");
                err.kind = ErrorKind::Connect;
                err
            })
    };
    match tokio::time::timeout(wait, sign_in).await {
        Ok(r) => r,
        Err(_) => Err(DriverError::connect(format!(
            "{addr} took the connection but did not answer within {} s. \
             Is it a SQL Server, and is the port right?",
            wait.as_secs()
        ))),
    }
}

/// `localhost` dials 127.0.0.1 first and ::1 only when that is refused:
/// Windows tries ::1 first and takes 2 s to give up on it, and Docker
/// publishes ports on 127.0.0.1 only. The TLS name stays "localhost".
async fn dial(addr: &str) -> std::io::Result<TcpStream> {
    let local_port = addr
        .rsplit_once(':')
        .filter(|(host, _)| host.eq_ignore_ascii_case("localhost"))
        .and_then(|(_, port)| port.parse::<u16>().ok());
    let Some(port) = local_port else {
        return TcpStream::connect(addr).await;
    };
    match TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).await {
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            TcpStream::connect((std::net::Ipv6Addr::LOCALHOST, port)).await
        }
        r => r,
    }
}

/// The server would not encrypt (tiberius's words for it).
fn not_offered(e: &DriverError) -> bool {
    e.message
        .contains("does not allow the requested encryption level")
}

/// Errors that end the session: the app reconnects and says so.
fn ends_session(code: u32, class: u8) -> bool {
    class >= 20 || matches!(code, 596 | 6005 | 6006)
}

fn map_err(e: &tiberius::error::Error, sql: &str) -> DriverError {
    use tiberius::error::Error;
    match e {
        Error::Server(t) => {
            let mut err = DriverError::query(t.message());
            err.code = Some(t.code().to_string());
            if t.code() == 18456 || ends_session(t.code(), t.class()) {
                err.kind = ErrorKind::Connect;
            }
            err.position = line_start(sql, t.line());
            err
        }
        Error::Io { .. } | Error::Protocol(_) => {
            DriverError::connect(format!("The connection to the server was lost: {e}"))
        }
        Error::Routing { host, port } => DriverError::connect(format!(
            "The server sent this connection to {host}:{port}. Connect to that address."
        )),
        other => DriverError::query(other.to_string()),
    }
}

/// SQL Server reports the line of an error, not the column: point at the
/// start of that line (1-based line, 0-based character offset).
fn line_start(sql: &str, line: u32) -> Option<usize> {
    if line == 0 || sql.is_empty() {
        return None;
    }
    let mut chars = 0;
    for (i, l) in sql.split('\n').enumerate() {
        if i + 1 == line as usize {
            let lead = l.chars().take_while(|c| c.is_whitespace()).count();
            return Some(chars + lead);
        }
        chars += l.chars().count() + 1;
    }
    None
}

fn type_name(t: ColumnType) -> &'static str {
    match t {
        ColumnType::Null => "null",
        ColumnType::Bit | ColumnType::Bitn => "bit",
        ColumnType::Int1 => "tinyint",
        ColumnType::Int2 => "smallint",
        ColumnType::Int4 | ColumnType::Intn => "int",
        ColumnType::Int8 => "bigint",
        ColumnType::Float4 => "real",
        ColumnType::Float8 | ColumnType::Floatn => "float",
        ColumnType::Money => "money",
        ColumnType::Money4 => "smallmoney",
        ColumnType::Decimaln => "decimal",
        ColumnType::Numericn => "numeric",
        ColumnType::Datetime | ColumnType::Datetimen => "datetime",
        ColumnType::Datetime4 => "smalldatetime",
        ColumnType::Daten => "date",
        ColumnType::Timen => "time",
        ColumnType::Datetime2 => "datetime2",
        ColumnType::DatetimeOffsetn => "datetimeoffset",
        ColumnType::Guid => "uniqueidentifier",
        ColumnType::BigVarBin => "varbinary",
        ColumnType::BigBinary => "binary",
        ColumnType::BigVarChar => "varchar",
        ColumnType::BigChar => "char",
        ColumnType::NVarchar => "nvarchar",
        ColumnType::NChar => "nchar",
        ColumnType::Xml => "xml",
        ColumnType::Udt => "udt",
        ColumnType::Text => "text",
        ColumnType::Image => "image",
        ColumnType::NText => "ntext",
        ColumnType::SSVariant => "sql_variant",
    }
}

fn to_value(d: ColumnData<'static>) -> Value {
    use ColumnData as D;
    let v = match d {
        D::U8(v) => v.map(|x| Value::Int(x.into())),
        D::I16(v) => v.map(|x| Value::Int(x.into())),
        D::I32(v) => v.map(|x| Value::Int(x.into())),
        D::I64(v) => v.map(Value::Int),
        D::F32(v) => v.map(|x| Value::Float(x.into())),
        D::F64(v) => v.map(Value::Float),
        D::Bit(v) => v.map(Value::Bool),
        D::String(v) => v.map(|s| Value::Text(s.into_owned())),
        D::Guid(v) => v.map(|g| Value::Text(g.to_string().to_uppercase())),
        D::Binary(v) => v.map(|b| Value::Bytes(b.into_owned())),
        D::Numeric(v) => v.map(|n| Value::Text(n.to_string())),
        D::Xml(v) => v.map(|x| Value::Text(x.into_owned().into_string())),
        D::DateTime(v) => v.map(|t| {
            // 1/300 s ticks, shown to the millisecond as SQL Server rounds them.
            let ms = (u64::from(t.seconds_fragments()) * 10 + 1) / 3;
            Value::Text(format!(
                "{} {}",
                ymd(i64::from(t.days()) - DAYS_1900),
                hms(ms * 1_000_000, 3)
            ))
        }),
        D::SmallDateTime(v) => v.map(|t| {
            let ns = u64::from(t.seconds_fragments()) * 60 * 1_000_000_000;
            Value::Text(format!(
                "{} {}",
                ymd(i64::from(t.days()) - DAYS_1900),
                hms(ns, 0)
            ))
        }),
        D::Date(v) => v.map(|d| Value::Text(ymd(i64::from(d.days()) - DAYS_0001))),
        D::Time(v) => v.map(|t| Value::Text(hms(time_ns(t), t.scale()))),
        D::DateTime2(v) => v.map(|t| {
            Value::Text(format!(
                "{} {}",
                ymd(i64::from(t.date().days()) - DAYS_0001),
                hms(time_ns(t.time()), t.time().scale())
            ))
        }),
        D::DateTimeOffset(v) => v.map(|t| {
            // Sent as UTC plus the offset: shown in its own time zone.
            let (dt, offset) = (t.datetime2(), i64::from(t.offset()));
            let ns = time_ns(dt.time()) as i64 + offset * 60 * 1_000_000_000;
            let day_ns = 86_400 * 1_000_000_000i64;
            let days = i64::from(dt.date().days()) - DAYS_0001 + ns.div_euclid(day_ns);
            let sign = if offset < 0 { '-' } else { '+' };
            Value::Text(format!(
                "{} {} {sign}{:02}:{:02}",
                ymd(days),
                hms(ns.rem_euclid(day_ns) as u64, dt.time().scale()),
                offset.abs() / 60,
                offset.abs() % 60
            ))
        }),
    };
    v.unwrap_or(Value::Null)
}

/// Days from 0001-01-01 and from 1900-01-01 to 1970-01-01.
const DAYS_0001: i64 = 719_162;
const DAYS_1900: i64 = 25_567;

fn time_ns(t: tiberius::time::Time) -> u64 {
    t.increments() * 10u64.pow(9 - u32::from(t.scale().min(9)))
}

/// `YYYY-MM-DD` for days since 1970-01-01 (proleptic Gregorian).
fn ymd(days: i64) -> String {
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// `hh:mm:ss` plus `scale` fraction digits, from nanoseconds since midnight.
fn hms(ns: u64, scale: u8) -> String {
    let secs = ns / 1_000_000_000;
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    let mut out = format!("{h:02}:{m:02}:{s:02}");
    if scale > 0 {
        let frac = ns % 1_000_000_000;
        let digits = format!("{frac:09}");
        out.push('.');
        out.push_str(&digits[..usize::from(scale.min(9))]);
    }
    out
}

/// A column's type as it is written in a CREATE TABLE, from sys.columns `c`.
const TYPE_TEXT: &str = "type_name(c.user_type_id) + case \
     when type_name(c.user_type_id) in ('varchar', 'char', 'varbinary', 'binary') \
       then '(' + case when c.max_length = -1 then 'max' else cast(c.max_length as varchar) end + ')' \
     when type_name(c.user_type_id) in ('nvarchar', 'nchar') \
       then '(' + case when c.max_length = -1 then 'max' else cast(c.max_length / 2 as varchar) end + ')' \
     when type_name(c.user_type_id) in ('decimal', 'numeric') \
       then '(' + cast(c.precision as varchar) + ',' + cast(c.scale as varchar) + ')' \
     when type_name(c.user_type_id) in ('datetime2', 'time', 'datetimeoffset') \
       then '(' + cast(c.scale as varchar) + ')' \
     else '' end";

#[cfg(test)]
mod tests {
    //! Live tests run when `OLV_TEST_MSSQL` is set, e.g.
    //! `mssql://sa:secret@127.0.0.1:51433/master` (a local Docker server).
    use super::*;
    use crate::CollectSink;
    use olv_core::{Engine, Environment};

    #[test]
    fn dates_and_times_format_like_the_server() {
        assert_eq!(ymd(0), "1970-01-01");
        assert_eq!(ymd(-DAYS_0001), "0001-01-01");
        assert_eq!(ymd(-DAYS_1900), "1900-01-01");
        // date's last day: 3,652,058 days after 0001-01-01.
        assert_eq!(ymd(3_652_058 - DAYS_0001), "9999-12-31");
        assert_eq!(ymd(19_723), "2024-01-01");
        assert_eq!(ymd(19_782), "2024-02-29");
        assert_eq!(hms(0, 0), "00:00:00");
        assert_eq!(hms(3_723_000_000_000, 3), "01:02:03.000");
        assert_eq!(hms(86_399_999_999_900, 7), "23:59:59.9999999");
    }

    #[test]
    fn errors_point_at_their_line() {
        let sql = "select 1\n  select nope\nselect 3";
        assert_eq!(line_start(sql, 2), Some(11));
        assert_eq!(line_start(sql, 1), Some(0));
        assert_eq!(line_start(sql, 9), None);
        assert_eq!(line_start(sql, 0), None);
    }

    #[test]
    fn writes_get_their_row_count() {
        for w in [
            "update t set a = 1",
            "  INSERT into t values (1)",
            "delete t",
            "merge t using s on 1=1 when matched then delete;",
        ] {
            assert!(
                with_rowcount(w).ends_with(&format!("AS [{ROWCOUNT}]")),
                "{w}"
            );
            assert!(with_rowcount(w).starts_with(w));
        }
        // A trailing comment cannot swallow it: it starts on a new line.
        assert!(with_rowcount("delete t -- all").contains("-- all\n;SELECT"));
        for r in [
            "select 1",
            "create procedure p as select 1",
            "exec p",
            "with x as (select 1) select * from x",
        ] {
            assert_eq!(with_rowcount(r), r);
        }
    }

    #[test]
    fn loopback_hosts() {
        for h in ["localhost", "127.0.0.1", "::1", "[::1]", "LOCALHOST"] {
            assert!(crate::is_loopback(h), "{h}");
        }
        for h in ["10.0.0.5", "db.example.com", "localhost.evil.com"] {
            assert!(!crate::is_loopback(h), "{h}");
        }
    }

    #[test]
    fn version_names_the_year() {
        assert_eq!(
            version_label("16.0.4135.4", Some("Developer Edition (64-bit)")),
            "SQL Server 2022 (16.0.4135.4, Developer Edition (64-bit))"
        );
        assert_eq!(version_label("99.0", None), "SQL Server (99.0)");
    }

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
        let mut c = Config::new();
        c.host("127.0.0.1");
        c.port(port);
        c.trust_cert();
        let r = tokio::time::timeout(
            Duration::from_secs(30),
            open_within(&c, Duration::from_secs(1)),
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

    /// A server on ::1 only is still found by `localhost`.
    #[tokio::test]
    async fn localhost_falls_back_to_ipv6() {
        let Ok(listener) = tokio::net::TcpListener::bind("[::1]:0").await else {
            eprintln!("no IPv6 on this PC; skipping");
            return;
        };
        let port = listener.local_addr().unwrap().port();
        let tcp = dial(&format!("localhost:{port}")).await.unwrap();
        assert!(tcp.peer_addr().unwrap().is_ipv6());
        let v4 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = v4.local_addr().unwrap().port();
        let tcp = dial(&format!("LocalHost:{port}")).await.unwrap();
        assert!(tcp.peer_addr().unwrap().is_ipv4());
    }

    fn config() -> Option<(ConnectionConfig, Option<String>)> {
        let url = std::env::var("OLV_TEST_MSSQL").ok()?;
        let rest = url.strip_prefix("mssql://")?;
        let (auth, hostpart) = rest.rsplit_once('@')?;
        let (user, pass) = auth
            .split_once(':')
            .map(|(u, p)| (u, Some(p.to_owned())))
            .unwrap_or((auth, None));
        let (hostport, db) = hostpart.split_once('/').unwrap_or((hostpart, ""));
        let (host, port) = hostport.split_once(':').unwrap_or((hostport, "1433"));
        let mut c = ConnectionConfig::new("test", Engine::SqlServer);
        c.host = Some(host.into());
        c.port = port.parse().ok();
        c.user = Some(user.into());
        c.database = (!db.is_empty()).then(|| db.into());
        Some((c, pass))
    }

    #[tokio::test]
    async fn routines_triggers_and_roles() {
        let Some(mut s) = session().await else { return };
        let mut sink = CollectSink::default();
        for sql in [
            "drop table if exists dbo.olv_orders",
            "drop function if exists dbo.olv_tax",
            "drop procedure if exists dbo.olv_close",
            "create table dbo.olv_orders (id int primary key, status nvarchar(20))",
            "create function dbo.olv_tax(@amount decimal(10,2)) returns decimal(10,2) as begin return @amount * 1.18 end",
            "create procedure dbo.olv_close @m int as select @m",
            "create trigger dbo.olv_audit on dbo.olv_orders after insert, update as begin set nocount on end",
            "disable trigger dbo.olv_audit on dbo.olv_orders",
        ] {
            s.execute(sql, &mut sink).await.unwrap();
        }
        let list = s.routines().await.unwrap().unwrap();
        let tax = list.iter().find(|r| r.name == "olv_tax").expect("olv_tax listed");
        assert_eq!(tax.signature(), "olv_tax(@amount decimal)");
        assert_eq!(tax.returns, "decimal");
        assert_eq!(tax.language, "T-SQL");
        let close = list.iter().find(|r| r.name == "olv_close").unwrap();
        assert_eq!(close.kind, RoutineKind::Procedure);
        let src = s.routine_source(tax).await.unwrap().unwrap();
        assert!(src.contains("@amount * 1.18"), "{src}");
        let t = TableRef { schema: Some("dbo".into()), name: "olv_orders".into(), kind: TableKind::Table };
        let trig = s.triggers(&t).await.unwrap().unwrap();
        assert_eq!(trig.len(), 1);
        assert_eq!(trig[0].timing, "After");
        assert_eq!(trig[0].level, "Statement");
        assert!(trig[0].events.contains("Insert") && trig[0].events.contains("Update"), "{}", trig[0].events);
        assert!(!trig[0].enabled);
        let roles = s.roles().await.unwrap().unwrap();
        let me = s.whoami().await.unwrap().unwrap().name;
        let mine = roles.iter().find(|r| r.name == me).expect("me listed");
        assert!(mine.can_login);
        assert!(roles.iter().any(|r| r.name == "sysadmin" && !r.can_login));
        let tax = tax.clone();
        s.execute("drop function dbo.olv_tax", &mut sink).await.unwrap();
        let e = s.routine_source(&tax).await.unwrap_err();
        assert!(e.message.contains("not there any more"), "{}", e.message);
        for sql in ["drop table dbo.olv_orders", "drop procedure dbo.olv_close"] {
            s.execute(sql, &mut sink).await.unwrap();
        }
    }

    async fn session() -> Option<MsSqlSession> {
        let Some((cfg, pass)) = config() else {
            eprintln!("OLV_TEST_MSSQL not set; skipping");
            return None;
        };
        Some(MsSqlSession::connect(&cfg, pass.as_deref()).await.unwrap())
    }

    /// Windows tries ::1 first for `localhost` and takes 2 s to give up
    /// on it; Docker publishes on 127.0.0.1 only.
    #[tokio::test]
    async fn localhost_does_not_wait_for_ipv6() {
        let Some((mut cfg, pass)) = config() else {
            return;
        };
        cfg.host = Some("localhost".into());
        let started = std::time::Instant::now();
        MsSqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
        let took = started.elapsed();
        assert!(took < Duration::from_millis(1500), "took {took:?}");
    }

    async fn one(s: &mut MsSqlSession, sql: &str) -> Vec<Vec<Value>> {
        let mut sink = CollectSink::default();
        s.execute(sql, &mut sink).await.unwrap();
        sink.rows
    }

    #[tokio::test]
    async fn views_say_which_tables_they_read() {
        let Some(mut s) = session().await else { return };
        for sql in [
            "drop view if exists dbo.olv_vr_ab",
            "drop table if exists dbo.olv_vr_b",
            "drop table if exists dbo.olv_vr_a",
            "create table dbo.olv_vr_a (id int primary key)",
            "create table dbo.olv_vr_b (id int primary key, a_id int references dbo.olv_vr_a(id))",
            "create view dbo.olv_vr_ab as select b.id from dbo.olv_vr_b b join dbo.olv_vr_a a on a.id = b.a_id",
        ] {
            one(&mut s, sql).await;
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
            "drop view dbo.olv_vr_ab",
            "drop table dbo.olv_vr_b",
            "drop table dbo.olv_vr_a",
        ] {
            one(&mut s, sql).await;
        }
        assert_eq!(reads, vec!["olv_vr_a".to_owned(), "olv_vr_b".to_owned()]);
    }

    #[tokio::test]
    async fn end_to_end() {
        let Some(mut s) = session().await else { return };
        let version = s.server_version().await.unwrap();
        assert!(version.starts_with("SQL Server 20"), "{version}");

        let table = format!("olv_t_{}", std::process::id());
        one(&mut s, &format!("drop table if exists {table}")).await;
        one(
            &mut s,
            &format!(
                "create table {table} (id bigint primary key, name nvarchar(20), ok bit, \
                 score float, amount decimal(10,2), raw varbinary(4), at datetime2(3), \
                 small smallint, g uniqueidentifier)"
            ),
        )
        .await;
        let mut sink = CollectSink::default();
        let sum = s
            .execute(
                &format!(
                    "insert into {table} \
                     select top (1000) n, concat(N'n', n), n % 2, n / 2.0, n * 1.25, 0x00ff, \
                       '2026-01-02 03:04:05.678', n % 300, '6F9619FF-8B86-D011-B42D-00C04FC964FF' \
                     from (select row_number() over (order by (select null)) as n \
                           from sys.all_objects a cross join sys.all_objects b) g"
                ),
                &mut sink,
            )
            .await
            .unwrap();
        assert_eq!(sum.rows_affected, Some(1000));
        assert!(sink.columns.is_empty(), "the row count stays hidden");

        let mut sink = CollectSink::default();
        let sum = s
            .execute(&format!("select * from {table} order by id"), &mut sink)
            .await
            .unwrap();
        assert_eq!(sum.rows, 1000);
        let types: Vec<_> = sink.columns.iter().map(|c| c.type_name.as_str()).collect();
        assert_eq!(
            types,
            [
                "bigint",
                "nvarchar",
                "bit",
                "float",
                "decimal",
                "varbinary",
                "datetime2",
                "smallint",
                "uniqueidentifier"
            ]
        );
        assert!(sink.columns[4].numeric);
        assert_eq!(
            sink.rows[1],
            vec![
                Value::Int(2),
                Value::Text("n2".into()),
                Value::Bool(false),
                Value::Float(1.0),
                Value::Text("2.50".into()),
                Value::Bytes(vec![0, 255]),
                Value::Text("2026-01-02 03:04:05.678".into()),
                Value::Int(2),
                Value::Text("6F9619FF-8B86-D011-B42D-00C04FC964FF".into()),
            ]
        );

        // Catalog for the tree and autocomplete.
        let tables = s.list_tables().await.unwrap();
        assert!(tables
            .iter()
            .any(|t| t.name == table && t.schema.as_deref() == Some("dbo")));
        let cols: Vec<_> = s
            .list_columns()
            .await
            .unwrap()
            .into_iter()
            .filter(|c| c.table == table)
            .map(|c| c.name)
            .collect();
        assert_eq!(cols[..3], ["id", "name", "ok"]);

        // Errors carry the code and point at their line.
        let err = s
            .execute(
                &format!("select 1\nselect nope from {table}"),
                &mut CollectSink::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("207"));
        assert_eq!(err.position, Some(9));
        assert_eq!(err.kind, ErrorKind::Query);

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
        assert_eq!(one(&mut s, "select 40 + 2").await[0][0], Value::Int(42));

        // Transactions roll back.
        s.begin().await.unwrap();
        one(&mut s, &format!("delete from {table}")).await;
        s.rollback().await.unwrap();
        assert_eq!(
            one(&mut s, &format!("select count(*) from {table}")).await[0][0],
            Value::Int(1000)
        );

        // Cancel interrupts a long query and the session survives.
        let cancel = s.cancel_handle();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            cancel.cancel();
        });
        let started = Instant::now();
        let err = s
            .execute("waitfor delay '00:00:20'", &mut CollectSink::default())
            .await
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(one(&mut s, "select 7").await[0][0], Value::Int(7));
        // A cancel with nothing running does not hit the next query.
        s.cancel_handle().cancel();
        assert_eq!(one(&mut s, "select 8").await[0][0], Value::Int(8));

        one(&mut s, &format!("drop table {table}")).await;
    }

    /// A batch with several statements runs them all, shows the first
    /// result and says there were more; `#temp` tables and `SET` last for
    /// the session (a batch, not `sp_executesql`).
    #[tokio::test]
    async fn batches_and_session_state() {
        let Some(mut s) = session().await else { return };
        let mut sink = CollectSink::default();
        let sum = s
            .execute(
                "create table #olv (a int)\ninsert into #olv values (1), (2)\nselect a from #olv\nselect 99",
                &mut sink,
            )
            .await
            .unwrap();
        assert_eq!(sink.rows, vec![vec![Value::Int(1)], vec![Value::Int(2)]]);
        assert!(
            sum.notices.iter().any(|n| n.contains("returned 2 results")),
            "{:?}",
            sum.notices
        );
        assert_eq!(
            one(&mut s, "select count(*) from #olv").await[0][0],
            Value::Int(2)
        );
        one(&mut s, "set language british").await;
        assert_eq!(
            one(&mut s, "select @@language").await[0][0],
            Value::Text("British".into())
        );
    }

    #[tokio::test]
    async fn every_date_type_reads_like_the_server_prints_it() {
        let Some(mut s) = session().await else { return };
        let rows = one(
            &mut s,
            "declare @t datetimeoffset(7) = '2024-02-29 23:30:15.1234567 -05:30'; \
             select cast('2024-02-29 13:14:15.997' as datetime), \
                    cast('2024-02-29 13:14:00' as smalldatetime), \
                    cast('0001-01-01' as date), cast('9999-12-31' as date), \
                    cast('13:14:15.1234567' as time(7)), cast('13:14:15' as time(0)), \
                    cast('2024-02-29 13:14:15.12' as datetime2(2)), @t, \
                    convert(varchar(40), @t, 127)",
        )
        .await;
        let texts: Vec<String> = rows[0].iter().map(|v| v.to_string()).collect();
        assert_eq!(
            texts[..8],
            [
                "2024-02-29 13:14:15.997",
                "2024-02-29 13:14:00",
                "0001-01-01",
                "9999-12-31",
                "13:14:15.1234567",
                "13:14:15",
                "2024-02-29 13:14:15.12",
                "2024-02-29 23:30:15.1234567 -05:30",
            ]
        );
    }

    #[tokio::test]
    async fn previews_read_the_rows_a_change_touches() {
        let Some(mut s) = session().await else { return };
        crate::preview_check::check(
            &mut s,
            &[
                "create table #po (id int, cid int, st varchar(9))",
                "create table #pc (id int, vip bit)",
                "insert into #po values (1, 1, 'a'), (2, 1, 'b'), (3, 2, 'c')",
                "insert into #pc values (1, 1), (2, 0)",
            ],
            &[
                ("update top (2) #po set st = 'x' where id > 0", 2),
                (
                    "update o set st = 'x' from #po o join #pc c on c.id = o.cid where c.vip = 1",
                    2,
                ),
                (
                    "delete o from #po o join #pc c on c.id = o.cid where c.vip = 0",
                    1,
                ),
                ("delete #po output deleted.id where cid = 1", 2),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn paging_pauses_and_resumes() {
        let Some(mut s) = session().await else { return };
        let q = "select top (2500) row_number() over (order by (select null)) as n \
                 from sys.all_objects a cross join sys.all_objects b order by n";
        let mut sink = CollectSink::default();
        let sum = s.execute_paged(q, 1000, &mut sink).await.unwrap();
        assert!(sum.more);
        assert_eq!(sink.rows.len(), 1000);
        // The tree still works while the query is paused.
        s.list_tables().await.unwrap();
        let sum = s.fetch_more(1000, &mut sink).await.unwrap();
        assert!(sum.more);
        let sum = s.fetch_more(1000, &mut sink).await.unwrap();
        assert!(!sum.more);
        assert_eq!(sink.rows.len(), 2500);
        assert_eq!(sink.rows[2499][0], Value::Int(2500));
        // A pause ended early leaves the session ready.
        s.execute_paged(q, 10, &mut CollectSink::default())
            .await
            .unwrap();
        assert_eq!(one(&mut s, "select 5").await[0][0], Value::Int(5));
        // Writes are never paged.
        one(&mut s, "create table #p (a int)").await;
        let sum = s
            .execute_paged(
                "insert into #p values (1), (2), (3)",
                1,
                &mut CollectSink::default(),
            )
            .await
            .unwrap();
        assert_eq!(sum.rows_affected, Some(3));
        assert!(!sum.more);
    }

    #[tokio::test]
    async fn ddl_round_trips() {
        let Some(mut s) = session().await else { return };
        one(
            &mut s,
            "if db_id('olv_lab') is null create database olv_lab",
        )
        .await;
        s.use_namespace("olv_lab").await.unwrap();
        let (_, [parent, child, _]) = crate::ddl_check::check(&mut s, Some("dbo"), "varchar").await;
        assert!(
            parent.contains("PRIMARY KEY CLUSTERED ([a], [b])"),
            "{parent}"
        );
        assert!(
            child.contains("FOREIGN KEY ([a], [b]) REFERENCES [dbo].[olv_dp_"),
            "{child}"
        );
    }

    #[tokio::test]
    async fn switches_database_and_describes_a_table() {
        let Some(mut s) = session().await else { return };
        let ns = s.namespaces().await.unwrap().unwrap();
        assert_eq!(ns.kind, NamespaceKind::Database);
        assert!(ns.all.iter().any(|d| d == "master"));
        one(
            &mut s,
            "if db_id('olv_lab') is null create database olv_lab",
        )
        .await;
        s.use_namespace("olv_lab").await.unwrap();
        assert_eq!(
            s.namespaces().await.unwrap().unwrap().current.as_deref(),
            Some("olv_lab")
        );
        one(
            &mut s,
            "drop table if exists dbo.olv_items; drop table if exists dbo.olv_kinds",
        )
        .await;
        one(
            &mut s,
            "create table dbo.olv_kinds (id int primary key, label nvarchar(10) not null)",
        )
        .await;
        one(
            &mut s,
            "create table dbo.olv_items (id int identity primary key, \
               kind int not null references dbo.olv_kinds(id), \
               name nvarchar(40) not null default N'x', price decimal(8,2) check (price > 0), \
               note varchar(max) null)",
        )
        .await;
        one(
            &mut s,
            "create unique index ix_name on dbo.olv_items (name, kind)",
        )
        .await;
        one(
            &mut s,
            "exec sp_addextendedproperty 'MS_Description', N'Things we sell', \
             'SCHEMA', 'dbo', 'TABLE', 'olv_items'",
        )
        .await;
        let d = s
            .describe_table(&TableRef {
                schema: Some("dbo".into()),
                name: "olv_items".into(),
                kind: TableKind::Table,
            })
            .await
            .unwrap();
        let cols: Vec<_> = d
            .columns
            .iter()
            .map(|c| {
                (
                    c.name.as_str(),
                    c.data_type.as_str(),
                    c.nullable,
                    c.primary_key,
                )
            })
            .collect();
        assert_eq!(
            cols,
            [
                ("id", "int", false, true),
                ("kind", "int", false, false),
                ("name", "nvarchar(40)", false, false),
                ("price", "decimal(8,2)", true, false),
                ("note", "varchar(max)", true, false),
            ]
        );
        assert_eq!(d.columns[2].default.as_deref(), Some("(N'x')"));
        assert!(d.indexes.iter().any(|i| i.primary && i.columns == ["id"]));
        assert!(d
            .indexes
            .iter()
            .any(|i| i.name == "ix_name" && i.unique && i.columns == ["name", "kind"]));
        assert_eq!(d.foreign_keys.len(), 1);
        assert_eq!(d.foreign_keys[0].ref_table, "olv_kinds");
        assert_eq!(d.checks.len(), 1);
        assert!(d.checks[0].expr.contains("price"), "{}", d.checks[0].expr);
        assert_eq!(d.comment.as_deref(), Some("Things we sell"));
        one(&mut s, "drop table dbo.olv_items; drop table dbo.olv_kinds").await;
        s.use_namespace("master").await.unwrap();
    }

    #[tokio::test]
    async fn prod_refuses_writes_before_sending_them() {
        let Some((mut cfg, pass)) = config() else {
            return;
        };
        cfg.environment = Environment::Prod;
        let mut s = MsSqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
        assert_eq!(one(&mut s, "select 1").await[0][0], Value::Int(1));
        for sql in [
            "create table #x (a int)",
            "select 1\ndelete from sys.objects",
            "exec sp_who",
            "select * into #y from sys.objects",
        ] {
            let err = s
                .execute(sql, &mut CollectSink::default())
                .await
                .unwrap_err();
            assert!(err.message.contains("read-only"), "{sql}: {}", err.message);
        }
        let who = s.whoami().await.unwrap().unwrap();
        assert!(!who.name.is_empty());
    }

    /// Cancels at many moments (mid-stream of wide rows that straddle
    /// packets, during a wait, between pages). Every query after answers for
    /// itself, never for the one before; at worst the connection is reported
    /// reset (and the next session is clean).
    #[tokio::test]
    async fn cancel_anywhere_never_mixes_up_answers() {
        let Some(mut s) = session().await else { return };
        let mut resets = 0;
        for i in 0..40u64 {
            let delay = Duration::from_millis(2 + (i * 37) % 250);
            let cancel = s.cancel_handle();
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                cancel.cancel();
            });
            let sql = match i % 3 {
                0 => {
                    "select top (200000) a.name + replicate('x', 700) as wide, b.object_id \
                      from sys.all_objects a cross join sys.all_objects b"
                }
                1 => "waitfor delay '00:00:00.150'; select 1",
                _ => {
                    "select count_big(*) from sys.all_objects a cross join sys.all_objects b \
                      cross join sys.all_objects c"
                }
            };
            let r = s.execute(sql, &mut CollectSink::default()).await;
            if let Err(e) = &r {
                if e.kind == ErrorKind::Connect {
                    resets += 1;
                    s = session().await.unwrap();
                }
            }
            let n = i as i64 * 3 + 1;
            assert_eq!(
                one(&mut s, &format!("select {n}")).await,
                vec![vec![Value::Int(n)]],
                "round {i}: {:?}",
                r.map(|x| x.rows)
            );
        }
        eprintln!("cancel stress: {resets} resets in 40");
    }

    #[tokio::test]
    async fn wrong_password_says_so() {
        let Some((cfg, _)) = config() else { return };
        let Err(e) = MsSqlSession::connect(&cfg, Some("not-the-password")).await else {
            panic!("signed in with a wrong password")
        };
        assert_eq!(e.kind, ErrorKind::Connect);
        assert_eq!(e.code.as_deref(), Some("18456"));
        assert!(e.message.contains("Login failed"), "{}", e.message);
    }
}

#[cfg(test)]
mod tls_tests {
    //! Against the SQL Server TLS lab (`tools/mssql-tls-lab.sh`, on
    //! 127.0.0.1:51434): `OLV_TEST_MSSQL_TLS=mssql://sa:<pw>@localhost:51434/master`.
    //! Its certificate is for localhost only, signed by `target/tls-lab/ca.crt`.
    use super::*;
    use olv_core::{Engine, TlsSettings};
    use std::path::PathBuf;

    fn lab(file: &str) -> Option<String> {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tls-lab")
            .join(file);
        p.exists().then(|| p.to_string_lossy().into_owned())
    }

    fn from(
        var: &str,
        host: Option<&str>,
        mode: Option<TlsMode>,
        ca: Option<&str>,
    ) -> Option<(ConnectionConfig, String)> {
        let url = std::env::var(var).ok()?;
        let rest = url.strip_prefix("mssql://")?;
        let (auth, hostpart) = rest.rsplit_once('@')?;
        let (user, pass) = auth.split_once(':')?;
        let (hostport, db) = hostpart.split_once('/').unwrap_or((hostpart, "master"));
        let (h, port) = hostport.split_once(':')?;
        let mut c = ConnectionConfig::new("lab mssql", Engine::SqlServer);
        c.host = Some(host.unwrap_or(h).into());
        c.port = port.parse().ok();
        c.user = Some(user.into());
        c.database = Some(db.into());
        c.tls = mode.map(|mode| TlsSettings {
            mode,
            ca_file: ca.and_then(lab),
            ..Default::default()
        });
        Some((c, pass.to_owned()))
    }

    fn lab_config(host: &str, mode: TlsMode, ca: &str) -> Option<(ConnectionConfig, String)> {
        let found = from("OLV_TEST_MSSQL_TLS", Some(host), Some(mode), Some(ca));
        if found.is_none() {
            eprintln!("OLV_TEST_MSSQL_TLS not set; skipping");
        }
        found
    }

    async fn connect(c: &ConnectionConfig, pass: &str) -> Result<MsSqlSession, DriverError> {
        MsSqlSession::connect(c, Some(pass)).await
    }

    /// Whether this session's own link is encrypted, as the server sees it.
    async fn encrypted(s: &mut MsSqlSession) -> bool {
        let mut sink = crate::CollectSink::default();
        s.execute(
            "select encrypt_option from sys.dm_exec_connections where session_id = @@spid",
            &mut sink,
        )
        .await
        .unwrap();
        matches!(&sink.rows[0][0], Value::Text(t) if t == "TRUE")
    }

    #[tokio::test]
    async fn lab_verify_full_with_the_servers_ca() {
        let Some((c, pass)) = lab_config("localhost", TlsMode::VerifyFull, "ca.crt") else {
            return;
        };
        let mut s = connect(&c, &pass).await.unwrap();
        assert_eq!(s.transport(), Transport::Tls { verified: true });
        assert!(encrypted(&mut s).await);
    }

    /// Dialled by address, the certificate's name (localhost) does not
    /// match: Verify full refuses, Verify CA takes it, and a CA that did not
    /// sign it is refused by name.
    #[tokio::test]
    async fn lab_a_wrong_name_fails_full_but_passes_verify_ca() {
        let Some((c, pass)) = lab_config("127.0.0.1", TlsMode::VerifyFull, "ca.crt") else {
            return;
        };
        let e = connect(&c, &pass).await.err().expect("wrong name");
        assert!(
            e.message
                .contains("not issued for 127.0.0.1 (it is for localhost)"),
            "{}",
            e.message
        );
        let (c, pass) = lab_config("127.0.0.1", TlsMode::VerifyCa, "ca.crt").unwrap();
        let mut s = connect(&c, &pass).await.unwrap();
        assert_eq!(s.transport(), Transport::Tls { verified: true });
        assert!(encrypted(&mut s).await);
        let (c, pass) = lab_config("127.0.0.1", TlsMode::VerifyCa, "other-ca.crt").unwrap();
        let e = connect(&c, &pass).await.err().expect("other CA");
        assert!(e.message.contains("other-ca.crt"), "{}", e.message);
    }

    /// Through a tunnel: dial 127.0.0.1, check the real name.
    #[tokio::test]
    async fn lab_a_tunnel_checks_the_real_host_name() {
        let Some((mut c, pass)) = lab_config("127.0.0.1", TlsMode::VerifyFull, "ca.crt") else {
            return;
        };
        c.tls_name = Some("localhost".into());
        connect(&c, &pass).await.unwrap();
        c.tls_name = Some("db.example.com".into());
        let e = connect(&c, &pass).await.err().expect("wrong real name");
        assert!(e.message.contains("db.example.com"), "{}", e.message);
    }

    /// Off encrypts only the sign-in; Prefer and Require the whole link.
    #[tokio::test]
    async fn lab_off_prefer_and_require() {
        let Some((c, pass)) = lab_config("localhost", TlsMode::Off, "ca.crt") else {
            return;
        };
        let mut s = connect(&c, &pass).await.unwrap();
        assert_eq!(s.transport(), Transport::Plain);
        assert!(!encrypted(&mut s).await);
        for mode in [TlsMode::Prefer, TlsMode::Require] {
            let (c, pass) = lab_config("127.0.0.1", mode, "ca.crt").unwrap();
            let mut s = connect(&c, &pass).await.unwrap();
            assert_eq!(
                s.transport(),
                Transport::Tls { verified: false },
                "{mode:?}"
            );
            assert!(encrypted(&mut s).await, "{mode:?}");
        }
    }

    /// SQL Server's own certificate (made when none is set up) is X.509
    /// v1: taken when not checked, refused in words when checked.
    #[tokio::test]
    async fn its_own_old_certificate() {
        let Some((c, pass)) = from("OLV_TEST_MSSQL", None, Some(TlsMode::Require), None) else {
            eprintln!("OLV_TEST_MSSQL not set; skipping");
            return;
        };
        connect(&c, &pass).await.unwrap();
        let (c, pass) = from(
            "OLV_TEST_MSSQL",
            None,
            Some(TlsMode::VerifyCa),
            Some("ca.crt"),
        )
        .unwrap();
        let e = connect(&c, &pass)
            .await
            .err()
            .expect("v1 cannot be checked");
        assert!(e.message.contains("old X.509 v1"), "{}", e.message);
        // Saved before the Security row: on this PC, as it was.
        let (c, pass) = from("OLV_TEST_MSSQL", None, None, None).unwrap();
        let s = connect(&c, &pass).await.unwrap();
        assert_eq!(s.transport(), Transport::Tls { verified: false });
    }
}
