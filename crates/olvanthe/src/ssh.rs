//! SSH hosts in the app: a pool of sessions (one per saved host, shared by
//! terminal tabs and tunnels) and the task that runs an SSH terminal tab.
//!
//! Prompts happen inside the terminal, the way OpenSSH does it: a new host
//! key shows its fingerprint and waits for "y"; a missing password is asked
//! for without echo.
//!
//! Jump chains: an SSH host's `via` names the host it is reached through
//! (any depth, [`olv_core::ssh_route`]). Every hop is pooled on its own, so
//! a bastion shared by several hosts is signed in to once.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use olv_core::{ConnectionConfig, SecretStore, SshAuth};
use olv_ssh::{Auth, HostKeyPolicy, ShellEvent, SshError, SshSession, SshTarget};
use olv_term::{RemoteFeed, RemoteInput};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::Mutex;
use uuid::Uuid;

/// `~/.ssh/known_hosts`, shared with OpenSSH.
pub fn default_known_hosts() -> PathBuf {
    let home =
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap_or_default();
    PathBuf::from(home).join(".ssh").join("known_hosts")
}

/// Open SSH sessions by saved host id.
#[derive(Clone, Default)]
pub struct SshPool {
    sessions: Arc<Mutex<HashMap<Uuid, SshSession>>>,
}

impl SshPool {
    pub async fn get(&self, id: Uuid) -> Option<SshSession> {
        self.sessions.lock().await.get(&id).cloned()
    }

    pub async fn insert(&self, id: Uuid, session: SshSession) {
        self.sessions.lock().await.insert(id, session);
    }

    /// Drops the pooled session without closing it: terminals that use it
    /// keep it; the next tunnel or tab signs in afresh (after an edit).
    pub async fn forget(&self, ids: &[Uuid]) {
        let mut map = self.sessions.lock().await;
        for id in ids {
            map.remove(id);
        }
    }

    pub async fn remove(&self, id: Uuid) {
        if let Some(s) = self.sessions.lock().await.remove(&id) {
            s.close().await;
        }
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub async fn len(&self) -> usize {
        self.sessions.lock().await.len()
    }
}

fn target(config: &ConnectionConfig) -> SshTarget {
    SshTarget::new(
        config.host.clone().unwrap_or_else(|| "localhost".into()),
        config.port.unwrap_or(22),
        config.user.clone().unwrap_or_else(|| "root".into()),
    )
}

/// Expands a leading `~` in a key path.
pub(crate) fn expand(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .unwrap_or_default();
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

/// Terminal-side I/O while a session is being set up.
struct Prompt<'a> {
    feed: &'a RemoteFeed,
    input: &'a mut UnboundedReceiver<RemoteInput>,
}

impl Prompt<'_> {
    fn say(&self, text: &str) {
        self.feed.feed(text.replace('\n', "\r\n").as_bytes());
    }

    /// Reads a line typed in the terminal. Without `echo`, nothing is shown.
    async fn read_line(&mut self, echo: bool) -> Option<String> {
        let mut line = String::new();
        while let Some(msg) = self.input.recv().await {
            let RemoteInput::Bytes(bytes) = msg else {
                continue;
            };
            for b in bytes {
                match b {
                    b'\r' | b'\n' => {
                        self.say("\n");
                        return Some(line);
                    }
                    0x7f | 0x08 => {
                        if line.pop().is_some() && echo {
                            self.feed.feed(b"\x08 \x08");
                        }
                    }
                    0x03 => return None, // Ctrl+C
                    b if b >= 0x20 => {
                        line.push(b as char);
                        if echo {
                            self.feed.feed(&[b]);
                        }
                    }
                    _ => {}
                }
            }
        }
        None
    }
}

