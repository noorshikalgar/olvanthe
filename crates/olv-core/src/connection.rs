use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Database engine or SSH host a connection points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    Postgres,
    Sqlite,
    Mysql,
    SqlServer,
    ClickHouse,
    Databricks,
    MongoDb,
    Ssh,
}

impl Engine {
    /// Two-letter badge shown in the connection tree.
    pub fn badge(self) -> &'static str {
        match self {
            Engine::Postgres => "PG",
            Engine::Sqlite => "SQ",
            Engine::Mysql => "MY",
            Engine::SqlServer => "MS",
            Engine::ClickHouse => "CH",
            Engine::Databricks => "DB",
            Engine::MongoDb => "MG",
            Engine::Ssh => ">_",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Engine::Postgres => "PostgreSQL",
            Engine::Sqlite => "SQLite",
            Engine::Mysql => "MySQL / MariaDB",
            Engine::SqlServer => "SQL Server",
            Engine::ClickHouse => "ClickHouse",
            Engine::Databricks => "Databricks SQL",
            Engine::MongoDb => "MongoDB",
            Engine::Ssh => "SSH host",
        }
    }

    /// Whether statements can wait in a transaction (manual commit).
    /// ClickHouse saves each statement as it runs.
    pub fn has_transactions(self) -> bool {
        !matches!(self, Engine::ClickHouse | Engine::Ssh)
    }

    pub fn default_port(self) -> Option<u16> {
        match self {
            Engine::Postgres => Some(5432),
            Engine::Mysql => Some(3306),
            Engine::SqlServer => Some(1433),
            Engine::ClickHouse => Some(8123),
            Engine::Databricks => Some(443),
            Engine::MongoDb => Some(27017),
            Engine::Ssh => Some(22),
            Engine::Sqlite => None,
        }
    }
}

/// Environment tag. It sets colours and the safety defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Environment {
    #[default]
    Local,
    Dev,
    Staging,
    Prod,
}

impl Environment {
    pub fn label(self) -> &'static str {
        match self {
            Environment::Local => "Local",
            Environment::Dev => "Dev",
            Environment::Staging => "Staging",
            Environment::Prod => "Prod",
        }
    }

    /// Prod opens read-only unless the connection says otherwise.
    pub fn default_read_only(self) -> bool {
        matches!(self, Environment::Prod)
    }

    /// Staging and Prod use manual commit by default.
    pub fn default_commit_mode(self) -> CommitMode {
        match self {
            Environment::Staging | Environment::Prod => CommitMode::Manual,
            _ => CommitMode::Auto,
        }
    }

    /// On Prod the danger guard asks you to type the connection name.
    pub fn requires_typed_confirmation(self) -> bool {
        matches!(self, Environment::Prod)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommitMode {
    Auto,
    Manual,
}

/// How an SSH host signs in. A password, when used, is in the keychain.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", tag = "method")]
pub enum SshAuth {
    #[default]
    Password,
    /// A private key file. Its passphrase, if any, is in the keychain.
    Key { path: String },
    /// Keys loaded in the running SSH agent.
    Agent,
}

/// A saved connection profile. It never holds a secret: passwords live in
/// the OS keychain under the connection's id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConnectionConfig {
    pub id: Uuid,
    pub name: String,
    pub engine: Engine,
    #[serde(default)]
    pub environment: Environment,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// File path, for SQLite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Overrides the environment's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    /// Overrides the environment's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_mode: Option<CommitMode>,
    /// SQL run right after connecting, e.g. `SET search_path = app`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init_sql: Option<String>,
    /// For SSH hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_auth: Option<SshAuth>,
    /// For databases: reach the server through this saved SSH host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<Uuid>,
}

