//! "Open in terminal": the engine's own command-line client, already
//! signed in. Credentials go through environment variables, never the
//! command line, so they do not show up in process lists or shell history.

use std::path::{Path, PathBuf};

use olv_core::{ConnectionConfig, Engine, TlsMode};
use olv_term::SpawnOptions;

#[derive(Debug, PartialEq, Eq)]
pub enum CliError {
    /// The client program is not on PATH.
    Missing {
        tool: &'static str,
        hint: &'static str,
    },
    NotSupported(Engine),
    /// The client cannot hold a read-only connection to read-only.
    ReadOnlyNotEnforced(&'static str),
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CliError::Missing { tool, hint } => {
                write!(f, "{tool} is not installed or not on PATH. {hint}")
            }
            CliError::ReadOnlyNotEnforced(tool) => write!(
                f,
                "This connection is read-only, and {tool} cannot be kept to reading. \
                 Use a SQL tab (it checks each statement), or a login that can only read."
            ),
            CliError::NotSupported(e) => write!(
                f,
                "Open in terminal is not available for {} yet.",
                e.label()
            ),
        }
    }
}

/// The command-line client a connection opens in a terminal, if it has one.
pub fn client_name(engine: Engine) -> Option<&'static str> {
    match engine {
        Engine::Postgres => Some("psql"),
        Engine::Mysql => Some("mysql"),
        Engine::SqlServer => Some("sqlcmd"),
        Engine::Sqlite => Some("sqlite3"),
        _ => None,
    }
}