/// Connects (or reuses the pooled session) and runs an interactive shell
/// in the terminal until it ends. `jumps`: the hosts it is reached
/// through, outermost first; each is signed in to here too, with the same
/// prompts, unless it is already open.
#[allow(clippy::too_many_arguments)]
pub async fn run_terminal(
    config: ConnectionConfig,
    jumps: Vec<ConnectionConfig>,
    secrets: Arc<dyn SecretStore>,
    pool: SshPool,
    known_hosts: PathBuf,
    feed: RemoteFeed,
    mut input: UnboundedReceiver<RemoteInput>,
    cols: u16,
    rows: u16,
) {
    let session = match pool.get(config.id).await {
        Some(s) => s,
        None => {
            let mut prev: Option<SshSession> = None;
            let of = jumps.len() + 1;
            let chain = jumps.iter().chain(std::iter::once(&config));
            for (i, hop) in chain.enumerate() {
                let s = match pool.get(hop.id).await {
                    Some(s) => s,
                    None => {
                        let made = connect(
                            hop,
                            prev.as_ref(),
                            Hop {
                                step: i + 1,
                                of,
                                through: i.checked_sub(1).map(|j| jumps[j].name.as_str()),
                            },
                            secrets.clone(),
                            &known_hosts,
                            &feed,
                            &mut input,
                        )
                        .await;
                        let Some(s) = made else {
                            feed.exited(None);
                            return;
                        };
                        pool.insert(hop.id, s.clone()).await;
                        s
                    }
                };
                prev = Some(s);
            }
            prev.expect("the host itself is in the chain")
        }
    };
    let shell = match session.open_shell(cols as u32, rows as u32).await {
        Ok(s) => s,
        Err(e) => {
            // The pooled session may have died: drop it so the next tab reconnects.
            pool.remove(config.id).await;
            feed.feed(format!("\x1b[31m{e}\x1b[0m\r\n").as_bytes());
            feed.exited(None);
            return;
        }
    };
    let (write, mut events) = shell.into_parts();
    loop {
        tokio::select! {
            ev = events.recv() => match ev {
                Some(ShellEvent::Output(b)) => feed.feed(&b),
                Some(ShellEvent::Exited(code)) => feed.exited(code.map(|c| c as i32)),
                Some(ShellEvent::Closed) | None => {
                    feed.exited(None);
                    break;
                }
            },
            msg = input.recv() => match msg {
                Some(RemoteInput::Bytes(b)) => {
                    let _ = write.data_bytes(b).await;
                }
                Some(RemoteInput::Resize { cols, rows }) => {
                    let _ = write.window_change(cols as u32, rows as u32, 0, 0).await;
                }
                None => {
                    // The tab was closed.
                    let _ = write.close().await;
                    break;
                }
            },
        }
    }
}

/// The pooled session for the last host of `chain`, reached through the
/// ones before it (outermost first), connecting without prompts where
/// needed. Used by tunnels and database connections: host keys must
/// already be trusted and credentials saved, otherwise the error says what
/// to do and which hop it is.
pub async fn session_for(
    chain: &[ConnectionConfig],
    secrets: &dyn SecretStore,
    pool: &SshPool,
    known_hosts: &std::path::Path,
) -> Result<SshSession, String> {
    let mut prev: Option<SshSession> = None;
    let mut prev_name: Option<&str> = None;
    for host in chain {
        let s = match pool.get(host.id).await {
            Some(s) => s,
            None => {
                let s = sign_in(host, prev.as_ref(), secrets, known_hosts)
                    .await
                    .map_err(|e| match prev_name {
                        Some(p) => format!("{e} (through {p})"),
                        None => e,
                    })?;
                pool.insert(host.id, s.clone()).await;
                s
            }
        };
        prev = Some(s);
        prev_name = Some(&host.name);
    }
    prev.ok_or_else(|| "no SSH host to connect to".to_owned())
}

/// Signs in to `host` through an open session, with what is saved; the
/// result is not pooled (Test connection).
pub async fn session_through(
    jump: &SshSession,
    host: &ConnectionConfig,
    secrets: &dyn SecretStore,
    known_hosts: &std::path::Path,
) -> Result<SshSession, String> {
    sign_in(host, Some(jump), secrets, known_hosts).await
}

/// Signs in to one host with what is saved, without prompts.
async fn sign_in(
    host: &ConnectionConfig,
    jump: Option<&SshSession>,
    secrets: &dyn SecretStore,
    known_hosts: &std::path::Path,
) -> Result<SshSession, String> {
    let saved = secrets.get(host.id).ok().flatten();
    let auth = match host.ssh_auth.clone().unwrap_or_default() {
        SshAuth::Agent => Auth::Agent,
        SshAuth::Key { path } => Auth::Key {
            path: expand(&path),
            passphrase: saved,
        },
        SshAuth::Password => Auth::Password(saved.ok_or_else(|| {
            format!(
                "{} has no saved password. Open it once from the tree to sign in.",
                host.name
            )
        })?),
    };
    let policy = HostKeyPolicy::KnownHosts(known_hosts.to_path_buf());
    let session = match jump {
        Some(j) => SshSession::connect_via(j, target(host), auth, policy).await,
        None => SshSession::connect(target(host), auth, policy).await,
    }
    .map_err(|e| match e {
        SshError::HostKeyUnknown { .. } => format!(
            "{} is not trusted yet. Open it once from the tree and accept its host key.",
            host.name
        ),
        other => other.to_string(),
    })?;
    Ok(session)
}

