use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::client::{self, Handle};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKey};
use russh::{ChannelMsg, Disconnect};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshTarget {
    pub host: String,
    pub port: u16,
    pub user: String,
}

impl SshTarget {
    pub fn new(host: impl Into<String>, port: u16, user: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            port,
            user: user.into(),
        }
    }
}

#[derive(Clone)]
pub enum Auth {
    Password(String),
    /// A private key file, with its passphrase when it has one.
    Key {
        path: PathBuf,
        passphrase: Option<String>,
    },
    /// Keys from the running SSH agent (OpenSSH agent or Pageant on Windows).
    Agent,
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Auth::Password(_) => f.write_str("Password(…)"),
            Auth::Key { path, .. } => write!(f, "Key({})", path.display()),
            Auth::Agent => f.write_str("Agent"),
        }
    }
}

/// How to treat the server's host key.
#[derive(Debug, Clone)]
pub enum HostKeyPolicy {
    /// Must already be in this known_hosts file.
    KnownHosts(PathBuf),
    /// The user has seen and accepted this fingerprint: accept a key that
    /// matches it and record it in the file.
    TrustFingerprint {
        known_hosts: PathBuf,
        fingerprint: String,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum SshError {
    #[error("could not reach {addr}: {message}")]
    Connect { addr: String, message: String },
    #[error("{host} is not a known host. Its key fingerprint is {fingerprint}.")]
    HostKeyUnknown { host: String, fingerprint: String },
    #[error(
        "the host key for {host} has CHANGED (known_hosts line {line}). This can mean someone is intercepting the connection. Not connecting."
    )]
    HostKeyChanged { host: String, line: usize },
    #[error("authentication failed for {user}@{host}: {detail}")]
    Auth {
        user: String,
        host: String,
        detail: String,
    },
    #[error("ssh: {0}")]
    Protocol(String),
}

impl From<russh::Error> for SshError {
    fn from(e: russh::Error) -> Self {
        SshError::Protocol(e.to_string())
    }
}

/// What the host key check decided, kept so a rejected connection can say why.
#[derive(Debug, Clone)]
enum KeyVerdict {
    Accepted,
    Unknown(String),
    Changed(usize),
    Error(String),
}

struct Client {
    host: String,
    port: u16,
    policy: HostKeyPolicy,
    verdict: Arc<Mutex<Option<KeyVerdict>>>,
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key: &PublicKey = match server_key {
            russh::keys::PublicKeyOrCertificate::PublicKey { key, .. } => key,
            _ => {
                *self.verdict.lock().unwrap() = Some(KeyVerdict::Error(
                    "host certificates are not supported yet".into(),
                ));
                return Ok(false);
            }
        };
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let (path, trusted) = match &self.policy {
            HostKeyPolicy::KnownHosts(p) => (p.clone(), None),
            HostKeyPolicy::TrustFingerprint {
                known_hosts,
                fingerprint,
            } => (known_hosts.clone(), Some(fingerprint.clone())),
        };
        let verdict = match russh::keys::check_known_hosts_path(&self.host, self.port, key, &path) {
            Ok(true) => KeyVerdict::Accepted,
            Ok(false) if trusted.as_deref() == Some(fingerprint.as_str()) => {
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                match russh::keys::known_hosts::learn_known_hosts_path(
                    &self.host, self.port, key, &path,
                ) {
                    Ok(()) => KeyVerdict::Accepted,
                    Err(e) => KeyVerdict::Error(e.to_string()),
                }
            }
            Ok(false) => KeyVerdict::Unknown(fingerprint),
            Err(russh::keys::Error::KeyChanged { line }) => KeyVerdict::Changed(line),
            // No known_hosts file yet: same as an unknown host.
            Err(russh::keys::Error::IO(_)) if trusted.is_none() => KeyVerdict::Unknown(fingerprint),
            Err(russh::keys::Error::IO(_)) if trusted.as_deref() == Some(fingerprint.as_str()) => {
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                match russh::keys::known_hosts::learn_known_hosts_path(
                    &self.host, self.port, key, &path,
                ) {
                    Ok(()) => KeyVerdict::Accepted,
                    Err(e) => KeyVerdict::Error(e.to_string()),
                }
            }
            Err(e) => KeyVerdict::Error(e.to_string()),
        };
        let ok = matches!(verdict, KeyVerdict::Accepted);
        *self.verdict.lock().unwrap() = Some(verdict);
        Ok(ok)
    }
}

