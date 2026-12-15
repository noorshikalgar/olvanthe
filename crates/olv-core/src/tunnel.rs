//! Saved SSH port forwards: a port on this computer that reaches a host and
//! port as seen from an SSH server.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelConfig {
    pub id: Uuid,
    pub name: String,
    /// The saved SSH host it goes through.
    pub via: Uuid,
    /// Port on this computer; 0 picks a free one each time it starts.
    #[serde(default)]
    pub local_port: u16,
    /// Host and port as the SSH server sees them ("localhost" is the server).
    pub remote_host: String,
    pub remote_port: u16,
}

impl TunnelConfig {
    pub fn new(
        name: impl Into<String>,
        via: Uuid,
        remote_host: impl Into<String>,
        remote_port: u16,
    ) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            via,
            local_port: 0,
            remote_host: remote_host.into(),
            remote_port,
        }
    }

    /// Where it leads, for lists: `remote:port`.
    pub fn remote(&self) -> String {
        format!("{}:{}", self.remote_host, self.remote_port)
    }

    /// Checks a tunnel before it is saved; the message says what to fix.
    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("Give the tunnel a name.".into());
        }
        if self.remote_host.trim().is_empty() {
            return Err("Enter the host to reach, as the SSH server sees it.".into());
        }
        if self.remote_port == 0 {
            return Err("Enter the port to reach (1-65535).".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_tunnels_pick_a_free_port_and_validate() {
        let t = TunnelConfig::new("prod db", Uuid::new_v4(), "db.internal", 5432);
        assert_eq!(t.local_port, 0);
        assert_eq!(t.remote(), "db.internal:5432");
        assert!(t.validate().is_ok());
        let mut bad = t.clone();
        bad.remote_port = 0;
        assert!(bad.validate().unwrap_err().contains("port"));
        bad = t.clone();
        bad.name = "  ".into();
        assert!(bad.validate().unwrap_err().contains("name"));
    }
}
