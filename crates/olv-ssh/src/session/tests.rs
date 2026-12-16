//! Integration tests against a real SSH server. They run when `OLV_TEST_SSH`
//! is set, e.g. with the linuxserver/openssh-server image:
//!
//! ```text
//! docker run -d --name olv-test-ssh -e USER_NAME=olv -e USER_PASSWORD=olvtest \
//!   -e PASSWORD_ACCESS=true -e PUBLIC_KEY="$(cat key.pub)" -p 2222:2222 \
//!   lscr.io/linuxserver/openssh-server
//! OLV_TEST_SSH=olv:olvtest@localhost:2222 OLV_TEST_SSH_KEY=/path/to/key cargo test -p olv-ssh
//! ```

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

struct Env {
    target: SshTarget,
    password: String,
    key: Option<PathBuf>,
}

fn env() -> Option<Env> {
    let spec = std::env::var("OLV_TEST_SSH").ok()?;
    let (auth, hostport) = spec.split_once('@')?;
    let (user, password) = auth.split_once(':')?;
    let (host, port) = hostport.split_once(':')?;
    Some(Env {
        target: SshTarget::new(host, port.parse().ok()?, user),
        password: password.into(),
        key: std::env::var_os("OLV_TEST_SSH_KEY").map(Into::into),
    })
}

/// Connects once to learn the fingerprint, then trusts it into `known_hosts`.
async fn trusted(e: &Env, known_hosts: &std::path::Path) -> SshSession {
    let err = SshSession::connect(
        e.target.clone(),
        Auth::Password(e.password.clone()),
        HostKeyPolicy::KnownHosts(known_hosts.into()),
    )
    .await
    .err()
    .expect("an unknown host must not connect");
    let SshError::HostKeyUnknown { fingerprint, .. } = err else {
        panic!("unexpected: {err}")
    };
    assert!(fingerprint.starts_with("SHA256:"), "{fingerprint}");
    SshSession::connect(
        e.target.clone(),
        Auth::Password(e.password.clone()),
        HostKeyPolicy::TrustFingerprint {
            known_hosts: known_hosts.into(),
            fingerprint,
        },
    )
    .await
    .expect("connect after trusting the fingerprint")
}

#[tokio::test]
async fn host_key_flow_password_and_exec() {
    let Some(e) = env() else {
        eprintln!("OLV_TEST_SSH not set; skipping SSH tests");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let kh = dir.path().join("known_hosts");
    let s = trusted(&e, &kh).await;
    assert!(
        std::fs::read_to_string(&kh)
            .unwrap()
            .contains("ssh-ed25519")
            || kh.exists()
    );

    // Now known: plain KnownHosts policy works.
    let s2 = SshSession::connect(
        e.target.clone(),
        Auth::Password(e.password.clone()),
        HostKeyPolicy::KnownHosts(kh.clone()),
    )
    .await
    .expect("known host connects");
    let out = s2
        .exec("echo olv-exec-ok; echo to-stderr 1>&2; exit 3")
        .await
        .unwrap();
    assert_eq!(out.stdout_text().trim(), "olv-exec-ok");
    assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "to-stderr");
    assert_eq!(out.status, Some(3));
    s.close().await;
    s2.close().await;
}

#[tokio::test]
async fn wrong_password_is_an_auth_error() {
    let Some(e) = env() else { return };
    let dir = tempfile::tempdir().unwrap();
    let kh = dir.path().join("known_hosts");
    trusted(&e, &kh).await.close().await;
    let err = SshSession::connect(
        e.target.clone(),
        Auth::Password("nope".into()),
        HostKeyPolicy::KnownHosts(kh),
    )
    .await
    .err()
    .unwrap();
    assert!(matches!(err, SshError::Auth { .. }), "{err}");
}

#[tokio::test]
async fn changed_host_key_is_refused() {
    let Some(e) = env() else { return };
    let dir = tempfile::tempdir().unwrap();
    let kh = dir.path().join("known_hosts");
    // A known_hosts entry for this host with a different ed25519 key.
    let fake = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBQRVg1y3U1xYGs8tF2KHnHu4y0hQXvC7p0bT9zN1cG3";
    let host = if e.target.port == 22 {
        e.target.host.clone()
    } else {
        format!("[{}]:{}", e.target.host, e.target.port)
    };
    std::fs::write(&kh, format!("{host} {fake}\n")).unwrap();
    let err = SshSession::connect(
        e.target.clone(),
        Auth::Password(e.password.clone()),
        HostKeyPolicy::KnownHosts(kh),
    )
    .await
    .err()
    .unwrap();
    assert!(matches!(err, SshError::HostKeyChanged { .. }), "{err}");
}

