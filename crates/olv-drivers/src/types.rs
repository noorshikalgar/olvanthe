use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

/// One cell value. Engine types map onto these few shapes; anything else
/// arrives as text.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("NULL"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Int(i) => write!(f, "{i}"),
            Value::Float(x) => write!(f, "{x}"),
            Value::Text(s) => f.write_str(s),
            Value::Bytes(b) => {
                f.write_str("0x")?;
                for byte in b.iter().take(32) {
                    write!(f, "{byte:02x}")?;
                }
                if b.len() > 32 {
                    write!(f, "… ({} bytes)", b.len())?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    /// Engine type name as the server reports it, e.g. `int8`, `TEXT`.
    pub type_name: String,
    /// Numbers are right-aligned in the grid.
    pub numeric: bool,
}

impl Column {
    pub fn new(name: impl Into<String>, type_name: impl Into<String>) -> Self {
        let type_name = type_name.into();
        let numeric = is_numeric_type(&type_name);
        Self {
            name: name.into(),
            type_name,
            numeric,
        }
    }
}

/// True for integer, float and decimal type names across engines.
pub fn is_numeric_type(type_name: &str) -> bool {
    let t = type_name.to_ascii_lowercase();
    [
        "int", "real", "float", "double", "numeric", "decimal", "money", "serial",
    ]
    .iter()
    .any(|k| t.contains(k))
        && !t.contains("interval")
        && !t.contains("point")
}

/// Receives a statement's output as it streams in.
pub trait ResultSink: Send {
    fn columns(&mut self, columns: Vec<Column>);
    /// Returns `false` to stop: the driver then cancels the statement.
    fn rows(&mut self, rows: Vec<Vec<Value>>) -> bool;
}

/// Collects everything in memory. Handy for tests and small queries.
#[derive(Debug, Default)]
pub struct CollectSink {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Value>>,
    /// Stop after this many rows, when set.
    pub limit: Option<usize>,
}

impl ResultSink for CollectSink {
    fn columns(&mut self, columns: Vec<Column>) {
        self.columns = columns;
    }
    fn rows(&mut self, rows: Vec<Vec<Value>>) -> bool {
        self.rows.extend(rows);
        match self.limit {
            Some(n) if self.rows.len() >= n => {
                self.rows.truncate(n);
                false
            }
            _ => true,
        }
    }
}

/// What a finished statement reports.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    /// Rows delivered to the sink.
    pub rows: u64,
    /// For INSERT, UPDATE, DELETE and similar.
    pub rows_affected: Option<u64>,
    pub elapsed: Duration,
    /// True when the sink asked to stop before the end.
    pub stopped_early: bool,
    /// A paged query paused with rows still waiting on the server: fetch
    /// them with [`Session::fetch_more`], or end it with
    /// [`Session::close_paged`].
    pub more: bool,
    /// Server notices and warnings raised while it ran.
    pub notices: Vec<String>,
}

/// Cancels the statement that is running on a session. Cheap to clone and
/// safe to call from any thread, including when nothing is running.
#[derive(Clone)]
pub struct CancelHandle(Arc<dyn Fn() + Send + Sync>);

impl CancelHandle {
    pub fn new(f: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }
    pub fn cancel(&self) {
        (self.0)()
    }
}

impl fmt::Debug for CancelHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CancelHandle")
    }
}

/// What a driver can do. The UI hides controls for missing capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub transactions: bool,
    pub cancel: bool,
    pub explain: bool,
    /// Schemas inside a database (PostgreSQL), not just tables (SQLite).
    pub schemas: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableKind {
    Table,
    View,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
    pub schema: Option<String>,
    pub name: String,
    pub kind: TableKind,
}

/// One column of a table or view, for autocomplete and the schema tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnRef {
    pub schema: Option<String>,
    pub table: String,
    pub name: String,
    pub data_type: String,
}

/// Who the server thinks we are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Role {
    pub name: String,
    /// Can bypass permissions (PostgreSQL superuser, MySQL SUPER).
    pub superuser: bool,
}

