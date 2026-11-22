//! SSH for Olvanthe: sessions with host-key checks, commands, interactive
//! shells and local port forwards (the base of database tunnels).
//!
//! Host keys are checked against a `known_hosts` file. An unknown key fails
//! with its SHA256 fingerprint, so the UI can show it and ask before
//! trusting it; a changed key always fails.

mod session;

pub use session::{
    Auth, ExecOutput, HostKeyPolicy, LocalForward, RemoteShell, ShellEvent, SshError, SshSession,
    SshTarget,
};
