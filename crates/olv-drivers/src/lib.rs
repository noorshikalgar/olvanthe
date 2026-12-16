//! One interface for every database engine.
//!
//! A [`Session`] runs one statement at a time and streams its rows into a
//! [`ResultSink`] in batches, so the grid can show the first rows while the
//! rest are still arriving. Each running statement can be cancelled through a
//! [`CancelHandle`] from any thread.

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

/// `localhost`, `127.0.0.1`, `::1`: a server on this PC.
pub fn is_loopback(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    h.eq_ignore_ascii_case("localhost")
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Opens a session for a saved connection. Must be called inside a Tokio runtime.
pub async fn connect(
    config: &ConnectionConfig,
    secrets: &dyn SecretStore,
) -> Result<Box<dyn Session>, DriverError> {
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
