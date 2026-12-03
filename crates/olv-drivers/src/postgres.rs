//! PostgreSQL through `tokio-postgres`.
//!
//! Statements run over the simple query protocol, so any SQL works (DDL,
//! `BEGIN`, `SET`, …) and rows stream in as the server sends them. Column
//! types come from a cheap `prepare` of the same statement, when it parses.
//!
//! TLS is not wired yet (planned with the connection dialog); v0.1 connects
//! without TLS, which suits local databases and SSH tunnels.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use olv_core::ConnectionConfig;
use tokio::runtime::Handle;
use tokio_postgres::error::ErrorPosition;
use tokio_postgres::{AsyncMessage, Client, NoTls, SimpleQueryMessage};

use crate::types::*;

const BATCH: usize = 500;

pub struct PgSession {
    client: Client,
    notices: Arc<Mutex<Vec<String>>>,
    runtime: Handle,
}

impl PgSession {
    pub async fn connect(
        config: &ConnectionConfig,
        password: Option<&str>,
    ) -> Result<Self, DriverError> {
        let mut pg = tokio_postgres::Config::new();
        pg.host(config.host.as_deref().unwrap_or("localhost"))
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

        let (client, mut connection) = pg.connect(NoTls).await.map_err(|e| {
            let mut err = map_err(&e);
            err.kind = ErrorKind::Connect;
            err
        })?;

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
        };
        if config.is_read_only() {
            session
                .simple("SET default_transaction_read_only = on")
                .await?;
        }
        if let Some(sql) = &config.init_sql {
            session.simple(sql).await?;
        }
        Ok(session)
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
}

#[async_trait]
impl Session for PgSession {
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
                SimpleQueryMessage::CommandComplete(n) => {
                    if !produced_rows {
                        summary.rows_affected = Some(n);
                    }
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
        CancelHandle::new(move || {
            let token = token.clone();
            runtime.spawn(async move {
                let _ = token.cancel_query(NoTls).await;
            });
        })
    }

    async fn begin(&mut self) -> Result<(), DriverError> {
        self.simple("BEGIN").await
    }
    async fn commit(&mut self) -> Result<(), DriverError> {
        self.simple("COMMIT").await
    }
    async fn rollback(&mut self) -> Result<(), DriverError> {
        self.simple("ROLLBACK").await
    }

    async fn list_tables(&mut self) -> Result<Vec<TableRef>, DriverError> {
        let rows = self
            .client
            .query(
                "select table_schema, table_name, table_type from information_schema.tables \
                 where table_schema not in ('pg_catalog', 'information_schema') \
                 and table_schema not like 'pg_toast%' order by 1, 2",
                &[],
            )
            .await
            .map_err(|e| map_err(&e))?;
        Ok(rows
            .iter()
            .map(|r| TableRef {
                schema: Some(r.get::<_, String>(0)),
                name: r.get(1),
                kind: if r.get::<_, String>(2) == "VIEW" {
                    TableKind::View
                } else {
                    TableKind::Table
                },
            })
            .collect())
    }

    async fn list_columns(&mut self) -> Result<Vec<ColumnRef>, DriverError> {
        let rows = self
            .client
            .query(
                "select table_schema, table_name, column_name, data_type \
                 from information_schema.columns \
                 where table_schema not in ('pg_catalog', 'information_schema') \
                 and table_schema not like 'pg_toast%' \
                 order by table_schema, table_name, ordinal_position",
                &[],
            )
            .await
            .map_err(|e| map_err(&e))?;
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
        return DriverError::cancelled(); // query_canceled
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
}