/// What the schema tree shows when a table is opened: loaded on demand.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableDetail {
    pub columns: Vec<ColumnInfo>,
    pub indexes: Vec<IndexInfo>,
    pub foreign_keys: Vec<ForeignKey>,
    /// CHECK constraints (none on SQLite: its catalog does not list them).
    pub checks: Vec<CheckInfo>,
    /// `COMMENT ON TABLE` / MySQL's table comment.
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckInfo {
    pub name: String,
    /// The condition as the server prints it, e.g. `(amount > 0)`.
    pub expr: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColumnInfo {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    /// The default as the server prints it, e.g. `nextval('s'::regclass)`.
    pub default: Option<String>,
    pub primary_key: bool,
    pub comment: Option<String>,
    /// MySQL's `EXTRA`: `auto_increment`, `on update CURRENT_TIMESTAMP`,
    /// `DEFAULT_GENERATED`, `VIRTUAL GENERATED`. A MODIFY COLUMN must say it
    /// again or the server drops it. `None` on the other engines.
    pub extra: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexInfo {
    pub name: String,
    /// Key columns in index order (expressions as the server prints them).
    pub columns: Vec<String>,
    pub unique: bool,
    pub primary: bool,
}

/// Size and rows of one table, as the server's statistics say: rows are an
/// estimate where the engine keeps one (no table is counted to get it).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableStats {
    pub rows: Option<u64>,
    /// Table data on disk, in bytes.
    pub data_bytes: Option<u64>,
    /// All its indexes on disk, in bytes.
    pub index_bytes: Option<u64>,
}

/// A foreign key on another table that points at the one asked about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incoming {
    pub table: TableRef,
    pub key: ForeignKey,
}

/// What a stored routine is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineKind {
    Function,
    Procedure,
    Aggregate,
    Window,
}

impl RoutineKind {
    pub fn label(self) -> &'static str {
        match self {
            RoutineKind::Function => "Function",
            RoutineKind::Procedure => "Procedure",
            RoutineKind::Aggregate => "Aggregate",
            RoutineKind::Window => "Window",
        }
    }
}

/// A stored function or procedure. Overloads (same name, other arguments)
/// are separate entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Routine {
    pub schema: Option<String>,
    pub name: String,
    /// The arguments as the server prints them: `amount numeric, region text`.
    pub args: String,
    /// What it returns (`void` / empty for a procedure).
    pub returns: String,
    pub kind: RoutineKind,
    pub language: String,
    /// The engine's own key to read it again (PostgreSQL: its oid).
    pub key: String,
    /// Made by an extension (PostGIS, pgcrypto): hidden by default.
    pub extension: bool,
    /// Immutable / Stable / Volatile where the engine says.
    pub volatility: Option<String>,
    /// Runs with its owner's rights, not the caller's.
    pub security_definer: bool,
    pub owner: Option<String>,
}

impl Routine {
    /// `name(args)`, the way people tell overloads apart.
    pub fn signature(&self) -> String {
        format!("{}({})", self.name, self.args)
    }
}

/// A trigger on a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerInfo {
    pub name: String,
    /// Before / After / Instead of.
    pub timing: String,
    /// `Insert, Update of status, Delete`.
    pub events: String,
    /// Row / Statement.
    pub level: String,
    /// The routine it calls, as shown (`audit.log_change()`), and its key.
    pub calls: Option<(String, String)>,
    pub enabled: bool,
    /// Its `CREATE TRIGGER` as the server prints it.
    pub source: String,
}

/// A role (user or group) and what it may do. Read-only: Olvanthe does not
/// edit roles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleInfo {
    pub name: String,
    pub can_login: bool,
    pub superuser: bool,
    pub create_db: bool,
    pub create_role: bool,
    pub member_of: Vec<String>,
    /// Most connections at once; `None` for no limit.
    pub conn_limit: Option<i64>,
    /// Password valid until, as the server prints it.
    pub valid_until: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    pub ref_schema: Option<String>,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Connect,
    Query,
    Cancelled,
}

/// A driver error, shaped for the results panel: engine code, message,
/// hint, and where in the statement it happened when the server says.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct DriverError {
    pub kind: ErrorKind,
    pub message: String,
    pub code: Option<String>,
    pub detail: Option<String>,
    pub hint: Option<String>,
    /// Character offset (0-based) into the statement.
    pub position: Option<usize>,
}

impl DriverError {
    pub fn connect(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Connect, message)
    }
    pub fn query(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Query, message)
    }
    pub fn cancelled() -> Self {
        Self::new(ErrorKind::Cancelled, "Cancelled")
    }
    fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            code: None,
            detail: None,
            hint: None,
            position: None,
        }
    }
}