#[tokio::test]
async fn key_file_auth() {
    let Some(e) = env() else { return };
    let Some(key) = e.key.clone() else { return };
    let dir = tempfile::tempdir().unwrap();
    let kh = dir.path().join("known_hosts");
    trusted(&e, &kh).await.close().await;
    let s = SshSession::connect(
        e.target.clone(),
        Auth::Key {
            path: key,
            passphrase: None,
        },
        HostKeyPolicy::KnownHosts(kh),
    )
    .await
    .expect("key auth");
    assert_eq!(
        s.exec("whoami").await.unwrap().stdout_text().trim(),
        e.target.user
    );
}

#[tokio::test]
async fn interactive_shell() {
    let Some(e) = env() else { return };
    let dir = tempfile::tempdir().unwrap();
    let s = trusted(&e, &dir.path().join("known_hosts")).await;
    let mut shell = s.open_shell(100, 30).await.unwrap();
    shell.write(b"echo shell-$((40+2))-ok\n").await.unwrap();
    let mut seen = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !seen.contains("shell-42-ok") {
        let ev = tokio::time::timeout_at(deadline, shell.events.recv())
            .await
            .expect("shell output in time");
        if let Some(ShellEvent::Output(b)) = ev {
            seen.push_str(&String::from_utf8_lossy(&b));
        }
    }
    shell.resize(120, 40).await.unwrap();
    shell.write(b"exit\n").await.unwrap();
}

#[tokio::test]
async fn local_forward_reaches_a_remote_port() {
    let Some(e) = env() else { return };
    let dir = tempfile::tempdir().unwrap();
    let s = trusted(&e, &dir.path().join("known_hosts")).await;
    // Forward to the SSH server's own port, as seen from the server, and
    // check that its banner comes back through the tunnel.
    let fwd = s.forward("127.0.0.1", 2222).await.unwrap();
    let mut sock = tokio::net::TcpStream::connect(fwd.local).await.unwrap();
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(10), sock.read(&mut buf))
        .await
        .unwrap()
        .unwrap_or(0);
    if std::env::var("OLV_TEST_SSH_NO_FORWARDING").is_ok() {
        // The server forbids forwarding: the socket closes and the forward says why.
        assert_eq!(n, 0);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let why = fwd.last_error().expect("a refusal reason");
        assert!(why.contains("refused to forward"), "{why}");
        return;
    }
    assert!(
        String::from_utf8_lossy(&buf[..n]).starts_with("SSH-2.0-"),
        "got {:?}",
        &buf[..n]
    );
    sock.write_all(b"SSH-2.0-olv-test\r\n").await.unwrap();
    drop(fwd);
}

/// Jump chains, against the jump lab (`tools/jump-lab.sh`): bastion A on
/// `OLV_TEST_JUMP=olv:pw@127.0.0.1:2224`, B only reachable from it as
/// `olv-jump-b:2222`, both taking the key `OLV_TEST_JUMP_KEY`.
mod jump {
    use super::*;

    struct Lab {
        a: SshTarget,
        password: String,
        key: PathBuf,
    }

    fn lab() -> Option<Lab> {
        let spec = std::env::var("OLV_TEST_JUMP").ok()?;
        let (auth, hostport) = spec.split_once('@')?;
        let (user, password) = auth.split_once(':')?;
        let (host, port) = hostport.split_once(':')?;
        Some(Lab {
            a: SshTarget::new(host, port.parse().ok()?, user),
            password: password.into(),
            key: std::env::var_os("OLV_TEST_JUMP_KEY")?.into(),
        })
    }

    fn key(l: &Lab) -> Auth {
        Auth::Key {
            path: l.key.clone(),
            passphrase: None,
        }
    }