/// Output of a command run with [`SshSession::exec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub status: Option<u32>,
}

impl ExecOutput {
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

/// An authenticated SSH connection. Cheap to clone; shells, commands and
/// forwards all share the one connection.
#[derive(Clone)]
pub struct SshSession {
    handle: Arc<Handle<Client>>,
    pub target: SshTarget,
    /// The jump host this session runs through, kept open as long as this
    /// session is.
    via: Option<Arc<SshSession>>,
}

impl SshSession {
    pub async fn connect(
        target: SshTarget,
        auth: Auth,
        policy: HostKeyPolicy,
    ) -> Result<Self, SshError> {
        Self::connect_inner(target, auth, policy, None).await
    }

    /// Reaches `target` through `jump`, like OpenSSH's ProxyJump: `jump`
    /// opens a connection to the target's SSH port and this session runs
    /// inside it, end to end encrypted (the jump host sees only ciphertext).
    /// The host key is checked for `target`'s own name and port.
    pub async fn connect_via(
        jump: &SshSession,
        target: SshTarget,
        auth: Auth,
        policy: HostKeyPolicy,
    ) -> Result<Self, SshError> {
        Self::connect_inner(target, auth, policy, Some(jump)).await
    }

    /// The jump host this session goes through, if any.
    pub fn via(&self) -> Option<&SshSession> {
        self.via.as_deref()
    }

    async fn connect_inner(
        target: SshTarget,
        auth: Auth,
        policy: HostKeyPolicy,
        jump: Option<&SshSession>,
    ) -> Result<Self, SshError> {
        let config = Arc::new(client::Config {
            keepalive_interval: Some(Duration::from_secs(30)),
            keepalive_max: 3,
            // Without it Nagle holds back small packets (window adjusts,
            // keystrokes) waiting for ACKs: downloads through a tunnel
            // crawl and typing lags.
            nodelay: true,
            ..Default::default()
        });
        let verdict = Arc::new(Mutex::new(None));
        let handler = Client {
            host: target.host.clone(),
            port: target.port,
            policy,
            verdict: verdict.clone(),
        };
        let addr = format!("{}:{}", target.host, target.port);
        let open = async {
            match jump {
                None => Ok(client::connect(config, addr.clone(), handler).await),
                Some(j) => {
                    // "AllowTcpForwarding no" on the jump host, or the
                    // target is not reachable from it.
                    let channel = j
                        .handle
                        .channel_open_direct_tcpip(
                            target.host.clone(),
                            target.port as u32,
                            "127.0.0.1",
                            0,
                        )
                        .await
                        .map_err(|e| SshError::Connect {
                            addr: addr.clone(),
                            message: format!(
                                "{} could not open a connection to it ({e}). Check that \
                                 the name is right as seen from {0}, and that \
                                 AllowTcpForwarding is on there",
                                j.target.host
                            ),
                        })?;
                    Ok(client::connect_stream(config, channel.into_stream(), handler).await)
                }
            }
        };
        let connect = tokio::time::timeout(Duration::from_secs(15), open);
        let mut handle = match connect.await {
            Err(_) => {
                return Err(SshError::Connect {
                    addr,
                    message: "timed out after 15 s".into(),
                })
            }
            Ok(Err(e)) => return Err(e),
            Ok(Ok(Ok(h))) => h,
            Ok(Ok(Err(e))) => {
                let verdict = verdict.lock().unwrap().clone();
                return Err(match verdict {
                    Some(KeyVerdict::Unknown(fingerprint)) => SshError::HostKeyUnknown {
                        host: target.host,
                        fingerprint,
                    },
                    Some(KeyVerdict::Changed(line)) => SshError::HostKeyChanged {
                        host: target.host,
                        line,
                    },
                    Some(KeyVerdict::Error(m)) => SshError::Protocol(m),
                    _ => SshError::Connect {
                        addr,
                        message: e.to_string(),
                    },
                });
            }
        };

        let auth_err = |detail: String| SshError::Auth {
            user: target.user.clone(),
            host: target.host.clone(),
            detail,
        };
        let ok = match auth {
            Auth::Password(p) => handle
                .authenticate_password(target.user.clone(), p)
                .await?
                .success(),
            Auth::Key { path, passphrase } => {
                let key = russh::keys::load_secret_key(&path, passphrase.as_deref())
                    .map_err(|e| auth_err(format!("could not read {}: {e}", path.display())))?;
                let hash = handle
                    .best_supported_rsa_hash()
                    .await
                    .ok()
                    .flatten()
                    .flatten();
                let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
                handle
                    .authenticate_publickey(target.user.clone(), key)
                    .await?
                    .success()
            }
            Auth::Agent => agent_auth(&mut handle, &target.user)
                .await
                .map_err(auth_err)?,
        };
        if !ok {
            return Err(auth_err("the server rejected the credentials".into()));
        }
        Ok(Self {
            handle: Arc::new(handle),
            target,
            via: jump.map(|j| Arc::new(j.clone())),
        })
    }