/// The terminal command for a connection. `find` looks a program up on PATH
/// (tests pass their own).
pub fn command_for(
    config: &ConnectionConfig,
    password: Option<&str>,
    find: impl Fn(&str) -> Option<PathBuf>,
) -> Result<(String, SpawnOptions), CliError> {
    match config.engine {
        Engine::Postgres => {
            let psql = find("psql").ok_or(CliError::Missing {
                tool: "psql",
                hint: "Install the PostgreSQL command-line tools, e.g. `winget install PostgreSQL.PostgreSQL`, then restart Olvanthe.",
            })?;
            let mut opts = SpawnOptions::new(psql.to_string_lossy(), Vec::new());
            let env = &mut opts.env;
            env.insert(
                "PGHOST".into(),
                config.host.clone().unwrap_or_else(|| "localhost".into()),
            );
            // Through a tunnel: dial the local port, check the certificate
            // for the server's own name.
            if let Some(name) = &config.tls_name {
                env.insert("PGHOSTADDR".into(), env["PGHOST"].clone());
                env.insert("PGHOST".into(), name.clone());
            }
            let tls = config.tls();
            env.insert("PGSSLMODE".into(), pg_sslmode(tls.mode).into());
            if tls.mode.checks_ca() {
                // `system`: the CAs this PC trusts (psql 16 and newer).
                let ca = tls.ca_file.clone().unwrap_or_else(|| "system".into());
                env.insert("PGSSLROOTCERT".into(), ca);
            }
            if let (Some(cert), Some(key)) = (&tls.cert_file, &tls.key_file) {
                env.insert("PGSSLCERT".into(), cert.clone());
                env.insert("PGSSLKEY".into(), key.clone());
            }
            env.insert("PGPORT".into(), config.port.unwrap_or(5432).to_string());
            if let Some(u) = &config.user {
                env.insert("PGUSER".into(), u.clone());
            }
            if let Some(db) = &config.database {
                env.insert("PGDATABASE".into(), db.clone());
            }
            if let Some(p) = password {
                env.insert("PGPASSWORD".into(), p.to_owned());
            }
            env.insert("PGAPPNAME".into(), "olvanthe-psql".into());
            if config.is_read_only() {
                env.insert(
                    "PGOPTIONS".into(),
                    "-c default_transaction_read_only=on".into(),
                );
            }
            Ok((format!("{} · psql", config.name), opts))
        }
        Engine::Sqlite => {
            let sqlite = find("sqlite3").ok_or(CliError::Missing {
                tool: "sqlite3",
                hint: "Install it with `winget install SQLite.SQLite`, then restart Olvanthe.",
            })?;
            let mut args = Vec::new();
            if config.is_read_only() {
                args.push("-readonly".to_owned());
            }
            args.push(config.path.clone().unwrap_or_default());
            Ok((
                format!("{} · sqlite3", config.name),
                SpawnOptions::new(sqlite.to_string_lossy(), args),
            ))
        }
        Engine::Mysql => {
            // MariaDB ships the same client as `mariadb`.
            let mysql = find("mysql").or_else(|| find("mariadb")).ok_or(CliError::Missing {
                tool: "mysql",
                hint: "Install the MySQL or MariaDB client, e.g. `winget install Oracle.MySQL`, then restart Olvanthe.",
            })?;
            let mut args = vec![
                format!("--host={}", config.host.as_deref().unwrap_or("localhost")),
                format!("--port={}", config.port.unwrap_or(3306)),
                "--protocol=TCP".to_owned(),
            ];
            if let Some(u) = &config.user {
                args.push(format!("--user={u}"));
            }
            if config.is_read_only() {
                args.push("--init-command=SET SESSION TRANSACTION READ ONLY".to_owned());
            }
            if let Some(db) = &config.database {
                args.push(format!("--database={db}"));
            }
            let mariadb = mysql
                .file_stem()
                .is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case("mariadb"));
            args.extend(mysql_tls_args(config, mariadb));
            let mut opts = SpawnOptions::new(mysql.to_string_lossy(), args);
            // The password never goes on the command line, where other
            // users could read it in the process list.
            if let Some(p) = password {
                opts.env.insert("MYSQL_PWD".into(), p.to_owned());
            }
            Ok((format!("{} · mysql", config.name), opts))
        }
        Engine::SqlServer => {
            // SQL Server has no read-only session for sqlcmd to ask for.
            if config.is_read_only() {
                return Err(CliError::ReadOnlyNotEnforced("sqlcmd"));
            }
            let sqlcmd = find("sqlcmd").ok_or(CliError::Missing {
                tool: "sqlcmd",
                hint: "Install it with `winget install sqlcmd`, then restart Olvanthe.",
            })?;
            let host = config.host.as_deref().unwrap_or("localhost");
            let mut args = vec![
                "-S".to_owned(),
                format!("tcp:{host},{}", config.port.unwrap_or(1433)),
            ];
            if let Some(u) = &config.user {
                args.extend(["-U".to_owned(), u.clone()]);
            }
            if let Some(db) = &config.database {
                args.extend(["-d".to_owned(), db.clone()]);
            }
            args.extend(sqlcmd_tls_args(config));
            let mut opts = SpawnOptions::new(sqlcmd.to_string_lossy(), args);
            if let Some(p) = password {
                opts.env.insert("SQLCMDPASSWORD".into(), p.to_owned());
            }
            Ok((format!("{} · sqlcmd", config.name), opts))
        }
        other => Err(CliError::NotSupported(other)),
    }
}

/// Finds a program on PATH, trying Windows' executable extensions.
pub fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT".into())
            .split(';')
            .map(|e| e.to_ascii_lowercase())
            .collect()
    } else {
        vec![String::new()]
    };
    std::env::split_paths(&path).find_map(|dir| {
        exts.iter()
            .map(|e| dir.join(format!("{name}{e}")))
            .find(|p| is_file(p))
    })
}

fn is_file(p: &Path) -> bool {
    p.is_file()
}

