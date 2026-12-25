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

    // The defaults below apply only to connections saved before the
    // connection form had its own switches: the form now saves each one,
    // all off unless the user turns them on. Nothing is forced by Prod.

    /// Prod opens read-only unless the connection says otherwise.
    pub fn default_read_only(self) -> bool {
        matches!(self, Environment::Prod)
    }

    /// Prod uses manual commit by default; Staging, like the rest, auto.
    pub fn default_commit_mode(self) -> CommitMode {
        match self {
            Environment::Prod => CommitMode::Manual,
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

/// `localhost`, `127.0.0.1`, `::1`: a server on this PC.
pub fn is_loopback(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    h.eq_ignore_ascii_case("localhost")
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// How a database connection uses TLS. The names follow PostgreSQL's
/// `sslmode`; MySQL's `ssl-mode` values map onto the same five.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TlsMode {
    /// Never encrypt.
    Off,
    /// Encrypt when the server offers TLS, without checking its certificate;
    /// plain when it offers none. Never plain after a failed handshake.
    #[default]
    Prefer,
    /// Always encrypt; do not check the certificate.
    Require,
    /// Encrypt and check the certificate is signed by a trusted CA.
    VerifyCa,
    /// Also check the certificate is for the host name we connect to.
    VerifyFull,
}

impl TlsMode {
    pub const ALL: [TlsMode; 5] = [
        TlsMode::Off,
        TlsMode::Prefer,
        TlsMode::Require,
        TlsMode::VerifyCa,
        TlsMode::VerifyFull,
    ];

    pub fn label(self) -> &'static str {
        match self {
            TlsMode::Off => "Off",
            TlsMode::Prefer => "Prefer",
            TlsMode::Require => "Require",
            TlsMode::VerifyCa => "Verify CA",
            TlsMode::VerifyFull => "Verify full",
        }
    }

    /// [`explain`](Self::explain), in `engine`'s own terms.
    pub fn explain_for(self, engine: Engine) -> &'static str {
        match (engine, self) {
            // SQL Server encrypts the sign-in whatever the setting.
            (Engine::SqlServer, TlsMode::Off) => {
                "Only the sign-in is encrypted, not the data. Only for servers on this PC or a \
                 trusted network."
            }
            (Engine::ClickHouse, TlsMode::Off) => {
                "Plain HTTP: the password and the data cross the network in clear text. Only \
                 for servers on this PC or a trusted network."
            }
            (Engine::ClickHouse, TlsMode::Prefer) => {
                "HTTPS without checking the certificate. On this PC plain HTTP too, whichever \
                 answers; elsewhere never plain."
            }
            _ => self.explain(),
        }
    }

    /// One line on what the mode does, for the dialog.
    pub fn explain(self) -> &'static str {
        match self {
            TlsMode::Off => "Not encrypted. Only for servers on this PC or a trusted network.",
            TlsMode::Prefer => {
                "Encrypted when the server offers it, else plain. The certificate is not checked."
            }
            TlsMode::Require => "Always encrypted. The certificate is not checked.",
            TlsMode::VerifyCa => "Encrypted, and the certificate must be signed by a trusted CA.",
            TlsMode::VerifyFull => {
                "Encrypted, signed by a trusted CA, and issued for this host name. Safest."
            }
        }
    }

    /// `sslmode=` (PostgreSQL) or `ssl-mode=` / `sslmode=` (MySQL) values.
    pub fn parse(value: &str) -> Option<TlsMode> {
        Some(
            match value.trim().to_ascii_lowercase().replace('_', "-").as_str() {
                "disable" | "disabled" | "off" | "false" | "0" => TlsMode::Off,
                "allow" | "prefer" | "preferred" => TlsMode::Prefer,
                "require" | "required" | "true" | "1" => TlsMode::Require,
                "verify-ca" => TlsMode::VerifyCa,
                "verify-full" | "verify-identity" => TlsMode::VerifyFull,
                _ => return None,
            },
        )
    }

    /// The certificate is checked against a CA.
    pub fn checks_ca(self) -> bool {
        matches!(self, TlsMode::VerifyCa | TlsMode::VerifyFull)
    }
}

/// A secret held in memory for a moment (never saved): its Debug text says
/// nothing.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Hidden(pub String);

impl std::fmt::Debug for Hidden {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<hidden>")
    }
}

/// Where the keychain keeps a connection's client-key passphrase: next to
/// its password, under an id made from the connection's.
pub fn key_passphrase_id(id: Uuid) -> Uuid {
    Uuid::from_u128(id.as_u128() ^ 0x6b65_7970_6173_7370_6872_6173_6521_0001)
}

