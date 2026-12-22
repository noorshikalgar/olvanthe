use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::StoreError;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeChoice {
    /// Studio dark: warm dark grey. The default.
    #[default]
    Dark,
    /// Studio light: warm off-white.
    Light,
    /// Older files: shown as Dark since the studio look.
    Graphite,
    /// Black Metal (Bathory): pure black, grey text, burnt-orange accent.
    Bathory,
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
    /// Rows a read shows first, and per "Fetch next". Unset = 500.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_rows: Option<usize>,
}

/// The page sizes offered in the editor toolbar.
pub const PAGE_ROW_CHOICES: [usize; 4] = [100, 500, 1_000, 5_000];

/// The page size when none is set.
pub const DEFAULT_PAGE_ROWS: usize = 500;

impl Settings {
    /// The page size to use: the saved one if it is sane, else 500.
    pub fn page_rows(&self) -> usize {
        self.page_rows
            .filter(|n| (10..=50_000).contains(n))
            .unwrap_or(DEFAULT_PAGE_ROWS)
    }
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
            page_rows: None,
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
        assert_eq!(s.page_rows(), DEFAULT_PAGE_ROWS);
    }

    #[test]
    fn page_rows_saves_and_odd_values_fall_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let s = Settings {
            page_rows: Some(1_000),
            ..Settings::default()
        };
        s.save(&path).unwrap();
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("page_rows = 1000"));
        assert_eq!(Settings::load(&path).unwrap().page_rows(), 1_000);
        for odd in [0, 3, 10_000_000] {
            let s = Settings {
                page_rows: Some(odd),
                ..Settings::default()
            };
            assert_eq!(s.page_rows(), DEFAULT_PAGE_ROWS, "{odd}");
        }
    }
}
