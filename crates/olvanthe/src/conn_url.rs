//! A pasted connection URL, split into the dialog's fields:
//! `postgres://user:pass@host:5432/db`, `mysql://…`, `mariadb://…`,
//! `sqlite:///C:/data/app.db`. Also the name a connection gets when the
//! user leaves Name empty. TLS options in the query (`?sslmode=require`,
//! `sslrootcert=`, `sslcert=`, `sslkey=`; MySQL's `ssl-mode=`, `ssl-ca=`,
//! `ssl-cert=`, `ssl-key=`) fill the Security fields.

use olv_core::{Engine, TlsMode};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ConnUrl {
    pub engine: Option<Engine>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub database: Option<String>,
    pub user: Option<String>,
    pub password: Option<String>,
    /// SQLite file.
    pub path: Option<String>,
    pub tls_mode: Option<TlsMode>,
    pub ca_file: Option<String>,
    pub cert_file: Option<String>,
    pub key_file: Option<String>,
}

/// `None` when the text is not a URL we know (the user is still typing,
/// or pasted something else).
pub fn parse(text: &str) -> Option<ConnUrl> {
    let text = text.trim();
    let (scheme, rest) = text.split_once("://")?;
    let engine = match scheme.to_ascii_lowercase().as_str() {
        "postgres" | "postgresql" => Engine::Postgres,
        "mysql" | "mariadb" => Engine::Mysql,
        "sqlserver" | "mssql" | "sqlsrv" => Engine::SqlServer,
        "clickhouse" | "ch" => Engine::ClickHouse,
        "sqlite" | "file" => {
            // sqlite:///C:/x.db and sqlite:///home/x.db (the third slash
            // starts an absolute path; drop it before a drive letter).
            let path = rest.strip_prefix('/').map_or(rest, |p| {
                if p.as_bytes().get(1) == Some(&b':') {
                    p
                } else {
                    rest
                }
            });
            let path = decode(path.split('?').next().unwrap_or_default());
            return (!path.is_empty()).then(|| ConnUrl {
                engine: Some(Engine::Sqlite),
                path: Some(path),
                ..Default::default()
            });
        }
        _ => return None,
    };
    let query = rest
        .split('#')
        .next()
        .and_then(|r| r.split_once('?'))
        .map(|(_, q)| q)
        .unwrap_or_default();
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let (authority, database) = match rest.split_once('/') {
        Some((a, d)) => (a, Some(decode(d)).filter(|d| !d.is_empty())),
        None => (rest, None),
    };
    // The password may hold '@': the last one ends the user info.
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, authority),
    };
    let (user, password) = match userinfo {
        Some(u) => match u.split_once(':') {
            Some((u, p)) => (Some(decode(u)), Some(decode(p))),
            None => (Some(decode(u)), None),
        },
        None => (None, None),
    };
    let (host, port) = split_host_port(hostport)?;
    let mut tls = ConnUrl::default();
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let v = Some(decode(v)).filter(|v| !v.is_empty());
        match k.to_ascii_lowercase().replace('_', "-").as_str() {
            "sslmode" | "ssl-mode" => tls.tls_mode = v.as_deref().and_then(TlsMode::parse),
            // `ssl=true` (JDBC, some hosts' copy buttons).
            "ssl" if tls.tls_mode.is_none() => tls.tls_mode = v.as_deref().and_then(TlsMode::parse),
            "sslrootcert" | "ssl-ca" => tls.ca_file = v,
            "sslcert" | "ssl-cert" => tls.cert_file = v,
            "sslkey" | "ssl-key" => tls.key_file = v,
            _ => {}
        }
    }
    Some(ConnUrl {
        tls_mode: tls.tls_mode,
        ca_file: tls.ca_file,
        cert_file: tls.cert_file,
        key_file: tls.key_file,
        engine: Some(engine),
        host: Some(host).filter(|h| !h.is_empty()),
        port,
        database,
        user: user.filter(|u| !u.is_empty()),
        password: password.filter(|p| !p.is_empty()),
        path: None,
    })
}

/// "host:5432", "[::1]:5432", "host". A port that is not a number makes
/// the whole URL unknown (so half-typed text fills nothing).
fn split_host_port(s: &str) -> Option<(String, Option<u16>)> {
    if let Some(v6) = s.strip_prefix('[') {
        let (host, after) = v6.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(p) => Some(p.parse().ok()?),
            None => None,
        };
        return Some((host.to_owned(), port));
    }
    match s.rsplit_once(':') {
        Some((h, "")) => Some((h.to_owned(), None)),
        Some((h, p)) => Some((h.to_owned(), Some(p.parse().ok()?))),
        None => Some((s.to_owned(), None)),
    }
}

/// Percent-decoding (`p%40ss` → `p@ss`); bad escapes stay as typed.
fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok();
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_owned())
}

