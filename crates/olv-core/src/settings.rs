use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::StoreError;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeChoice {
    Dark,
    Light,
    /// Neutral grey: the default since the layout refresh.
    #[default]
    Graphite,
}

/// How the work area sits on the window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LayoutStyle {
    /// The sidebar sits on the window; editor, results and details share one sheet.
    #[default]
    Sheet,
    /// Sidebar, work area and details are separate rounded panels.
    Islands,
}

/// User settings in `settings.toml`. Unknown keys are ignored and missing
/// ones take their defaults, so older files keep loading.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub theme: ThemeChoice,
    #[serde(default)]
    pub layout: LayoutStyle,
}

impl Settings {
    /// Loads the file, or the defaults when it does not exist yet.
    pub fn load(path: &Path) -> Result<Self, StoreError> {
        match fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|source| StoreError::Parse {
                path: path.into(),
                source: Box::new(source),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(StoreError::Io {
                path: path.into(),
                source,
            }),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), StoreError> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|source| StoreError::Io {
                path: dir.into(),
                source,
            })?;
        }
        let tmp: PathBuf = path.with_extension("toml.tmp");
        fs::write(&tmp, toml::to_string_pretty(self)?).map_err(|source| StoreError::Io {
            path: tmp.clone(),
            source,
        })?;
        fs::rename(&tmp, path).map_err(|source| StoreError::Io {
            path: path.into(),
            source,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_when_missing_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        assert_eq!(Settings::load(&path).unwrap(), Settings::default());
        let s = Settings {
            theme: ThemeChoice::Light,
            layout: LayoutStyle::Islands,
        };
        s.save(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap().trim(),
            "theme = \"light\"\nlayout = \"islands\""
        );
        assert_eq!(Settings::load(&path).unwrap(), s);
    }

    #[test]
    fn ignores_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "theme = \"light\"\nfuture_option = 3\n").unwrap();
        assert_eq!(Settings::load(&path).unwrap().theme, ThemeChoice::Light);
    }

    #[test]
    fn older_files_without_layout_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "theme = \"dark\"\n").unwrap();
        let s = Settings::load(&path).unwrap();
        assert_eq!(s.theme, ThemeChoice::Dark);
        assert_eq!(s.layout, LayoutStyle::Sheet);
    }
}