/// libpq's name for a mode.
/// The Security setting as mysql / mariadb client flags. The two clients
/// spell it differently: MySQL has `--ssl-mode`, MariaDB `--ssl` plus
/// `--ssl-verify-server-cert` (and checks by default since 11.4). Through a
/// tunnel the MySQL client dials 127.0.0.1 and has no way to check the real
/// name, so Verify full becomes Verify CA there (the CA is still checked).
/// MariaDB's client has no CA-only check: both verify modes check the CA
/// and the name there, stricter rather than silently weaker.
fn sqlcmd_tls_args(config: &ConnectionConfig) -> Vec<String> {
    let tls = config.tls();
    let mut args = match tls.mode {
        // Optional: only the sign-in is encrypted, as in the SQL tabs.
        TlsMode::Off => vec!["-No", "-C"],
        TlsMode::Prefer | TlsMode::Require => vec!["-Nm", "-C"],
        // sqlcmd takes no CA file and has no CA-only check: both check the
        // CA (this PC's) and the name, stricter rather than weaker.
        TlsMode::VerifyCa | TlsMode::VerifyFull => vec!["-Nm"],
    }
    .into_iter()
    .map(str::to_owned)
    .collect::<Vec<_>>();
    if let (true, Some(name)) = (tls.mode.checks_ca(), &config.tls_name) {
        // Through a tunnel: the certificate names the real host.
        args.extend(["-F".to_owned(), name.clone()]);
    }
    args
}

fn mysql_tls_args(config: &ConnectionConfig, mariadb: bool) -> Vec<String> {
    let tls = config.tls();
    let tunnelled = config.tls_name.is_some();
    let mode = match tls.mode {
        TlsMode::VerifyFull if tunnelled && !mariadb => TlsMode::VerifyCa,
        m => m,
    };
    let mut args: Vec<String> = match (mariadb, mode) {
        (false, m) => vec![format!(
            "--ssl-mode={}",
            match m {
                TlsMode::Off => "DISABLED",
                TlsMode::Prefer => "PREFERRED",
                TlsMode::Require => "REQUIRED",
                TlsMode::VerifyCa => "VERIFY_CA",
                TlsMode::VerifyFull => "VERIFY_IDENTITY",
            }
        )],
        (true, TlsMode::Off) => vec!["--skip-ssl".into()],
        (true, TlsMode::Prefer | TlsMode::Require) => {
            vec!["--ssl".into(), "--disable-ssl-verify-server-cert".into()]
        }
        (true, TlsMode::VerifyCa | TlsMode::VerifyFull) => {
            vec!["--ssl".into(), "--ssl-verify-server-cert".into()]
        }
    };
    if tls.mode != TlsMode::Off {
        if tls.mode.checks_ca() {
            if let Some(ca) = file(&tls.ca_file) {
                args.push(format!("--ssl-ca={ca}"));
            }
        }
        if let (Some(c), Some(k)) = (file(&tls.cert_file), file(&tls.key_file)) {
            args.push(format!("--ssl-cert={c}"));
            args.push(format!("--ssl-key={k}"));
        }
    }
    args
}

/// A file field that holds a path, trimmed.
fn file(f: &Option<String>) -> Option<&str> {
    f.as_deref().map(str::trim).filter(|f| !f.is_empty())
}

fn pg_sslmode(mode: TlsMode) -> &'static str {
    match mode {
        TlsMode::Off => "disable",
        TlsMode::Prefer => "prefer",
        TlsMode::Require => "require",
        TlsMode::VerifyCa => "verify-ca",
        TlsMode::VerifyFull => "verify-full",
    }
}