/// Where a hop sits in a chain, for the terminal's "Connecting…" line.
struct Hop<'a> {
    /// 1-based, of `of`.
    step: usize,
    of: usize,
    /// The saved name of the host it goes through.
    through: Option<&'a str>,
}

async fn connect(
    config: &ConnectionConfig,
    jump: Option<&SshSession>,
    hop: Hop<'_>,
    secrets: Arc<dyn SecretStore>,
    known_hosts: &std::path::Path,
    feed: &RemoteFeed,
    input: &mut UnboundedReceiver<RemoteInput>,
) -> Option<SshSession> {
    let mut p = Prompt { feed, input };
    let t = target(config);
    // Saved names, as the user knows them: "Connecting to app-1
    // (olv@10.0.0.5:22) through bastion, step 2 of 2…".
    let mut line = format!(
        "Connecting to {} ({}@{}:{})",
        config.name, t.user, t.host, t.port
    );
    if let Some(via) = hop.through {
        line.push_str(&format!(" through {via}"));
    }
    if hop.of > 1 {
        line.push_str(&format!(", step {} of {}", hop.step, hop.of));
    }
    p.say(&format!("{line}…\n"));

    let saved = secrets.get(config.id).ok().flatten();
    let mut auth = match config.ssh_auth.clone().unwrap_or_default() {
        SshAuth::Agent => Auth::Agent,
        SshAuth::Key { path } => Auth::Key {
            path: expand(&path),
            passphrase: saved.clone(),
        },
        SshAuth::Password => match saved {
            Some(pw) => Auth::Password(pw),
            None => {
                p.say(&format!("{}@{}'s password: ", t.user, t.host));
                Auth::Password(p.read_line(false).await?)
            }
        },
    };
    let mut policy = HostKeyPolicy::KnownHosts(known_hosts.to_path_buf());
    let mut password_tries = 0;
    loop {
        let attempt = match jump {
            Some(j) => SshSession::connect_via(j, t.clone(), auth.clone(), policy.clone()).await,
            None => SshSession::connect(t.clone(), auth.clone(), policy.clone()).await,
        };
        match attempt {
            Ok(s) => {
                p.say("\x1b[32mConnected.\x1b[0m\n");
                return Some(s);
            }
            Err(SshError::HostKeyUnknown { host, fingerprint }) => {
                p.say(&format!(
                    "The authenticity of host '{host}' can't be established.\n\
                     Its key fingerprint is \x1b[1m{fingerprint}\x1b[0m.\n\
                     Trust it and save it to {}? [y/N] ",
                    known_hosts.display()
                ));
                let answer = p.read_line(true).await?;
                if !answer.trim().eq_ignore_ascii_case("y")
                    && !answer.trim().eq_ignore_ascii_case("yes")
                {
                    p.say("Not connecting.\n");
                    return None;
                }
                policy = HostKeyPolicy::TrustFingerprint {
                    known_hosts: known_hosts.to_path_buf(),
                    fingerprint,
                };
            }
            Err(SshError::Auth { .. })
                if matches!(auth, Auth::Password(_)) && password_tries < 2 =>
            {
                password_tries += 1;
                p.say(&format!(
                    "Permission denied, please try again.\n{}@{}'s password: ",
                    t.user, t.host
                ));
                auth = Auth::Password(p.read_line(false).await?);
            }
            Err(e) => {
                p.say(&format!("\x1b[31m{e}\x1b[0m\n"));
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tilde_paths_expand_to_home() {
        let p = expand("~/.ssh/id_ed25519");
        assert!(p.ends_with(".ssh/id_ed25519") || p.ends_with(r".ssh\id_ed25519"));
        assert!(!p.to_string_lossy().starts_with('~'));
        assert_eq!(expand("/etc/key"), PathBuf::from("/etc/key"));
    }
}
