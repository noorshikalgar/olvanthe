//! Query history: every statement that ran, newest last, one JSON object per
//! line in `history.jsonl`. Appending a line is cheap and a torn last line
//! (crash mid-write) only loses that line.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// Unix time, seconds.
    pub at: u64,
    pub connection: Uuid,
    /// The name at the time it ran (the connection may be renamed or gone).
    pub connection_name: String,
    pub sql: String,
    pub ok: bool,
    /// Rows returned or affected, when it succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u64>,
    pub ms: u64,
}

impl HistoryEntry {
    pub fn now(connection: Uuid, connection_name: &str, sql: &str) -> Self {
        Self {
            at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            connection,
            connection_name: connection_name.to_owned(),
            // One spelling per statement, with or without the closing `;`.
            sql: sql.trim().trim_end_matches(';').trim_end().to_owned(),
            ok: true,
            rows: None,
            ms: 0,
        }
    }
}

pub struct History {
    /// Empty: in memory only.
    path: PathBuf,
    entries: Vec<HistoryEntry>,
}

/// Entries kept; the file is rewritten to this size once it grows past
/// `LIMIT + SLACK`, so trimming is rare.
pub const LIMIT: usize = 5000;
const SLACK: usize = 500;

impl History {
    pub fn memory() -> Self {
        Self {
            path: PathBuf::new(),
            entries: Vec::new(),
        }
    }

    /// Reads the file; a missing file is an empty history and bad lines are
    /// skipped (never an error: history must not stop the app starting).
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let mut entries: Vec<HistoryEntry> = Vec::new();
        if let Ok(text) = fs::read_to_string(&path) {
            for line in text.lines().filter(|l| !l.trim().is_empty()) {
                if let Ok(e) = serde_json::from_str::<HistoryEntry>(line) {
                    push_collapsed(&mut entries, e);
                }
            }
        }
        let mut h = Self { path, entries };
        if h.entries.len() > LIMIT {
            let _ = h.compact();
        }
        h
    }

    pub fn entries(&self) -> &[HistoryEntry] {
        &self.entries
    }

    /// Adds a statement. Statements that carry a password are not kept, and
    /// running the same statement again on the same connection updates the
    /// last entry instead of adding a twin.
    pub fn record(&mut self, entry: HistoryEntry) -> io::Result<()> {
        if entry.sql.is_empty() || is_sensitive(&entry.sql) {
            return Ok(());
        }
        let line = serde_json::to_string(&entry).map_err(io::Error::other)?;
        push_collapsed(&mut self.entries, entry);
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        writeln!(f, "{line}")?;
        if self.entries.len() > LIMIT + SLACK {
            self.compact()?;
        }
        Ok(())
    }

    /// Newest first. Every word of `query` must appear in the SQL or the
    /// connection name (any case); `connection` keeps one connection only.
    pub fn search(&self, query: &str, connection: Option<Uuid>) -> Vec<&HistoryEntry> {
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        self.entries
            .iter()
            .rev()
            .filter(|e| connection.is_none_or(|c| e.connection == c))
            .filter(|e| {
                if words.is_empty() {
                    return true;
                }
                let hay = format!("{}\n{}", e.sql, e.connection_name).to_lowercase();
                words.iter().all(|w| hay.contains(w.as_str()))
            })
            .collect()
    }

    pub fn clear(&mut self) -> io::Result<()> {
        self.entries.clear();
        if self.path.as_os_str().is_empty() || !self.path.exists() {
            return Ok(());
        }
        fs::remove_file(&self.path)
    }

    /// Keeps the newest `LIMIT` entries; written to a temp file and renamed,
    /// so a crash leaves the old file whole.
    fn compact(&mut self) -> io::Result<()> {
        let drop = self.entries.len().saturating_sub(LIMIT);
        self.entries.drain(..drop);
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        let mut text = String::new();
        for e in &self.entries {
            text.push_str(&serde_json::to_string(e).map_err(io::Error::other)?);
            text.push('\n');
        }
        let tmp = self.path.with_extension("jsonl.tmp");
        fs::write(&tmp, text)?;
        fs::rename(&tmp, &self.path)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn push_collapsed(entries: &mut Vec<HistoryEntry>, e: HistoryEntry) {
    match entries.last_mut() {
        Some(last) if last.sql == e.sql && last.connection == e.connection => *last = e,
        _ => entries.push(e),
    }
}

/// True for statements that set or carry a password: they stay out of the
/// history file.
pub fn is_sensitive(sql: &str) -> bool {
    let s = sql.to_lowercase();
    [
        "password",
        // MongoDB: db.createUser({ user: "x", pwd: "..." })
        "pwd",
        "identified by",
        "secret",
        "access_key",
        "private_key",
    ]
    .iter()
    .any(|w| s.contains(w))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(conn: Uuid, sql: &str) -> HistoryEntry {
        HistoryEntry::now(conn, "lab", sql)
    }

    #[test]
    fn survives_a_restart_and_searches_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let mut h = History::load(&path);
        h.record(entry(a, "select * from orders")).unwrap();
        h.record(entry(b, "select count(*) from users")).unwrap();
        h.record(entry(a, "delete from orders where id = 3"))
            .unwrap();

        let h = History::load(&path);
        let all: Vec<_> = h.search("", None).iter().map(|e| e.sql.as_str()).collect();
        assert_eq!(
            all,
            [
                "delete from orders where id = 3",
                "select count(*) from users",
                "select * from orders"
            ]
        );
        let found: Vec<_> = h
            .search("ORDERS select", None)
            .iter()
            .map(|e| e.sql.as_str())
            .collect();
        assert_eq!(found, ["select * from orders"]);
        assert_eq!(h.search("", Some(b)).len(), 1);
    }

    #[test]
    fn a_rerun_updates_instead_of_duplicating() {
        let mut h = History::memory();
        let a = Uuid::new_v4();
        h.record(entry(a, "select 1")).unwrap();
        let mut again = entry(a, "select 1");
        again.ok = false;
        h.record(again).unwrap();
        assert_eq!(h.entries().len(), 1);
        assert!(!h.entries()[0].ok);
    }

    #[test]
    fn passwords_never_reach_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let mut h = History::load(&path);
        h.record(entry(
            Uuid::new_v4(),
            "ALTER USER app WITH PASSWORD 'hunter2'",
        ))
        .unwrap();
        h.record(entry(Uuid::new_v4(), "create user x identified by 'pw'"))
            .unwrap();
        h.record(entry(
            Uuid::new_v4(),
            "db.createUser({ user: \"app\", pwd: \"hunter2\", roles: [] })",
        ))
        .unwrap();
        assert!(h.entries().is_empty());
        assert!(!path.exists() || !fs::read_to_string(&path).unwrap().contains("hunter2"));
    }

    #[test]
    fn a_torn_line_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let mut h = History::load(&path);
        h.record(entry(Uuid::new_v4(), "select 1")).unwrap();
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        write!(f, "{{\"at\": 1, \"conn").unwrap();
        assert_eq!(History::load(&path).entries().len(), 1);
    }

    #[test]
    fn grows_only_to_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let mut h = History::load(&path);
        let a = Uuid::new_v4();
        for i in 0..LIMIT + SLACK + 1 {
            h.record(entry(a, &format!("select {i}"))).unwrap();
        }
        assert_eq!(h.entries().len(), LIMIT);
        assert_eq!(h.entries()[0].sql, format!("select {}", SLACK + 1));
        assert_eq!(History::load(&path).entries().len(), LIMIT);
    }
}