/// A URL for the connection, without any password. TLS settings other
/// than the default ride along as `sslmode=` and friends.
pub fn connection_url(config: &ConnectionConfig) -> String {
    match config.engine {
        Engine::Sqlite => format!(
            "sqlite:///{}",
            config.path.clone().unwrap_or_default().replace('\\', "/")
        ),
        engine => {
            let scheme = match engine {
                Engine::Postgres => "postgres",
                Engine::Mysql => "mysql",
                Engine::SqlServer => "sqlserver",
                Engine::ClickHouse => "clickhouse",
                Engine::Databricks => "databricks",
                Engine::MongoDb => "mongodb",
                Engine::Ssh => "ssh",
                Engine::Sqlite => unreachable!(),
            };
            let user = config
                .user
                .as_ref()
                .map(|u| format!("{u}@"))
                .unwrap_or_default();
            let host = config.host.clone().unwrap_or_else(|| "localhost".into());
            let port = config.port.map(|p| format!(":{p}")).unwrap_or_default();
            let db = config
                .database
                .as_ref()
                .map(|d| format!("/{d}"))
                .unwrap_or_default();
            let mut url = format!("{scheme}://{user}{host}{port}{db}");
            if let Some(tls) = &config.tls {
                let mut q = Vec::new();
                if tls.mode != TlsMode::Prefer {
                    q.push(format!("sslmode={}", pg_sslmode(tls.mode)));
                }
                for (k, v) in [
                    ("sslrootcert", &tls.ca_file),
                    ("sslcert", &tls.cert_file),
                    ("sslkey", &tls.key_file),
                ] {
                    if let Some(v) = v {
                        q.push(format!("{k}={}", url_escape(v)));
                    }
                }
                if !q.is_empty() {
                    url.push('?');
                    url.push_str(&q.join("&"));
                }
            }
            url
        }
    }
}

