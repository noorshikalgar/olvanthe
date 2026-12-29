//! Workspaces: separate sets of connections, tunnels, open tabs and history
//! (a client, a home lab…). Settings such as the theme stay shared.
//!
//! The default workspace is the app data folder itself, so nothing moves for
//! people who never make a second one. Every other workspace has its own
//! folder, `workspaces/<id>/`, holding the same files. The list and the one
//! in use are kept in `workspaces.toml`.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{ConnectionStore, StoreError};

/// The id of the workspace that lives in the data folder itself.
pub const DEFAULT_WORKSPACE: &str = "default";
const DEFAULT_NAME: &str = "Default workspace";
/// Longest name allowed, in characters: it has to fit the top bar.
pub const NAME_MAX: usize = 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceEntry {
    pub id: String,
    pub name: String,
}

impl WorkspaceEntry {
    pub fn is_default(&self) -> bool {
        self.id == DEFAULT_WORKSPACE
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WorkspaceError {
    #[error("Give the workspace a name.")]
    EmptyName,
    #[error("Keep the name to {NAME_MAX} characters or fewer.")]
    NameTooLong,
    #[error("There is already a workspace called \"{0}\".")]
    NameTaken(String),
    #[error("The default workspace cannot be deleted.")]
    KeepDefault,
    #[error("No such workspace.")]
    Unknown,
    #[error("{0}")]
    Io(String),
}

impl From<StoreError> for WorkspaceError {
    fn from(e: StoreError) -> Self {
        Self::Io(e.to_string())
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current: Option<String>,
    /// The default workspace's name, once renamed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default_name: Option<String>,
    #[serde(default, rename = "workspace")]
    list: Vec<WorkspaceEntry>,
}

pub struct Workspaces {
    root: PathBuf,
    file: File,
}

/// A workspace id is one plain folder name: letters, digits, `-` and `_`.
fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

impl Workspaces {
    /// Reads `workspaces.toml` under the data folder. A missing or broken
    /// file means "only the default workspace": the app must always start.
    pub fn load(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let mut file: File = fs::read_to_string(root.join("workspaces.toml"))
            .ok()
            .and_then(|t| toml::from_str(&t).ok())
            .unwrap_or_default();
        // An id names a folder that Delete removes with everything in it: an
        // edited file must not point it at `../..` (security review 2026-12-29).
        file.list.retain(|w| safe_id(&w.id));
        Self { root, file }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The default workspace first, then the others in the order made.
    pub fn all(&self) -> Vec<WorkspaceEntry> {
        let mut v = vec![WorkspaceEntry {
            id: DEFAULT_WORKSPACE.into(),
            name: self
                .file
                .default_name
                .clone()
                .unwrap_or_else(|| DEFAULT_NAME.into()),
        }];
        v.extend(self.file.list.iter().cloned());
        v
    }

    pub fn get(&self, id: &str) -> Option<WorkspaceEntry> {
        self.all().into_iter().find(|w| w.id == id)
    }

    /// The one in use; the default one when the saved id is gone.
    pub fn current(&self) -> WorkspaceEntry {
        self.file
            .current
            .as_deref()
            .and_then(|id| self.get(id))
            .unwrap_or_else(|| self.all().remove(0))
    }

    /// The folder holding a workspace's connections, session and history.
    /// Ids are made here (UUIDs); `load` drops any other kind.
    pub fn dir(&self, id: &str) -> PathBuf {
        if id == DEFAULT_WORKSPACE {
            self.root.clone()
        } else {
            self.root.join("workspaces").join(id)
        }
    }

    pub fn connections_path(&self, id: &str) -> PathBuf {
        self.dir(id).join("connections.toml")
    }

    /// How many saved connections a workspace has (for the menu).
    pub fn connection_count(&self, id: &str) -> usize {
        ConnectionStore::load(self.connections_path(id))
            .map(|s| s.all().len())
            .unwrap_or(0)
    }

    fn check_name(&self, name: &str, except: Option<&str>) -> Result<String, WorkspaceError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(WorkspaceError::EmptyName);
        }
        if name.chars().count() > NAME_MAX {
            return Err(WorkspaceError::NameTooLong);
        }
        let taken = self
            .all()
            .iter()
            .any(|w| Some(w.id.as_str()) != except && w.name.eq_ignore_ascii_case(name));
        if taken {
            return Err(WorkspaceError::NameTaken(name.into()));
        }
        Ok(name.into())
    }

    /// Makes an empty workspace and its folder. Does not switch to it.
    pub fn create(&mut self, name: &str) -> Result<WorkspaceEntry, WorkspaceError> {
        let name = self.check_name(name, None)?;
        let entry = WorkspaceEntry {
            id: Uuid::new_v4().simple().to_string(),
            name,
        };
        fs::create_dir_all(self.dir(&entry.id)).map_err(|e| WorkspaceError::Io(e.to_string()))?;
        self.file.list.push(entry.clone());
        self.save()?;
        Ok(entry)
    }

    pub fn rename(&mut self, id: &str, name: &str) -> Result<(), WorkspaceError> {
        let name = self.check_name(name, Some(id))?;
        if id == DEFAULT_WORKSPACE {
            self.file.default_name = Some(name);
        } else {
            let w = self
                .file
                .list
                .iter_mut()
                .find(|w| w.id == id)
                .ok_or(WorkspaceError::Unknown)?;
            w.name = name;
        }
        self.save()
    }

    /// Removes a workspace and deletes its folder (connections, tunnels,
    /// tabs, history). The default one stays. Deleting the one in use
    /// makes the default one current.
    pub fn remove(&mut self, id: &str) -> Result<(), WorkspaceError> {
        if id == DEFAULT_WORKSPACE {
            return Err(WorkspaceError::KeepDefault);
        }
        let at = self
            .file
            .list
            .iter()
            .position(|w| w.id == id)
            .ok_or(WorkspaceError::Unknown)?;
        let dir = self.dir(id);
        if !safe_id(id) {
            return Err(WorkspaceError::Unknown);
        }
        if dir.exists() {
            fs::remove_dir_all(&dir).map_err(|e| WorkspaceError::Io(e.to_string()))?;
        }
        self.file.list.remove(at);
        if self.file.current.as_deref() == Some(id) {
            self.file.current = None;
        }
        self.save()
    }

    pub fn set_current(&mut self, id: &str) -> Result<(), WorkspaceError> {
        if self.get(id).is_none() {
            return Err(WorkspaceError::Unknown);
        }
        self.file.current = (id != DEFAULT_WORKSPACE).then(|| id.to_string());
        self.save()
    }

    fn save(&self) -> Result<(), WorkspaceError> {
        let text =
            toml::to_string_pretty(&self.file).map_err(|e| WorkspaceError::Io(e.to_string()))?;
        fs::create_dir_all(&self.root).map_err(|e| WorkspaceError::Io(e.to_string()))?;
        fs::write(self.root.join("workspaces.toml"), text)
            .map_err(|e| WorkspaceError::Io(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ConnectionConfig;

    #[test]
    fn default_is_the_data_folder_and_always_there() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspaces::load(dir.path());
        let all = ws.all();
        assert_eq!(all.len(), 1);
        assert!(all[0].is_default());
        assert_eq!(ws.current().name, "Default workspace");
        assert_eq!(ws.dir(DEFAULT_WORKSPACE), dir.path());
    }

    #[test]
    fn an_edited_file_cannot_point_delete_outside() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("keep");
        fs::create_dir_all(&outside).unwrap();
        let root = dir.path().join("cfg");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("workspaces.toml"),
            "[[workspace]]\nid = \"../keep\"\nname = \"Bad\"\n",
        )
        .unwrap();
        let mut ws = Workspaces::load(&root);
        assert_eq!(ws.all().len(), 1, "the odd id is dropped");
        assert_eq!(ws.remove("../keep"), Err(WorkspaceError::Unknown));
        assert!(outside.is_dir());
    }

    #[test]
    fn create_switch_rename_remove() {
        let dir = tempfile::tempdir().unwrap();
        let mut ws = Workspaces::load(dir.path());
        let acme = ws.create("Client Acme").unwrap();
        assert!(ws.dir(&acme.id).is_dir());
        assert_eq!(
            ws.create(" client acme ").unwrap_err(),
            WorkspaceError::NameTaken("client acme".into())
        );
        assert_eq!(ws.create("  ").unwrap_err(), WorkspaceError::EmptyName);
        assert_eq!(
            ws.create(&"n".repeat(61)).unwrap_err(),
            WorkspaceError::NameTooLong
        );
        let jp = ws
            .create(&"日本".repeat(30))
            .expect("60 characters, not bytes");
        ws.remove(&jp.id).unwrap();

        let mut store = ConnectionStore::load(ws.connections_path(&acme.id)).unwrap();
        store.upsert(ConnectionConfig::sqlite("a", "a.db")).unwrap();
        assert_eq!(ws.connection_count(&acme.id), 1);
        assert_eq!(ws.connection_count(DEFAULT_WORKSPACE), 0);

        ws.set_current(&acme.id).unwrap();
        ws.rename(&acme.id, "Acme").unwrap();
        ws.rename(DEFAULT_WORKSPACE, "Home").unwrap();
        // Read back from disk: the choice and names survive a restart.
        let ws2 = Workspaces::load(dir.path());
        assert_eq!(ws2.current().name, "Acme");
        assert_eq!(ws2.all()[0].name, "Home");

        assert_eq!(
            ws.remove(DEFAULT_WORKSPACE).unwrap_err(),
            WorkspaceError::KeepDefault
        );
        ws.remove(&acme.id).unwrap();
        assert!(!ws.dir(&acme.id).exists(), "its folder is gone");
        assert!(ws.current().is_default(), "back on the default one");
        assert_eq!(Workspaces::load(dir.path()).all().len(), 1);
    }

    /// There is no cap on how many: each is a folder and a line in the list.
    #[test]
    fn many_workspaces() {
        let dir = tempfile::tempdir().unwrap();
        let mut ws = Workspaces::load(dir.path());
        for i in 0..100 {
            ws.create(&format!("Client {i:03}")).unwrap();
        }
        let back = Workspaces::load(dir.path());
        assert_eq!(back.all().len(), 101);
        assert_eq!(back.all()[100].name, "Client 099", "kept in the order made");
    }

    #[test]
    fn a_broken_list_still_starts() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("workspaces.toml"), "not [ toml").unwrap();
        assert!(Workspaces::load(dir.path()).current().is_default());
    }
}