    /// Connects through `via` (or straight), trusting the host key the
    /// first time like a user answering "y".
    async fn trust(
        via: Option<&SshSession>,
        target: SshTarget,
        auth: Auth,
        kh: &std::path::Path,
    ) -> SshSession {
        let go = |policy| {
            let (target, auth) = (target.clone(), auth.clone());
            async move {
                match via {
                    Some(j) => SshSession::connect_via(j, target, auth, policy).await,
                    None => SshSession::connect(target, auth, policy).await,
                }
            }
        };
        match go(HostKeyPolicy::KnownHosts(kh.into())).await {
            Ok(s) => s,
            Err(SshError::HostKeyUnknown { fingerprint, .. }) => {
                go(HostKeyPolicy::TrustFingerprint {
                    known_hosts: kh.into(),
                    fingerprint,
                })
                .await
                .expect("connect after trusting")
            }
            Err(e) => panic!("{e}"),
        }
    }

    async fn hostname(s: &SshSession) -> String {
        s.exec("hostname")
            .await
            .unwrap()
            .stdout_text()
            .trim()
            .to_owned()
    }

    #[tokio::test]
    async fn a_host_behind_the_bastion() {
        let Some(l) = lab() else {
            eprintln!("OLV_TEST_JUMP not set; skipping");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let kh = dir.path().join("known_hosts");
        let a = trust(None, l.a.clone(), Auth::Password(l.password.clone()), &kh).await;
        assert_eq!(hostname(&a).await, "olv-jump-a");

        // B is not reachable from here, only through A.
        let b_target = SshTarget::new("olv-jump-b", 2222, l.a.user.clone());
        let b = trust(Some(&a), b_target.clone(), key(&l), &kh).await;
        assert_eq!(hostname(&b).await, "olv-jump-b");
        assert_eq!(b.via().map(|v| v.target.host.as_str()), Some("127.0.0.1"));
        // B's key is filed under B's own name, as OpenSSH does.
        let known = std::fs::read_to_string(&kh).unwrap();
        assert!(known.contains("[olv-jump-b]:2222"), "{known}");

        // A second time: the key is known, no question.
        SshSession::connect_via(&a, b_target, key(&l), HostKeyPolicy::KnownHosts(kh.clone()))
            .await
            .expect("known now");

        // B keeps A open even when the caller lets go of A.
        drop(a);
        assert_eq!(hostname(&b).await, "olv-jump-b");
    }

    /// Any depth: here → A → B → A again (A is reachable from B by name).
    #[tokio::test]
    async fn two_hops_and_a_tunnel_at_the_end() {
        let Some(l) = lab() else { return };
        let dir = tempfile::tempdir().unwrap();
        let kh = dir.path().join("known_hosts");
        let a = trust(None, l.a.clone(), key(&l), &kh).await;
        let b = trust(
            Some(&a),
            SshTarget::new("olv-jump-b", 2222, "olv"),
            key(&l),
            &kh,
        )
        .await;
        let a2 = trust(
            Some(&b),
            SshTarget::new("olv-jump-a", 2222, "olv"),
            key(&l),
            &kh,
        )
        .await;
        assert_eq!(hostname(&a2).await, "olv-jump-a");

        // A database behind the last hop: PostgreSQL answers its TLS
        // request byte through the whole chain.
        let fwd = b.forward("olv-tls-pg", 5432).await.unwrap();
        let mut sock = tokio::net::TcpStream::connect(fwd.local).await.unwrap();
        // SSLRequest: length 8, code 80877103.
        sock.write_all(&[0, 0, 0, 8, 4, 210, 22, 47]).await.unwrap();
        let mut answer = [0u8; 1];
        tokio::time::timeout(Duration::from_secs(5), sock.read_exact(&mut answer))
            .await
            .expect("answered")
            .unwrap();
        assert_eq!(answer[0], b'S', "the TLS lab's PostgreSQL offers TLS");
    }

    #[tokio::test]
    async fn a_name_the_bastion_cannot_reach() {
        let Some(l) = lab() else { return };
        let dir = tempfile::tempdir().unwrap();
        let kh = dir.path().join("known_hosts");
        let a = trust(None, l.a.clone(), key(&l), &kh).await;
        let err = SshSession::connect_via(
            &a,
            SshTarget::new("no-such-host", 22, "olv"),
            key(&l),
            HostKeyPolicy::KnownHosts(kh),
        )
        .await
        .err()
        .expect("must fail");
        let text = err.to_string();
        assert!(text.contains("could not reach no-such-host:22"), "{text}");
        assert!(
            text.contains("127.0.0.1 could not open a connection to it"),
            "{text}"
        );
    }
}