/// Escapes what would end a query value (`&`, `#`, `%`, spaces).
fn url_escape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for c in v.chars() {
        match c {
            '%' | '&' | '#' | ' ' | '?' | '+' => out.push_str(&format!("%{:02X}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use olv_core::{Environment, TlsSettings};

    use super::*;

    #[test]
    fn tls_settings_reach_psql_and_the_url() {
        let mut c = pg();
        assert_eq!(
            connection_url(&c),
            "postgres://app_rw@db-1.internal:5432/orders"
        );
        let (_, opts) = command_for(&c, None, found).unwrap();
        assert_eq!(opts.env["PGSSLMODE"], "prefer");
        assert!(!opts.env.contains_key("PGSSLROOTCERT"));

        c.tls = Some(TlsSettings {
            mode: TlsMode::VerifyFull,
            ca_file: Some("C:/My Certs/ca.pem".into()),
            cert_file: Some("me.crt".into()),
            key_file: Some("me.key".into()),
            ..Default::default()
        });
        let url = connection_url(&c);
        assert_eq!(url, "postgres://app_rw@db-1.internal:5432/orders?sslmode=verify-full&sslrootcert=C:/My%20Certs/ca.pem&sslcert=me.crt&sslkey=me.key");
        let back = crate::conn_url::parse(&url).unwrap();
        assert_eq!(back.tls_mode, Some(TlsMode::VerifyFull));
        assert_eq!(back.ca_file.as_deref(), Some("C:/My Certs/ca.pem"));

        // Through a tunnel: dial 127.0.0.1, check the real name.
        c.host = Some("127.0.0.1".into());
        c.tls_name = Some("db-1.internal".into());
        let (_, opts) = command_for(&c, None, found).unwrap();
        assert_eq!(opts.env["PGHOST"], "db-1.internal");
        assert_eq!(opts.env["PGHOSTADDR"], "127.0.0.1");
        assert_eq!(opts.env["PGSSLMODE"], "verify-full");
        assert_eq!(opts.env["PGSSLROOTCERT"], "C:/My Certs/ca.pem");
        assert_eq!(opts.env["PGSSLKEY"], "me.key");
    }

    #[test]
    fn tls_settings_reach_sqlcmd() {
        let mut c = ConnectionConfig::new("ms", Engine::SqlServer);
        // Saved before the Security row: as the SQL tabs do.
        c.host = Some("localhost".into());
        assert_eq!(sqlcmd_tls_args(&c), ["-Nm", "-C"]);
        c.host = Some("db.example.com".into());
        assert_eq!(sqlcmd_tls_args(&c), ["-Nm"]);
        let mode = |c: &mut ConnectionConfig, mode| {
            c.tls = Some(olv_core::TlsSettings {
                mode,
                ..Default::default()
            })
        };
        mode(&mut c, TlsMode::Off);
        assert_eq!(sqlcmd_tls_args(&c), ["-No", "-C"]);
        mode(&mut c, TlsMode::Require);
        assert_eq!(sqlcmd_tls_args(&c), ["-Nm", "-C"]);
        // Through a tunnel the real name is checked.
        mode(&mut c, TlsMode::VerifyCa);
        c.host = Some("127.0.0.1".into());
        c.tls_name = Some("db.example.com".into());
        assert_eq!(sqlcmd_tls_args(&c), ["-Nm", "-F", "db.example.com"]);
    }

    #[test]
    fn tls_settings_reach_the_mysql_client() {
        let mut c = ConnectionConfig::new("shop", Engine::Mysql);
        c.host = Some("db.example.com".into());
        let args = |c: &ConnectionConfig, client: &str| {
            let find =
                |name: &str| (name == client).then(|| PathBuf::from(format!("C:/x/{name}.exe")));
            command_for(c, None, find).unwrap().1.args
        };
        assert!(args(&c, "mysql").contains(&"--ssl-mode=PREFERRED".to_owned()));
        c.tls = Some(TlsSettings {
            mode: TlsMode::VerifyFull,
            ca_file: Some("C:/certs/ca.pem".into()),
            cert_file: Some("me.crt".into()),
            key_file: Some("me.key".into()),
            ..Default::default()
        });
        let a = args(&c, "mysql");
        for want in [
            "--ssl-mode=VERIFY_IDENTITY",
            "--ssl-ca=C:/certs/ca.pem",
            "--ssl-cert=me.crt",
            "--ssl-key=me.key",
        ] {
            assert!(a.contains(&want.to_owned()), "{want} in {a:?}");
        }
        // MariaDB's client spells it its own way.
        let a = args(&c, "mariadb");
        assert!(a.contains(&"--ssl-verify-server-cert".to_owned()), "{a:?}");
        assert!(!a.iter().any(|x| x.starts_with("--ssl-mode")), "{a:?}");
        // Through a tunnel the name cannot be checked by the client.
        c.host = Some("127.0.0.1".into());
        c.tls_name = Some("db.example.com".into());
        assert!(args(&c, "mysql").contains(&"--ssl-mode=VERIFY_CA".to_owned()));
        c.tls.as_mut().unwrap().mode = TlsMode::Off;
        let a = args(&c, "mysql");
        assert!(a.contains(&"--ssl-mode=DISABLED".to_owned()));
        assert!(!a.iter().any(|x| x.starts_with("--ssl-ca")), "{a:?}");
        assert!(args(&c, "mariadb").contains(&"--skip-ssl".to_owned()));
    }

    fn pg() -> ConnectionConfig {
        let mut c = ConnectionConfig::new("prod-orders", Engine::Postgres);
        c.host = Some("db-1.internal".into());
        c.user = Some("app_rw".into());
        c.database = Some("orders".into());
        c
    }

    fn found(name: &str) -> Option<PathBuf> {
        Some(PathBuf::from(format!("C:/tools/{name}.exe")))
    }

    #[test]
    fn psql_gets_credentials_through_the_environment() {
        let (title, opts) = command_for(&pg(), Some("s3cret"), found).unwrap();
        assert_eq!(title, "prod-orders · psql");
        assert!(opts.args.is_empty(), "nothing secret on the command line");
        assert_eq!(opts.env["PGHOST"], "db-1.internal");
        assert_eq!(opts.env["PGPORT"], "5432");
        assert_eq!(opts.env["PGUSER"], "app_rw");
        assert_eq!(opts.env["PGDATABASE"], "orders");
        assert_eq!(opts.env["PGPASSWORD"], "s3cret");
        assert!(!opts.env.contains_key("PGOPTIONS"));
    }

    #[test]
    fn prod_psql_is_read_only() {
        let mut c = pg();
        c.environment = Environment::Prod;
        let (_, opts) = command_for(&c, None, found).unwrap();
        assert_eq!(opts.env["PGOPTIONS"], "-c default_transaction_read_only=on");
        assert!(!opts.env.contains_key("PGPASSWORD"));
    }

    #[test]
    fn sqlite3_opens_the_file() {
        let mut c = ConnectionConfig::sqlite("app", r"C:\data\app.sqlite");
        let (_, opts) = command_for(&c, None, found).unwrap();
        assert_eq!(opts.args, vec![r"C:\data\app.sqlite".to_string()]);
        c.read_only = Some(true);
        let (_, opts) = command_for(&c, None, found).unwrap();
        assert_eq!(opts.args[0], "-readonly");
    }

    #[test]
    fn mysql_gets_the_password_through_the_environment() {
        let mut c = ConnectionConfig::new("shop", Engine::Mysql);
        c.host = Some("10.0.0.5".into());
        c.user = Some("dev".into());
        c.database = Some("shop".into());
        let (title, opts) = command_for(&c, Some("s3cret"), found).unwrap();
        assert_eq!(title, "shop · mysql");
        assert_eq!(opts.env["MYSQL_PWD"], "s3cret");
        assert!(opts.args.iter().all(|a| !a.contains("s3cret")));
        assert!(opts.args.contains(&"--port=3306".to_string()));
        assert!(opts.args.contains(&"--database=shop".to_string()));
        assert!(!opts.args.iter().any(|a| a.contains("READ ONLY")));
        c.environment = Environment::Prod;
        let (_, opts) = command_for(&c, None, found).unwrap();
        assert!(opts
            .args
            .contains(&"--init-command=SET SESSION TRANSACTION READ ONLY".to_string()));
    }

    #[test]
    fn sqlcmd_gets_the_password_through_the_environment() {
        let mut c = ConnectionConfig::new("erp", Engine::SqlServer);
        c.host = Some("127.0.0.1".into());
        c.port = Some(51433);
        c.user = Some("sa".into());
        c.database = Some("erp".into());
        let (title, opts) = command_for(&c, Some("s3cret"), found).unwrap();
        assert_eq!(title, "erp · sqlcmd");
        assert_eq!(opts.env["SQLCMDPASSWORD"], "s3cret");
        assert!(opts.args.iter().all(|a| !a.contains("s3cret")));
        assert_eq!(
            opts.args,
            [
                "-S",
                "tcp:127.0.0.1,51433",
                "-U",
                "sa",
                "-d",
                "erp",
                "-Nm",
                "-C"
            ]
        );
        // A remote server's certificate is checked.
        c.host = Some("sql.corp.example".into());
        let (_, opts) = command_for(&c, None, found).unwrap();
        assert!(!opts.args.contains(&"-C".to_string()));
        // Read-only cannot be enforced there: refused, with what to do instead.
        c.environment = Environment::Prod;
        let err = command_for(&c, None, found).unwrap_err();
        assert_eq!(err, CliError::ReadOnlyNotEnforced("sqlcmd"));
        assert!(err.to_string().contains("SQL tab"));
    }

    #[test]
    fn missing_tool_says_how_to_get_it() {
        let err = command_for(&pg(), None, |_| None).unwrap_err();
        assert!(err.to_string().contains("psql is not installed"));
        let ch = ConnectionConfig::new("ch", Engine::ClickHouse);
        assert_eq!(
            command_for(&ch, None, found).unwrap_err(),
            CliError::NotSupported(Engine::ClickHouse)
        );
    }

    #[test]
    fn urls_never_carry_passwords() {
        assert_eq!(
            connection_url(&pg()),
            "postgres://app_rw@db-1.internal:5432/orders"
        );
        let c = ConnectionConfig::sqlite("app", r"C:\data\app.sqlite");
        assert_eq!(connection_url(&c), "sqlite:///C:/data/app.sqlite");
    }

    #[test]
    fn finds_programs_on_path() {
        let shell = if cfg!(windows) { "cmd" } else { "sh" };
        assert!(find_on_path(shell).is_some());
        assert!(find_on_path("definitely-not-a-real-program-olv").is_none());
    }
}