    /// Runs a command and waits for it to finish.
    pub async fn exec(&self, command: &str) -> Result<ExecOutput, SshError> {
        let mut channel = self.handle.channel_open_session().await?;
        channel.exec(true, command).await?;
        let mut out = ExecOutput {
            stdout: Vec::new(),
            stderr: Vec::new(),
            status: None,
        };
        while let Some(msg) = channel.wait().await {
            match msg {
                ChannelMsg::Data { data } => out.stdout.extend_from_slice(&data),
                ChannelMsg::ExtendedData { data, .. } => out.stderr.extend_from_slice(&data),
                ChannelMsg::ExitStatus { exit_status } => out.status = Some(exit_status),
                _ => {}
            }
        }
        Ok(out)
    }

    /// Opens an interactive shell on a PTY of the given size.
    pub async fn open_shell(&self, cols: u32, rows: u32) -> Result<RemoteShell, SshError> {
        let channel = self.handle.channel_open_session().await?;
        channel
            .request_pty(true, "xterm-256color", cols, rows, 0, 0, &[])
            .await?;
        channel.request_shell(true).await?;
        let (mut read, write) = channel.split();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(msg) = read.wait().await {
                let ev = match msg {
                    ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => {
                        ShellEvent::Output(data.to_vec())
                    }
                    ChannelMsg::ExitStatus { exit_status } => ShellEvent::Exited(Some(exit_status)),
                    _ => continue,
                };
                if tx.send(ev).is_err() {
                    return;
                }
            }
            let _ = tx.send(ShellEvent::Closed);
        });
        Ok(RemoteShell { write, events: rx })
    }

    /// Listens on `127.0.0.1:<free port>` and forwards every connection to
    /// `remote_host:remote_port` as seen from the SSH server.
    pub async fn forward(
        &self,
        remote_host: &str,
        remote_port: u16,
    ) -> Result<LocalForward, SshError> {
        self.forward_on(0, remote_host, remote_port).await
    }

    /// Like [`forward`](Self::forward), on `127.0.0.1:<local_port>`
    /// (0 picks a free one).
    pub async fn forward_on(
        &self,
        local_port: u16,
        remote_host: &str,
        remote_port: u16,
    ) -> Result<LocalForward, SshError> {
        let listener = TcpListener::bind(("127.0.0.1", local_port))
            .await
            .map_err(|e| {
                SshError::Protocol(if e.kind() == std::io::ErrorKind::AddrInUse {
                    format!("port {local_port} on this computer is already in use")
                } else {
                    format!("could not open a local port: {e}")
                })
            })?;
        let local = listener
            .local_addr()
            .map_err(|e| SshError::Protocol(e.to_string()))?;
        let handle = self.handle.clone();
        let host = remote_host.to_owned();
        let last_error = Arc::new(Mutex::new(None));
        let errors = last_error.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, peer)) = listener.accept().await else {
                    break;
                };
                let handle = handle.clone();
                let host = host.clone();
                let errors = errors.clone();
                tokio::spawn(async move {
                    let channel = handle
                        .channel_open_direct_tcpip(
                            host.clone(),
                            remote_port as u32,
                            peer.ip().to_string(),
                            peer.port() as u32,
                        )
                        .await;
                    match channel {
                        Ok(channel) => {
                            let mut stream = channel.into_stream();
                            let _ = tokio::io::copy_bidirectional(&mut socket, &mut stream).await;
                        }
                        // Usually "AllowTcpForwarding no" on the server, or the
                        // target is unreachable from it.
                        Err(e) => {
                            *errors.lock().unwrap() = Some(format!(
                                "the SSH server refused to forward to {host}:{remote_port}: {e}"
                            ))
                        }
                    }
                });
            }
        });
        Ok(LocalForward {
            local,
            remote: format!("{remote_host}:{remote_port}"),
            task,
            last_error,
        })
    }

    pub async fn close(&self) {
        let _ = self
            .handle
            .disconnect(Disconnect::ByApplication, "", "en")
            .await;
    }
}