/// TLS settings of a database connection. File paths only: a key's
/// passphrase lives in the keychain and is filled in for a connect only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TlsSettings {
    #[serde(default)]
    pub mode: TlsMode,
    /// The CA that signed the server's certificate (PEM). Empty: the CAs
    /// this PC trusts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<String>,
    /// A client certificate (PEM), for servers that ask for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_file: Option<String>,
    /// The client certificate's private key (PEM; PKCS#8 when it has a
    /// passphrase).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_file: Option<String>,
    /// The key's passphrase, from the keychain for this connect. Never saved.
    #[serde(skip)]
    pub key_passphrase: Option<Hidden>,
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
    /// Dangerous statements ask for the connection's name to be typed.
    /// Overrides the environment's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm_by_name: Option<bool>,
    /// SQL run right after connecting, e.g. `SET search_path = app`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init_sql: Option<String>,
    /// For SSH hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_auth: Option<SshAuth>,
    /// Reach the server through this saved SSH host (databases and SSH
    /// hosts alike; an SSH host's own `via` makes a jump chain).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<Uuid>,
    /// For PostgreSQL and MySQL. Missing: [`TlsMode::Prefer`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<TlsSettings>,
    /// Never saved. Set on the copy pointed at an SSH tunnel's local port:
    /// the server's real host name, which TLS checks the certificate for.
    #[serde(skip)]
    pub tls_name: Option<String>,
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
            confirm_by_name: None,
            init_sql: None,
            ssh_auth: None,
            via: None,
            tls: None,
            tls_name: None,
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

    /// The TLS settings in force. None saved: [`TlsMode::Prefer`]; for SQL
    /// Server and ClickHouse what they did before they had a Security row
    /// (the certificate checked unless the server is on this PC).
    pub fn tls(&self) -> TlsSettings {
        self.tls.clone().unwrap_or_else(|| TlsSettings {
            mode: match self.engine {
                Engine::SqlServer if is_loopback(self.host.as_deref().unwrap_or("localhost")) => {
                    TlsMode::Require
                }
                Engine::SqlServer => TlsMode::VerifyFull,
                // ClickHouse: HTTP or HTTPS on this PC, checked HTTPS off it.
                Engine::ClickHouse if !is_loopback(self.host.as_deref().unwrap_or("localhost")) => {
                    TlsMode::VerifyFull
                }
                _ => TlsMode::Prefer,
            },
            ..Default::default()
        })
    }

    /// The name the server's certificate must carry.
    pub fn tls_server_name(&self) -> String {
        self.tls_name
            .clone()
            .or_else(|| self.host.clone())
            .unwrap_or_else(|| "localhost".into())
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
            .unwrap_or_else(|| self.environment.default_read_only())
    }

    /// Dangerous statements ask for the name to be typed, not just a yes.
    pub fn confirms_by_name(&self) -> bool {
        self.confirm_by_name
            .unwrap_or_else(|| self.environment.requires_typed_confirmation())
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
    fn staging_is_auto_commit_and_switches_win() {
        let mut c = ConnectionConfig::new("stage", Engine::Postgres);
        c.environment = Environment::Staging;
        assert_eq!(c.commit_mode(), CommitMode::Auto);
        assert!(!c.is_read_only());
        assert!(!c.confirms_by_name());
        // A Prod connection saved by the form with every switch off.
        c.environment = Environment::Prod;
        c.read_only = Some(false);
        c.commit_mode = Some(CommitMode::Auto);
        c.confirm_by_name = Some(false);
        assert!(!c.is_read_only());
        assert_eq!(c.commit_mode(), CommitMode::Auto);
        assert!(!c.confirms_by_name());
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

/// The longest jump chain followed (OpenSSH has no limit; a longer one is
/// almost surely a mistake, and each hop adds a round trip).
pub const MAX_HOPS: usize = 8;

/// The SSH hosts `start` goes through, outermost first: a database (or an
/// SSH host) with `via = C`, where C goes via B and B via A, gives
/// `[A, B, C]`. Empty when it connects directly. Refuses a deleted host, a
/// hop that is not an SSH host, a loop, and chains past [`MAX_HOPS`].
pub fn ssh_route(
    all: &[ConnectionConfig],
    start: &ConnectionConfig,
) -> Result<Vec<ConnectionConfig>, String> {
    let mut route: Vec<ConnectionConfig> = Vec::new();
    let mut from = start;
    while let Some(id) = from.via {
        let Some(hop) = all.iter().find(|c| c.id == id) else {
            return Err(format!(
                "{}: its SSH host was deleted. Edit it to pick another.",
                from.name
            ));
        };
        if hop.engine != Engine::Ssh {
            return Err(format!("{}: {} is not an SSH host.", from.name, hop.name));
        }
        if hop.id == start.id || route.iter().any(|r| r.id == hop.id) {
            let mut names: Vec<&str> = std::iter::once(start.name.as_str())
                .chain(route.iter().map(|r| r.name.as_str()))
                .collect();
            names.push(&hop.name);
            return Err(format!(
                "The SSH hosts go round in a circle: {}. Edit one of them.",
                names.join(" → ")
            ));
        }
        route.push(hop.clone());
        if route.len() > MAX_HOPS {
            return Err(format!(
                "{} goes through more than {MAX_HOPS} SSH hosts.",
                start.name
            ));
        }
        from = hop;
    }
    route.reverse();
    Ok(route)
}

#[cfg(test)]
mod route_tests {
    use super::*;

    fn host(name: &str, via: Option<&ConnectionConfig>) -> ConnectionConfig {
        let mut c = ConnectionConfig::ssh(name, format!("{name}.lan"), "me");
        c.via = via.map(|v| v.id);
        c
    }

    #[test]
    fn routes_run_outermost_first() {
        let a = host("bastion", None);
        let b = host("app-1", Some(&a));
        let mut db = ConnectionConfig::new("orders", Engine::Postgres);
        db.via = Some(b.id);
        let all = vec![a.clone(), b.clone(), db.clone()];
        let names = |r: Vec<ConnectionConfig>| r.into_iter().map(|c| c.name).collect::<Vec<_>>();
        assert_eq!(names(ssh_route(&all, &db).unwrap()), ["bastion", "app-1"]);
        assert_eq!(names(ssh_route(&all, &b).unwrap()), ["bastion"]);
        assert!(ssh_route(&all, &a).unwrap().is_empty(), "direct");
    }

    #[test]
    fn loops_missing_hosts_and_non_ssh_hops_are_refused() {
        let mut a = host("a", None);
        let b = host("b", Some(&a));
        a.via = Some(b.id);
        let all = vec![a.clone(), b.clone()];
        let e = ssh_route(&all, &a).unwrap_err();
        assert!(e.contains("circle: a → b → a"), "{e}");

        let mut lone = host("lone", None);
        lone.via = Some(Uuid::new_v4());
        assert!(ssh_route(&[lone.clone()], &lone)
            .unwrap_err()
            .contains("was deleted"));

        let pg = ConnectionConfig::new("pg", Engine::Postgres);
        let mut x = host("x", None);
        x.via = Some(pg.id);
        assert!(ssh_route(&[pg, x.clone()], &x)
            .unwrap_err()
            .contains("is not an SSH host"));

        let mut me = host("me", None);
        me.via = Some(me.id);
        assert!(ssh_route(&[me.clone()], &me)
            .unwrap_err()
            .contains("circle"));
    }

    #[test]
    fn long_chains_stop() {
        let mut all: Vec<ConnectionConfig> = vec![host("h0", None)];
        for i in 1..=MAX_HOPS + 1 {
            let prev = all.last().unwrap().clone();
            all.push(host(&format!("h{i}"), Some(&prev)));
        }
        let last = all.last().unwrap().clone();
        assert!(ssh_route(&all, &last).unwrap_err().contains("more than 8"));
        let ok = all[MAX_HOPS].clone();
        assert_eq!(ssh_route(&all, &ok).unwrap().len(), MAX_HOPS);
    }
}

#[cfg(test)]
mod tls_tests {
    use super::*;

    #[test]
    fn url_words_map_to_modes() {
        assert_eq!(TlsMode::parse("disable"), Some(TlsMode::Off));
        assert_eq!(TlsMode::parse("PREFERRED"), Some(TlsMode::Prefer));
        assert_eq!(TlsMode::parse("require"), Some(TlsMode::Require));
        assert_eq!(TlsMode::parse("VERIFY_CA"), Some(TlsMode::VerifyCa));
        assert_eq!(TlsMode::parse("verify-full"), Some(TlsMode::VerifyFull));
        assert_eq!(TlsMode::parse("VERIFY_IDENTITY"), Some(TlsMode::VerifyFull));
        assert_eq!(TlsMode::parse("sometimes"), None);
    }

    #[test]
    fn tls_round_trips_and_old_files_prefer() {
        let mut c = ConnectionConfig::new("neon", Engine::Postgres);
        c.host = Some("ep-x.neon.tech".into());
        assert_eq!(c.tls().mode, TlsMode::Prefer, "nothing saved: prefer");
        c.tls = Some(TlsSettings {
            mode: TlsMode::VerifyFull,
            ca_file: Some("C:/certs/ca.pem".into()),
            ..Default::default()
        });
        c.tls_name = Some("never-saved".into());
        let text = toml::to_string(&c).unwrap();
        assert!(text.contains("mode = \"verify-full\""), "{text}");
        assert!(!text.contains("never-saved"), "{text}");
        let back: ConnectionConfig = toml::from_str(&text).unwrap();
        assert_eq!(back.tls, c.tls);
        assert_eq!(back.tls_name, None);
        assert_eq!(back.tls_server_name(), "ep-x.neon.tech");
    }

    /// SQL Server and ClickHouse saved before their Security row keep what
    /// they did then: checked off this PC, relaxed on it.
    #[test]
    fn old_sql_server_and_clickhouse_keep_their_checks() {
        for (engine, local) in [
            (Engine::SqlServer, TlsMode::Require),
            (Engine::ClickHouse, TlsMode::Prefer),
        ] {
            let mut c = ConnectionConfig::new("old", engine);
            for h in ["localhost", "127.0.0.1", "[::1]"] {
                c.host = Some(h.into());
                assert_eq!(c.tls().mode, local, "{engine:?} on {h}");
            }
            c.host = Some("db.corp".into());
            assert_eq!(c.tls().mode, TlsMode::VerifyFull, "{engine:?} off this PC");
        }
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
