//! One interface for every database engine.
//!
//! A [`Session`] runs one statement at a time and streams its rows into a
//! [`ResultSink`] in batches, so the grid can show the first rows while the
//! rest are still arriving. Each running statement can be cancelled through a
//! [`CancelHandle`] from any thread.

#[cfg(test)]
mod pentest_util {
    /// What Run does on a read-only connection (workspace.rs): split the
    /// script, refuse all of it if any statement is not a read, else send
    /// each. `None` = refused before anything reached the server.
    pub(crate) fn app_would_send(script: &str) -> Option<Vec<String>> {
        let stmts: Vec<String> = olv_sql::split(script).iter().map(|s| s.text(script).to_owned()).collect();
        if stmts.iter().any(|s| !olv_sql::is_read_only(s)) {
            None
        } else {
            Some(stmts)
        }
    }
}
#[cfg(test)]
mod ddl_check;
#[cfg(test)]
mod describe_check;
#[cfg(test)]
mod preview_check;
mod types;

#[cfg(feature = "clickhouse")]
pub mod clickhouse;
#[cfg(feature = "mssql")]
pub mod mssql;
#[cfg(feature = "mysql")]
pub mod mysql;
#[cfg(feature = "postgres")]
pub mod postgres;
#[cfg(feature = "sqlite")]
pub mod sqlite;
#[cfg(feature = "tls")]
mod tls;

pub use types::*;

use olv_core::{ConnectionConfig, Engine, SecretStore};

pub use olv_core::is_loopback;

/// Opens a session for a saved connection. Must be called inside a Tokio runtime.
pub async fn connect(
    config: &ConnectionConfig,
    secrets: &dyn SecretStore,
) -> Result<Box<dyn Session>, DriverError> {
    let mut with_key = None;
    if config.tls.as_ref().is_some_and(|t| t.key_file.is_some()) {
        // A client key's passphrase, for this connect only.
        let passphrase = secrets
            .get(olv_core::key_passphrase_id(config.id))
            .map_err(|e| DriverError::connect(e.to_string()))?;
        if let Some(p) = passphrase {
            let mut c = config.clone();
            if let Some(t) = c.tls.as_mut() {
                t.key_passphrase = Some(olv_core::Hidden(p));
            }
            with_key = Some(c);
        }
    }
    let config = with_key.as_ref().unwrap_or(config);
    let session: Box<dyn Session> = match config.engine {
        #[cfg(feature = "sqlite")]
        Engine::Sqlite => Box::new(sqlite::SqliteSession::open(config).await?),
        #[cfg(feature = "postgres")]
        Engine::Postgres => {
            let password = secrets
                .get(config.id)
                .map_err(|e| DriverError::connect(e.to_string()))?;
            Box::new(postgres::PgSession::connect(config, password.as_deref()).await?)
        }
        #[cfg(feature = "mysql")]
        Engine::Mysql => {
            let password = secrets
                .get(config.id)
                .map_err(|e| DriverError::connect(e.to_string()))?;
            Box::new(mysql::MySqlSession::connect(config, password.as_deref()).await?)
        }
        #[cfg(feature = "mssql")]
        Engine::SqlServer => {
            let password = secrets
                .get(config.id)
                .map_err(|e| DriverError::connect(e.to_string()))?;
            Box::new(mssql::MsSqlSession::connect(config, password.as_deref()).await?)
        }
        #[cfg(feature = "clickhouse")]
        Engine::ClickHouse => {
            let password = secrets
                .get(config.id)
                .map_err(|e| DriverError::connect(e.to_string()))?;
            Box::new(clickhouse::ChSession::connect(config, password.as_deref()).await?)
        }
        other => {
            let _ = secrets;
            return Err(DriverError::connect(format!(
                "{} is not supported yet (planned for a later milestone)",
                other.label()
            )));
        }
    };
    Ok(session)
}