/// The name used when Name is left empty: "db_lab on 10.27.27.105",
/// "app.sqlite", "root@bastion".
pub fn default_name(engine: Engine, host: &str, database: &str, user: &str, path: &str) -> String {
    let host = if host.is_empty() { "localhost" } else { host };
    match engine {
        Engine::Sqlite => std::path::Path::new(path)
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| "sqlite".into()),
        Engine::Ssh if !user.is_empty() => format!("{user}@{host}"),
        Engine::Ssh => host.to_owned(),
        _ if !database.is_empty() => format!("{database} on {host}"),
        _ => host.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls_options_fill_security() {
        let u = parse("postgres://app@ep-x.neon.tech/db?sslmode=verify-full&sslrootcert=C%3A%2Fcerts%2Fca.pem&connect_timeout=5").unwrap();
        assert_eq!(u.tls_mode, Some(TlsMode::VerifyFull));
        assert_eq!(u.ca_file.as_deref(), Some("C:/certs/ca.pem"));
        assert_eq!(u.database.as_deref(), Some("db"));
        let u = parse("mysql://root@db.example.com:3306/shop?ssl-mode=VERIFY_IDENTITY&ssl-cert=me.pem&ssl-key=me.key").unwrap();
        assert_eq!(u.tls_mode, Some(TlsMode::VerifyFull));
        assert_eq!(u.cert_file.as_deref(), Some("me.pem"));
        assert_eq!(u.key_file.as_deref(), Some("me.key"));
        let u = parse("postgres://h/db?ssl=true").unwrap();
        assert_eq!(u.tls_mode, Some(TlsMode::Require));
        let u = parse("postgres://h/db?sslmode=sometimes").unwrap();
        assert_eq!(u.tls_mode, None, "unknown words fill nothing");
        assert_eq!(parse("postgres://h/db").unwrap().tls_mode, None);
    }

    #[test]
    fn clickhouse_urls() {
        let u = parse("clickhouse://olv:pw@127.0.0.1:58123/events").unwrap();
        assert_eq!(u.engine, Some(Engine::ClickHouse));
        assert_eq!(u.port, Some(58123));
        assert_eq!(u.database.as_deref(), Some("events"));
    }

    #[test]
    fn sql_server_urls() {
        let u = parse("sqlserver://sa:p%40ss@sql.local:51433/erp").unwrap();
        assert_eq!(u.engine, Some(Engine::SqlServer));
        assert_eq!(u.port, Some(51433));
        assert_eq!(u.password.as_deref(), Some("p@ss"));
        assert_eq!(
            parse("mssql://h/db").unwrap().engine,
            Some(Engine::SqlServer)
        );
    }

    #[test]
    fn postgres_url_fills_every_field() {
        let u = parse("postgres://app:p%40ss:w@db.lan:35433/db_lab?sslmode=disable").unwrap();
        assert_eq!(u.engine, Some(Engine::Postgres));
        assert_eq!(u.host.as_deref(), Some("db.lan"));
        assert_eq!(u.port, Some(35433));
        assert_eq!(u.database.as_deref(), Some("db_lab"));
        assert_eq!(u.user.as_deref(), Some("app"));
        assert_eq!(u.password.as_deref(), Some("p@ss:w"));
    }

    #[test]
    fn partial_and_other_urls() {
        let u = parse("mariadb://root@[::1]/shop").unwrap();
        assert_eq!(u.engine, Some(Engine::Mysql));
        assert_eq!(u.host.as_deref(), Some("::1"));
        assert_eq!((u.port, u.password), (None, None));
        assert_eq!(u.database.as_deref(), Some("shop"));

        let u = parse("mysql://localhost").unwrap();
        assert_eq!((u.user, u.database), (None, None));

        assert_eq!(
            parse("sqlite:///C:/data/app.db").unwrap().path.as_deref(),
            Some("C:/data/app.db")
        );
        assert_eq!(
            parse("sqlite:///home/me/app.db").unwrap().path.as_deref(),
            Some("/home/me/app.db")
        );

        assert_eq!(parse("localhost:5432"), None, "no scheme");
        assert_eq!(parse("redis://x"), None, "unknown engine");
        assert_eq!(parse("postgres://host:54x"), None, "half-typed port");
    }

    #[test]
    fn names_when_left_empty() {
        assert_eq!(
            default_name(Engine::Postgres, "10.27.27.105", "db_lab", "postgres", ""),
            "db_lab on 10.27.27.105"
        );
        assert_eq!(default_name(Engine::Mysql, "", "", "", ""), "localhost");
        assert_eq!(
            default_name(Engine::Sqlite, "", "", "", r"C:\data\app.sqlite"),
            "app.sqlite"
        );
        assert_eq!(
            default_name(Engine::Ssh, "bastion", "", "root", ""),
            "root@bastion"
        );
    }
}