/// Statements that can be paged: plain reads that return rows.
pub(crate) fn pageable(sql: &str) -> bool {
    let first = sql
        .trim_start()
        .split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(first.as_str(), "select" | "with" | "values" | "table") && olv_sql::is_read_only(sql)
}

/// What a name without a schema resolves against: PostgreSQL's schema
/// (`search_path`), MySQL's current database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Namespaces {
    pub kind: NamespaceKind,
    /// The one in use now (`None`: MySQL with no database chosen).
    pub current: Option<String>,
    /// Every one the user may switch to, sorted.
    pub all: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamespaceKind {
    Schema,
    Database,
}

/// How a session's bytes travel, for the status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// A file on this PC (SQLite).
    File,
    /// Not encrypted.
    Plain,
    /// Encrypted. `verified`: the server's certificate was checked.
    Tls { verified: bool },
}

/// A live connection. One statement runs at a time.
/// "INSTEAD OF" → "Instead of": catalog words as the app shows them.
pub(crate) fn sentence_case(s: &str) -> String {
    let lower = s.trim().to_lowercase();
    let mut c = lower.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

#[async_trait]
pub trait Session: Send {
    fn capabilities(&self) -> Capabilities;

    /// Whether the link to the server is encrypted.
    fn transport(&self) -> Transport {
        Transport::Plain
    }

    /// Runs one statement and streams its output into `sink`.
    async fn execute(
        &mut self,
        sql: &str,
        sink: &mut dyn ResultSink,
    ) -> Result<Summary, DriverError>;

    fn cancel_handle(&self) -> CancelHandle;

    async fn begin(&mut self) -> Result<(), DriverError>;
    async fn commit(&mut self) -> Result<(), DriverError>;
    async fn rollback(&mut self) -> Result<(), DriverError>;

    /// Before a statement inside an open transaction: a point to go back to
    /// if it fails, so one bad statement does not spoil the work before it.
    /// `true` when a point was set. Only PostgreSQL needs it: there one
    /// failed statement breaks the whole transaction.
    async fn statement_guard(&mut self) -> bool {
        false
    }

    /// After a guarded statement: keep it (`ok`) or undo just that one.
    async fn statement_guard_end(&mut self, ok: bool) {
        let _ = ok;
    }

    /// Tables and views, for the schema tree and autocomplete.
    async fn list_tables(&mut self) -> Result<Vec<TableRef>, DriverError>;

    /// Columns, keys and indexes of one table, when the tree opens it.
    async fn describe_table(&mut self, table: &TableRef) -> Result<TableDetail, DriverError>;

    /// The statements that create one table or view, ready to run: the
    /// server's own text where it has one, else built from the catalogs.
    /// Each ends with `;`; statements are apart by a blank line. Foreign
    /// keys come last, so tables that point at each other still load.
    async fn table_ddl(&mut self, table: &TableRef) -> Result<String, DriverError> {
        let _ = table;
        Err(DriverError::query(
            "This database cannot show a table's DDL.",
        ))
    }

    /// Rows and sizes from the server's statistics, for every table it
    /// lists (`only` narrows it to one). Empty where the engine keeps none.
    async fn table_stats(
        &mut self,
        only: Option<&TableRef>,
    ) -> Result<Vec<(TableRef, TableStats)>, DriverError> {
        let _ = only;
        Ok(Vec::new())
    }

    /// Foreign keys on other tables that point at `table`.
    async fn referencing(&mut self, table: &TableRef) -> Result<Vec<Incoming>, DriverError> {
        let _ = table;
        Ok(Vec::new())
    }

    /// Every table and view with its columns, keys and indexes, for the ER
    /// diagram (checks and comments left out). The default asks table by
    /// table; engines with catalogs read it in a few statements.
    async fn schema_model(&mut self) -> Result<Vec<(TableRef, TableDetail)>, DriverError> {
        let tables = self.list_tables().await?;
        let mut out = Vec::with_capacity(tables.len());
        for t in tables {
            let d = self.describe_table(&t).await?;
            out.push((t, d));
        }
        Ok(out)
    }

    /// Which tables each view reads, as (view, table) pairs, for the
    /// diagram's dashed lines. Empty where the engine does not say.
    async fn view_reads(&mut self) -> Result<Vec<(TableRef, TableRef)>, DriverError> {
        Ok(Vec::new())
    }

    /// Stored functions and procedures. `None`: the engine has none.
    async fn routines(&mut self) -> Result<Option<Vec<Routine>>, DriverError> {
        Ok(None)
    }

    /// The `CREATE` text of one routine. `None`: this login may not read it.
    async fn routine_source(&mut self, routine: &Routine) -> Result<Option<String>, DriverError> {
        let _ = routine;
        Ok(None)
    }

    /// Triggers that call `routine`, as (table, trigger name).
    async fn routine_callers(&mut self, routine: &Routine) -> Result<Vec<(TableRef, String)>, DriverError> {
        let _ = routine;
        Ok(Vec::new())
    }

    /// Triggers on `table`. `None`: the engine has no triggers.
    async fn triggers(&mut self, table: &TableRef) -> Result<Option<Vec<TriggerInfo>>, DriverError> {
        let _ = table;
        Ok(None)
    }

    /// Roles and users. `None`: the engine has no users (SQLite).
    async fn roles(&mut self) -> Result<Option<Vec<RoleInfo>>, DriverError> {
        Ok(None)
    }

    /// Every column of every table and view, in table then column order.
    async fn list_columns(&mut self) -> Result<Vec<ColumnRef>, DriverError>;

    /// Server name and version, e.g. `PostgreSQL 16.4`.
    async fn server_version(&mut self) -> Result<String, DriverError>;

    /// The role this session runs as; `None` where the engine has no users.
    async fn whoami(&mut self) -> Result<Option<Role>, DriverError> {
        Ok(None)
    }

    /// Runs a statement but stops after about `page` rows when it reads,
    /// keeping the rest waiting on the server ([`Summary::more`]). Engines
    /// without paging run it whole, as [`Session::execute`] does.
    async fn execute_paged(
        &mut self,
        sql: &str,
        page: usize,
        sink: &mut dyn ResultSink,
    ) -> Result<Summary, DriverError> {
        let _ = page;
        self.execute(sql, sink).await
    }

    /// The next `n` rows of the paused query. [`Summary::more`] says
    /// whether any are left after these.
    async fn fetch_more(
        &mut self,
        n: usize,
        sink: &mut dyn ResultSink,
    ) -> Result<Summary, DriverError> {
        let _ = (n, sink);
        Err(DriverError::query(
            "That query has finished: run it again to see more rows.",
        ))
    }

    /// Ends the paused query, if there is one. Any other statement ends it
    /// too.
    async fn close_paged(&mut self) -> Result<(), DriverError> {
        Ok(())
    }

    /// The schemas (or databases) this session can switch to, and the one in
    /// use. `None` where the engine has no such thing (SQLite).
    async fn namespaces(&mut self) -> Result<Option<Namespaces>, DriverError> {
        Ok(None)
    }

    /// Makes `name` the one unqualified names resolve against. Ends a paused
    /// query first.
    async fn use_namespace(&mut self, name: &str) -> Result<(), DriverError> {
        let _ = name;
        Err(DriverError::query(
            "This database has no schemas to switch.",
        ))
    }
}

/// Statements as one script: each ends with `;`, a blank line between.
pub fn join_statements(parts: impl IntoIterator<Item = String>) -> String {
    parts
        .into_iter()
        .map(|p| {
            let p = p.trim().trim_end_matches(';').trim_end().to_string();
            format!("{p};")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_type_detection() {
        for t in [
            "int8",
            "INTEGER",
            "numeric(10,2)",
            "float8",
            "DOUBLE PRECISION",
            "bigserial",
        ] {
            assert!(is_numeric_type(t), "{t}");
        }
        for t in ["text", "interval", "timestamptz", "bool", "point"] {
            assert!(!is_numeric_type(t), "{t}");
        }
    }

    #[test]
    fn bytes_display_is_short() {
        let v = Value::Bytes(vec![0xab; 40]);
        assert!(v.to_string().starts_with("0xabab"));
        assert!(v.to_string().ends_with("(40 bytes)"));
    }

    #[test]
    fn collect_sink_respects_limit() {
        let mut s = CollectSink {
            limit: Some(3),
            ..Default::default()
        };
        assert!(s.rows(vec![vec![Value::Int(1)], vec![Value::Int(2)]]));
        assert!(!s.rows(vec![vec![Value::Int(3)], vec![Value::Int(4)]]));
        assert_eq!(s.rows.len(), 3);
    }
}