async fn agent_auth(handle: &mut Handle<Client>, user: &str) -> Result<bool, String> {
    #[cfg(windows)]
    let agent = match russh::keys::agent::client::AgentClient::connect_named_pipe(
        r"\\.\pipe\openssh-ssh-agent",
    )
    .await
    {
        Ok(a) => Ok(a.dynamic()),
        Err(_) => russh::keys::agent::client::AgentClient::connect_pageant()
            .await
            .map(|a| a.dynamic()),
    };
    #[cfg(not(windows))]
    let agent = russh::keys::agent::client::AgentClient::connect_env()
        .await
        .map(|a| a.dynamic());
    let mut agent = agent.map_err(|e| format!("no SSH agent is running ({e})"))?;
    let identities = agent
        .request_identities()
        .await
        .map_err(|e| e.to_string())?;
    if identities.is_empty() {
        return Err("the SSH agent has no keys loaded".into());
    }
    let hash = handle
        .best_supported_rsa_hash()
        .await
        .ok()
        .flatten()
        .flatten();
    for id in identities {
        let key = id.public_key().into_owned();
        let res = handle
            .authenticate_publickey_with(user.to_owned(), key, hash, &mut agent)
            .await;
        if matches!(res, Ok(r) if r.success()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Things an interactive shell reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellEvent {
    Output(Vec<u8>),
    Exited(Option<u32>),
    Closed,
}

/// An interactive shell channel.
pub struct RemoteShell {
    write: russh::ChannelWriteHalf<client::Msg>,
    pub events: tokio::sync::mpsc::UnboundedReceiver<ShellEvent>,
}

impl RemoteShell {
    pub async fn write(&self, bytes: &[u8]) -> Result<(), SshError> {
        self.write.data_bytes(bytes.to_vec()).await?;
        Ok(())
    }

    pub async fn resize(&self, cols: u32, rows: u32) -> Result<(), SshError> {
        self.write.window_change(cols, rows, 0, 0).await?;
        Ok(())
    }

    /// The writing half, for a task that owns it (the terminal's input pump).
    pub fn into_parts(
        self,
    ) -> (
        russh::ChannelWriteHalf<client::Msg>,
        tokio::sync::mpsc::UnboundedReceiver<ShellEvent>,
    ) {
        (self.write, self.events)
    }
}

/// A running local port forward. Dropping it closes the listener.
pub struct LocalForward {
    pub local: SocketAddr,
    pub remote: String,
    task: JoinHandle<()>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl LocalForward {
    /// The most recent reason a connection through the forward failed.
    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().unwrap().clone()
    }
}

impl Drop for LocalForward {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests;
