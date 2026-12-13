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

use crate::types::*;

const BATCH: usize = 500;
/// Character set id 63 marks binary data (BLOB, BINARY, VARBINARY).
const BINARY_CHARSET: u16 = 63;

pub struct MySqlSession {
    conn: Conn,
    /// Kept to open the side connection that cancels a running query.
    opts: Opts,
    runtime: Handle,
}

impl MySqlSession {
    pub async fn connect(
        config: &ConnectionConfig,
        password: Option<&str>,
    ) -> Result<Self, DriverError> {
        let opts: Opts = OptsBuilder::default()
            .ip_or_hostname(config.host.as_deref().unwrap_or("localhost"))
            .tcp_port(config.port.unwrap_or(3306))
            .user(config.user.clone())
            .pass(password.map(str::to_owned))
            .db_name(config.database.clone())
            .prefer_socket(false)
            .wait_timeout(None)
            .into();
        let conn = tokio::time::timeout(Duration::from_secs(10), Conn::new(opts.clone()))
            .await
            .map_err(|_| DriverError::connect("Timed out connecting to the server (10 s)"))?
            .map_err(|e| {
                let mut err = map_err(&e);
                err.kind = ErrorKind::Connect;
                err
            })?;
        let mut session = Self {
            conn,
            opts,
            runtime: Handle::current(),
        };
        if config.is_read_only() {
            // Enforced by the server, not just the UI (MySQL 5.6.5+, MariaDB 10.0+).
            session.simple("SET SESSION TRANSACTION READ ONLY").await?;
        }
        if let Some(sql) = &config.init_sql {
            session.simple(sql).await?;
        }
        Ok(session)
    }

    async fn simple(&mut self, sql: &str) -> Result<(), DriverError> {
        self.conn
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
            .conn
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
            .conn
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
            .conn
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
        let (opts, id) = (self.opts.clone(), self.conn.id());
        let mut summary = Summary::default();

        let mut result = self
            .conn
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
            let _ = self.conn.query_drop("DO 1").await;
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
        let (opts, id, runtime) = (self.opts.clone(), self.conn.id(), self.runtime.clone());
        CancelHandle::new(move || {
            runtime.spawn(kill_query(opts.clone(), id));
        })
    }

    async fn begin(&mut self) -> Result<(), DriverError> {
        self.simple("START TRANSACTION").await
    }
    async fn commit(&mut self) -> Result<(), DriverError> {
        self.simple("COMMIT").await
    }
    async fn rollback(&mut self) -> Result<(), DriverError> {
        self.simple("ROLLBACK").await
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

    async fn describe_table(&mut self, table: &TableRef) -> Result<TableDetail, DriverError> {
        let schema = match &table.schema {
            Some(s) => s.clone(),
            None => self.cell("select database()").await?.unwrap_or_default(),
        };
        let key = (schema.clone(), table.name.clone());
        let mut detail = TableDetail::default();

        for r in self
            .bound(
                "select column_name, column_type, is_nullable, column_default, column_key \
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
            });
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

/// MySQL cancels from a second connection: `KILL QUERY <id>`.
async fn kill_query(opts: Opts, id: u32) {
    if let Ok(mut side) = Conn::new(opts).await {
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

    #[tokio::test]
    async fn mariadb_describes_a_table() {
        if let Some((cfg, pass)) = config("OLV_TEST_MARIADB") {
            let mut s = MySqlSession::connect(&cfg, pass.as_deref()).await.unwrap();
            crate::describe_check::check(&mut s, None).await;
        }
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
}
