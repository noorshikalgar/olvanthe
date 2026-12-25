//! Turns a driver's connect error into one plain sentence: what it means and
//! what to check. The raw text stays in Messages and on hover; this is the
//! line a person reads first.

/// PostgreSQL's "current transaction is aborted" (25P02): an earlier
/// statement failed and the server ignores the rest until a rollback.
pub const BROKEN_TX: &str = "25P02";
pub const BROKEN_TX_PLAIN: &str =
    "An earlier statement in this transaction failed, so PostgreSQL ignores everything until you roll back.";

/// A plain reading of why a connection failed, or `None` when the text is
/// not one we know (then the raw text is shown as it is).
pub fn connect_problem(raw: &str) -> Option<&'static str> {
    let t = raw.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| t.contains(w));
    // Order matters: a refused TLS handshake mentions both, and the
    // certificate is the thing to fix.
    if has(&["certificate", "tls", "ssl", "handshake"]) {
        Some("The secure connection could not be set up. Check Security and the certificate files in Edit connection.")
    } else if has(&[
        "password authentication failed",
        "access denied",
        "login failed",
        "authentication failed",
        "authentication error",
    ]) {
        Some("The server is up, but it refused the user name or password.")
    } else if has(&["role", "database"]) && has(&["does not exist", "unknown database"]) {
        Some("The server is up, but that user or database does not exist on it.")
    } else if has(&[
        "actively refused",
        "connection refused",
        "os error 10061",
        "os error 111)",
    ]) {
        Some("The server refused the connection. Is it running, and is the port right?")
    } else if has(&["timed out", "timeout", "os error 10060", "os error 110)"]) {
        Some("No answer from the server. Check the host, the network or a VPN.")
    } else if has(&[
        "no such host",
        "failed to lookup",
        "name or service not known",
        "nodename nor servname",
        "os error 11001",
    ]) {
        Some("That host name was not found. Check its spelling.")
    } else if has(&["unable to open database file", "no such file"]) {
        Some("The database file could not be opened. Was it moved or renamed?")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::connect_problem;

    #[test]
    fn common_failures_read_plainly() {
        for (raw, starts) in [
            (
                "The connection to the server was lost: Input/output error: No connection could be made because the target machine actively refused it. (os error 10061)",
                "The server refused",
            ),
            ("error connecting to server: Connection refused (os error 111)", "The server refused"),
            ("password authentication failed for user \"app\"", "The server is up, but it refused the user"),
            ("Access denied for user 'app'@'10.0.0.2'", "The server is up, but it refused the user"),
            ("role \"postgres\" does not exist", "The server is up, but that user"),
            ("connection timed out", "No answer"),
            ("failed to lookup address information: No such host is known. (os error 11001)", "That host name"),
            ("invalid peer certificate: UnknownIssuer", "The secure connection"),
            ("unable to open database file", "The database file"),
        ] {
            let got = connect_problem(raw).unwrap_or_else(|| panic!("no reading for {raw}"));
            assert!(got.starts_with(starts), "{raw} → {got}");
        }
        assert_eq!(connect_problem("something odd happened"), None);
    }
}
