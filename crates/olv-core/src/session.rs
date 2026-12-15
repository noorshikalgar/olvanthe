//! What the app was doing when it closed, so the next start picks up there:
//! the open connection, the editor text and caret, and which panels showed.
//! Stored in `session.toml` beside `settings.toml`.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::StoreError;

fn yes() -> bool {
    true
}

/// One SQL tab as it was left.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SavedTab {
    pub title: String,
    #[serde(default)]
    pub connection: Option<Uuid>,
    #[serde(default)]
    pub text: String,
    /// Caret as a byte offset into `text`.
    #[serde(default)]
    pub cursor: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionState {
    /// Every SQL tab, left to right. Empty in files from before tabs, which
    /// use `editor_text` instead.
    #[serde(default, rename = "tab")]
    pub tabs: Vec<SavedTab>,
    /// Which of `tabs` was in front.
    #[serde(default)]
    pub front: usize,
    #[serde(default)]
    pub last_connection: Option<Uuid>,
    /// `None` until the user has typed anything: the demo text shows then.
    #[serde(default)]
    pub editor_text: Option<String>,
    /// Caret as a byte offset into `editor_text`.
    #[serde(default)]
    pub cursor: usize,
    #[serde(default = "yes")]
    pub show_side: bool,
    #[serde(default = "yes")]
    pub show_output: bool,
    /// Panel sizes the user dragged to, in pixels.
    #[serde(default)]
    pub side_width: Option<f32>,
    #[serde(default)]
    pub output_height: Option<f32>,
    /// The table details pane (Ctrl+I).
    #[serde(default)]
    pub show_details: bool,
    #[serde(default)]
    pub details_width: Option<f32>,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            tabs: Vec::new(),
            front: 0,
            last_connection: None,
            editor_text: None,
            cursor: 0,
            show_side: true,
            show_output: true,
            side_width: None,
            output_height: None,
            show_details: false,
            details_width: None,
        }
    }
}

impl SessionState {
    /// Loads the file. A missing or unreadable file gives the defaults: a
    /// broken session file must never stop the app from starting.
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|t| toml::from_str(&t).ok())
            .unwrap_or_default()
    }

    /// Writes through a temp file, so a crash mid-write keeps the old one.
    pub fn save(&self, path: &Path) -> Result<(), StoreError> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|source| StoreError::Io {
                path: dir.into(),
                source,
            })?;
        }
        let tmp = path.with_extension("toml.tmp");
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
    fn round_trips_multiline_text_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.toml");
        assert_eq!(SessionState::load(&path), SessionState::default());
        let s = SessionState {
            last_connection: Some(Uuid::new_v4()),
            editor_text: Some("select 'a\"b';\n-- note\nselect 2;".into()),
            cursor: 7,
            show_side: false,
            show_output: true,
            side_width: Some(340.0),
            output_height: None,
            show_details: true,
            details_width: Some(400.0),
            tabs: vec![
                SavedTab {
                    title: "Query 1".into(),
                    connection: None,
                    text: "select 1;".into(),
                    cursor: 3,
                },
                SavedTab {
                    title: "Query 4".into(),
                    connection: Some(Uuid::new_v4()),
                    text: String::new(),
                    cursor: 0,
                },
            ],
            front: 1,
        };
        s.save(&path).unwrap();
        assert_eq!(SessionState::load(&path), s);
    }

    #[test]
    fn a_corrupt_file_falls_back_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.toml");
        std::fs::write(&path, "this is = = not toml").unwrap();
        assert_eq!(SessionState::load(&path), SessionState::default());
    }
}
