//! Data models, settings, the connection store and secrets.

mod connection;
mod secrets;
mod settings;
mod store;

pub use connection::{CommitMode, ConnectionConfig, Engine, Environment, SshAuth};
pub use secrets::{KeyringSecrets, MemorySecrets, SecretError, SecretStore};
pub use settings::{Settings, ThemeChoice};
pub use store::{config_dir, ConnectionStore, StoreError};
