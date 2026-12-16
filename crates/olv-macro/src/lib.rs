//! Macros (PRD 5.8): small Rhai scripts that drive databases and terminals
//! together, step by step, with a run log.
//!
//! A macro names connections and SSH hosts; it never sees a password
//! (MA-6). Everything it does goes through a [`Host`], which the app
//! implements: the host checks read-only connections and asks before the
//! first write on Prod (MA-5). The script runs on its own thread; each step
//! blocks it until the host answers, and [`Stop`] ends it between steps or
//! while it waits.

mod dry;
mod files;
mod run;
mod template;

pub use dry::{dry_run, DryStep, StepKind};
pub use files::{list, parse_meta, template_for, MacroFile, Meta};
pub use run::{run, Outcome};
pub use template::expand_path;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub use olv_drivers::{Column, Value};
pub use olv_grid::export::Format;

/// `run_sql` keeps at most this many rows in memory. More would be a
/// report: `export_query` streams any size to a file.
pub const ROW_CAP: usize = 100_000;

/// How long `wait_for` waits when the script gives no timeout.
pub const WAIT_DEFAULT_SECS: f64 = 30.0;

/// A database connection the macro opened, by name.
#[derive(Clone, Debug, PartialEq)]
pub struct ConnId {
    pub id: u64,
    pub name: String,
    /// For the run log, e.g. "PostgreSQL 16 · Prod".
    pub summary: String,
}

/// A terminal tab the macro opened.
#[derive(Clone, Debug, PartialEq)]
pub struct TermId {
    pub id: u64,
    pub name: String,
}

/// What `run_sql` returns.
#[derive(Debug, Default)]
pub struct RowsData {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Value>>,
    /// For INSERT / UPDATE / DELETE.
    pub affected: Option<u64>,
    /// More rows than [`ROW_CAP`] came back; only the first ones are kept.
    pub truncated: bool,
}

/// A result as the script holds it: cheap to copy around.
#[derive(Clone, Debug)]
pub struct Rows(pub Arc<RowsData>);

/// The app side of a macro: every call blocks until it is done.
pub trait Host: Send + Sync + 'static {
    fn connect(&self, name: &str) -> Result<ConnId, String>;
    /// Runs one statement. The host refuses writes on read-only
    /// connections and asks the user before the first write on Prod.
    fn run_sql(&self, conn: &ConnId, sql: &str) -> Result<RowsData, String>;
    /// Streams a read straight to a file; returns the rows written.
    fn export_query(
        &self,
        conn: &ConnId,
        sql: &str,
        format: Format,
        path: &Path,
    ) -> Result<u64, String>;
    /// A terminal tab: a saved SSH host by name, or "local" for a shell.
    fn open_terminal(&self, name: &str) -> Result<TermId, String>;
    fn term_write(&self, term: &TermId, text: &str) -> Result<(), String>;
    /// A place in the terminal's output to read from later.
    fn term_mark(&self, term: &TermId) -> Result<u64, String>;
    /// The terminal's text from `mark` to the end.
    fn term_text_since(&self, term: &TermId, mark: u64) -> Result<String, String>;
    /// Asks the user; `None` when they cancel.
    fn prompt(&self, question: &str, default: &str) -> Result<Option<String>, String>;
    fn notify(&self, text: &str);
    /// Shows rows in a new tab.
    fn open_tab(&self, rows: &Rows, title: &str) -> Result<(), String>;
}

/// The stop switch: the run log's Stop button, or Ctrl+.
#[derive(Clone, Default, Debug)]
pub struct Stop(Arc<AtomicBool>);

impl Stop {
    pub fn stop(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
    pub fn stopped(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Step status in the run log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Running,
    Ok,
    Failed,
    Stopped,
}

/// What the run log shows, as it happens.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// A step started.
    Step {
        index: usize,
        name: &'static str,
        detail: String,
        line: Option<usize>,
    },
    /// The step `index` ended.
    StepDone {
        index: usize,
        status: Status,
        ms: u64,
        output: String,
    },
    /// The script's own `print`.
    Print(String),
}

/// Thousands with commas, as the app writes counts.
pub(crate) fn count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// "1 row", "12 rows".
pub(crate) fn rows_word(n: u64) -> String {
    format!("{} row{}", count(n), if n == 1 { "" } else { "s" })
}

/// Export formats by the names a script uses.
pub fn format_named(name: &str) -> Result<Format, String> {
    match name.to_ascii_lowercase().as_str() {
        "csv" => Ok(Format::Csv),
        "tsv" => Ok(Format::Tsv),
        "json" => Ok(Format::Json),
        "ndjson" | "jsonl" => Ok(Format::Ndjson),
        "md" | "markdown" => Ok(Format::Markdown),
        other => Err(format!(
            "unknown export format \"{other}\": use csv, tsv, json, ndjson or markdown"
        )),
    }
}
