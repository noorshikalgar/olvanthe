//! Macros are plain `.rhai` files in the macros folder (MA-9), so they can
//! be shared and kept in git. A few `//!` lines at the top describe them:
//!
//! ```text
//! //! Counts stuck orders and tails the worker log.
//! //! key: ctrl-alt-1
//! //! on_connect: prod-orders
//! ```

use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Meta {
    /// The first `//!` line that is not a setting.
    pub description: Option<String>,
    /// A shortcut that runs it, in key-binding form (`ctrl-alt-1`).
    pub key: Option<String>,
    /// Runs when one of these connections connects.
    pub on_connect: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MacroFile {
    /// The file name without `.rhai`.
    pub name: String,
    pub path: PathBuf,
    pub meta: Meta,
}

/// Reads the `//!` lines at the top of a macro.
pub fn parse_meta(text: &str) -> Meta {
    let mut meta = Meta::default();
    for line in text.lines() {
        let Some(rest) = line.trim_start().strip_prefix("//!") else {
            if line.trim().is_empty() {
                continue;
            }
            break;
        };
        let rest = rest.trim();
        match rest.split_once(':') {
            Some((k, v)) if k.trim() == "key" => {
                let v = v.trim().to_ascii_lowercase();
                if !v.is_empty() {
                    meta.key = Some(v);
                }
            }
            Some((k, v)) if k.trim() == "on_connect" => {
                meta.on_connect.extend(
                    v.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                );
            }
            Some((k, v)) if k.trim() == "description" => {
                let v = v.trim();
                if !v.is_empty() {
                    meta.description = Some(v.to_owned());
                }
            }
            _ if meta.description.is_none() && !rest.is_empty() => {
                meta.description = Some(rest.to_owned());
            }
            _ => {}
        }
    }
    meta
}

/// Every `*.rhai` file in `dir`, by name. A missing folder is no macros.
pub fn list(dir: &Path) -> Vec<MacroFile> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<MacroFile> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("rhai"))
        })
        .filter_map(|path| {
            let name = path.file_stem()?.to_string_lossy().into_owned();
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            Some(MacroFile {
                name,
                meta: parse_meta(&text),
                path,
            })
        })
        .collect();
    out.sort_by_key(|m| m.name.to_lowercase());
    out
}

/// What a new macro starts with: a working example that only reads.
pub fn template_for(connection: Option<&str>) -> String {
    let conn = connection.unwrap_or("my-database");
    format!(
        r#"//! Describe what this macro does in one line.
//! key:
//! on_connect:

// Steps: connect, run_sql, save, save_query, open_terminal, run_shell,
// wait_for, prompt, set_var, get_var, notify, open_tab, assert.
// Dry run lists every step without running anything.

let db = connect("{conn}");
let r = run_sql(db, "select 1 as ok");
assert(r.count == 1, "the database answered");
notify(`{conn} is up: ${{r.count}} row`);
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_lines_at_the_top() {
        let m = parse_meta(
            "//! Morning check.\n//! key: Ctrl-Alt-1\n//! on_connect: prod-orders, staging\n\nlet x = 1;\n//! key: late",
        );
        assert_eq!(m.description.as_deref(), Some("Morning check."));
        assert_eq!(m.key.as_deref(), Some("ctrl-alt-1"));
        assert_eq!(m.on_connect, ["prod-orders", "staging"]);
        let empty = parse_meta(&template_for(None));
        assert_eq!(empty.key, None);
        assert!(empty.on_connect.is_empty());
    }

    #[test]
    fn lists_rhai_files_by_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("b-second.rhai"), "//! two").unwrap();
        std::fs::write(dir.path().join("A-first.rhai"), "").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "").unwrap();
        let names: Vec<String> = list(dir.path()).into_iter().map(|m| m.name).collect();
        assert_eq!(names, ["A-first", "b-second"]);
        assert!(list(&dir.path().join("missing")).is_empty());
    }
}