impl ConnectionConfig {
    pub fn new(name: impl Into<String>, engine: Engine) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            engine,
            environment: Environment::default(),
            folder: None,
            host: None,
            port: engine.default_port(),
            database: None,
            user: None,
            path: None,
            read_only: None,
            commit_mode: None,
            init_sql: None,
            ssh_auth: None,
            via: None,
        }
    }

    pub fn ssh(name: impl Into<String>, host: impl Into<String>, user: impl Into<String>) -> Self {
        let mut c = Self::new(name, Engine::Ssh);
        c.host = Some(host.into());
        c.user = Some(user.into());
        c.ssh_auth = Some(SshAuth::Password);
        c
    }

    pub fn sqlite(name: impl Into<String>, path: impl Into<String>) -> Self {
        let mut c = Self::new(name, Engine::Sqlite);
        c.path = Some(path.into());
        c
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
            .unwrap_or_else(|| self.environment.default_read_only())
    }

    /// Manual commit needs transactions; engines without them stay on auto.
    pub fn commit_mode(&self) -> CommitMode {
        if !self.engine.has_transactions() {
            return CommitMode::Auto;
        }
        self.commit_mode
            .unwrap_or_else(|| self.environment.default_commit_mode())
    }

    /// `user@host:port/db` (or the file path), never with a password.
    pub fn display_target(&self) -> String {
        if let Some(path) = &self.path {
            return path.clone();
        }
        let mut s = String::new();
        if let Some(u) = &self.user {
            s.push_str(u);
            s.push('@');
        }
        s.push_str(self.host.as_deref().unwrap_or("localhost"));
        if let Some(p) = self.port {
            s.push_str(&format!(":{p}"));
        }
        if let Some(db) = &self.database {
            s.push('/');
            s.push_str(db);
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prod_defaults_are_safe() {
        let mut c = ConnectionConfig::new("prod-orders", Engine::Postgres);
        c.environment = Environment::Prod;
        assert!(c.is_read_only());
        assert_eq!(c.commit_mode(), CommitMode::Manual);
        c.read_only = Some(false);
        assert!(!c.is_read_only());
    }

    #[test]
    fn no_transactions_means_auto_commit_even_on_prod() {
        let mut c = ConnectionConfig::new("events", Engine::ClickHouse);
        c.environment = Environment::Prod;
        c.commit_mode = Some(CommitMode::Manual);
        assert_eq!(c.commit_mode(), CommitMode::Auto);
        assert!(c.is_read_only(), "still read-only");
    }

    #[test]
    fn local_defaults_are_relaxed() {
        let c = ConnectionConfig::sqlite("app", "app.sqlite");
        assert!(!c.is_read_only());
        assert_eq!(c.commit_mode(), CommitMode::Auto);
        assert_eq!(c.display_target(), "app.sqlite");
    }

    #[test]
    fn display_target_has_no_secret() {
        let mut c = ConnectionConfig::new("pg", Engine::Postgres);
        c.user = Some("app_rw".into());
        c.host = Some("db-1.internal".into());
        c.database = Some("orders".into());
        assert_eq!(c.display_target(), "app_rw@db-1.internal:5432/orders");
    }
}

#[cfg(test)]
mod ssh_tests {
    use super::*;

    #[test]
    fn ssh_hosts_round_trip_through_toml() {
        let mut c = ConnectionConfig::ssh("bastion-1", "10.0.4.12", "deploy");
        c.ssh_auth = Some(SshAuth::Key {
            path: "~/.ssh/id_ed25519".into(),
        });
        let mut db = ConnectionConfig::new("prod-orders", Engine::Postgres);
        db.via = Some(c.id);
        let text = toml::to_string(&c).unwrap();
        assert!(text.contains("method = \"key\""), "{text}");
        let back: ConnectionConfig = toml::from_str(&text).unwrap();
        assert_eq!(back, c);
        assert_eq!(back.port, Some(22));
        let back_db: ConnectionConfig = toml::from_str(&toml::to_string(&db).unwrap()).unwrap();
        assert_eq!(back_db.via, Some(c.id));
    }

    #[test]
    fn old_files_without_ssh_fields_still_load() {
        let text = "id = \"6f1c9a3e-1b2d-4c5e-8f9a-0b1c2d3e4f5a\"\nname = \"x\"\nengine = \"sqlite\"\npath = \"a.db\"\n";
        let c: ConnectionConfig = toml::from_str(text).unwrap();
        assert_eq!(c.ssh_auth, None);
        assert_eq!(c.via, None);
    }
}
