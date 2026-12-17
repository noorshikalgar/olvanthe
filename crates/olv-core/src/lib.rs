//! Data models, settings, the connection store and secrets.

mod connection;
pub mod history;
mod secrets;
mod session;
mod settings;
mod store;
mod tunnel;
mod workspaces;

pub use connection::{
    is_loopback, key_passphrase_id, ssh_route, CommitMode, ConnectionConfig, Engine, Environment,
    Hidden, SshAuth, TlsMode, TlsSettings, MAX_HOPS,
};
pub use history::{History, HistoryEntry};
pub use secrets::{KeyringSecrets, MemorySecrets, SecretError, SecretStore};
pub use session::{SavedTab, SessionState};
pub use settings::{LayoutStyle, Settings, ThemeChoice, DEFAULT_PAGE_ROWS, PAGE_ROW_CHOICES};
pub use store::{config_dir, ConnectionStore, StoreError};
pub use tunnel::TunnelConfig;
pub use workspaces::{WorkspaceEntry, WorkspaceError, Workspaces, DEFAULT_WORKSPACE};
