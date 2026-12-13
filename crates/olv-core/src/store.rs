use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ConnectionConfig;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("could not read or write {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path} is not valid: {source}")]
    Parse {
        path: PathBuf,
        // Boxed: the parse error is large and errors travel by value.
        source: Box<toml::de::Error>,
    },
    #[error("could not save connections: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("no home folder found for app data")]
    NoConfigDir,
}

/// `%APPDATA%\Olvanthe` on Windows; the matching config folder elsewhere.
/// Where settings live. `OLVANTHE_CONFIG_DIR` points a copy of the app at
/// its own folder (portable use, demos, screenshots).
pub fn config_dir() -> Result<PathBuf, StoreError> {
    if let Some(dir) = std::env::var_os("OLVANTHE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    directories::ProjectDirs::from("dev", "olvanthe", "Olvanthe")
        .map(|d| d.config_dir().to_path_buf())
        .ok_or(StoreError::NoConfigDir)
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    #[serde(default, rename = "connection")]
    connections: Vec<ConnectionConfig>,
}

/// Saved connections in `connections.toml`. Holds no secrets.
pub struct ConnectionStore {
    path: PathBuf,
    connections: Vec<ConnectionConfig>,
}

impl ConnectionStore {
    /// Loads the file, or starts empty when it does not exist yet.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let path = path.into();
        let connections = match fs::read_to_string(&path) {
            Ok(text) => {
                toml::from_str::<File>(&text)
                    .map_err(|source| StoreError::Parse {
                        path: path.clone(),
                        source: Box::new(source),
                    })?
                    .connections
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(source) => return Err(StoreError::Io { path, source }),
        };
        Ok(Self { path, connections })
    }

    pub fn load_default() -> Result<Self, StoreError> {
        Self::load(config_dir()?.join("connections.toml"))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn all(&self) -> &[ConnectionConfig] {
        &self.connections
    }

    pub fn get(&self, id: Uuid) -> Option<&ConnectionConfig> {
        self.connections.iter().find(|c| c.id == id)
    }

    /// Adds or replaces (by id) and saves.
    pub fn upsert(&mut self, config: ConnectionConfig) -> Result<(), StoreError> {
        match self.connections.iter_mut().find(|c| c.id == config.id) {
            Some(slot) => *slot = config,
            None => self.connections.push(config),
        }
        self.save()
    }

    pub fn remove(&mut self, id: Uuid) -> Result<(), StoreError> {
        self.connections.retain(|c| c.id != id);
        self.save()
    }

    fn save(&self) -> Result<(), StoreError> {
        let text = toml::to_string_pretty(&File {
            connections: self.connections.clone(),
        })?;
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir).map_err(|source| StoreError::Io {
                path: dir.into(),
                source,
            })?;
        }
        // Write then rename, so a crash never leaves a half-written file.
        let tmp = self.path.with_extension("toml.tmp");
        fs::write(&tmp, text).map_err(|source| StoreError::Io {
            path: tmp.clone(),
            source,
        })?;
        fs::rename(&tmp, &self.path).map_err(|source| StoreError::Io {
            path: self.path.clone(),
            source,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Engine, Environment};

    #[test]
    fn round_trips_through_toml() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connections.toml");
        let mut store = ConnectionStore::load(&path).unwrap();
        assert!(store.all().is_empty());

        let mut pg = ConnectionConfig::new("prod-orders", Engine::Postgres);
        pg.environment = Environment::Prod;
        pg.host = Some("db-1.internal".into());
        let id = pg.id;
        store.upsert(pg.clone()).unwrap();
        store
            .upsert(ConnectionConfig::sqlite("app", "app.sqlite"))
            .unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.to_lowercase().contains("password"));

        let reloaded = ConnectionStore::load(&path).unwrap();
        assert_eq!(reloaded.all().len(), 2);
        assert_eq!(reloaded.get(id), Some(&pg));

        let mut store = reloaded;
        store.remove(id).unwrap();
        assert_eq!(ConnectionStore::load(&path).unwrap().all().len(), 1);
    }
}
