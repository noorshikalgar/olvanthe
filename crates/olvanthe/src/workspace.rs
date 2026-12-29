//! The main window: title bar, activity bar, connections and schema panel,
//! SQL editor with its toolbar, the output panel (Results, Messages,
//! Execution log) and the status bar.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::highlighter::{Diagnostic, DiagnosticSeverity};
use gpui_kit::component::input::{
    Editor, EditorState, GutterDecoration, GutterDecorationCollection, Input, InputEvent,
    InputState, RangeDecoration, RangeDecorationCollection, RangeDecorationStyle,
};
use gpui_kit::component::menu::{ContextMenuExt, DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::table::{DataTable, TableEvent, TableState};
use gpui_kit::component::{
    h_flex, h_resizable, resizable_panel, v_flex, v_resizable, Disableable, Icon, Selectable,
    Sizable, TitleBar,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use olv_core::{
    CommitMode, ConnectionConfig, ConnectionStore, Engine, Environment, KeyringSecrets,
    SecretStore, TlsMode, TlsSettings,
};
use olv_drivers::{
    CancelHandle, Column, DriverError, ErrorKind, ResultSink, Session, Summary, TableRef,
    Transport, Value,
};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::actions::*;
use crate::cli;
use crate::plain_errors;
use crate::colors::type_scale as ts;
use crate::grid::ResultDelegate;
use crate::io::{self, Mailbox};
use crate::terminal_view::TerminalView;
use crate::{colors, demo, icons};

/// Past this many bytes the editor stops wrapping long lines (see
/// `fit_wrap_to_size`); it wraps again under the lower mark.
const NO_WRAP_ABOVE: usize = 200 * 1024;
const WRAP_AGAIN_BELOW: usize = 100 * 1024;

/// Rows kept in the grid for one statement. More stay on the server.
const FETCH_LIMIT: usize = 200_000;
/// Up to this many rows, a sort or filter runs at once (a few ms); above it,
/// off the UI thread.
const VIEW_INLINE_ROWS: usize = 20_000;
/// A paused query left alone this long is closed, so it does not hold a
/// transaction (and its locks) on the server.
pub(crate) const PAGE_IDLE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

type SharedSession = Arc<AsyncMutex<Box<dyn Session>>>;

/// An SSH port forward a connection runs through.
#[derive(Clone)]
struct Tunnel {
    forward: Arc<olv_ssh::LocalForward>,
    /// The SSH host's name, for the status bar and errors.
    host: String,
}

enum ConnState {
    Disconnected,
    Connecting,
    Connected {
        session: SharedSession,
        cancel: CancelHandle,
        version: String,
        /// Who we are on the server (shown in the status bar).
        role: Option<olv_drivers::Role>,
        /// Set when the connection goes through an SSH host. Dropping it
        /// closes the local port.
        tunnel: Option<Tunnel>,
        /// Encrypted or not, for the status bar.
        transport: Transport,
    },
    Failed(String),
}

enum RunState {
    Idle,
    /// `cancelling` once Cancel is pressed: a remote server can take a few
    /// seconds to stop (Postgres cancels over a second connection).
    Running {
        started: Instant,
        cancelling: bool,
    },
    Done(Summary),
    Failed(DriverError),
}

/// What the side panel shows.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum SideView {
    Connections,
    History,
    Terminal,
    Tunnels,
    Macros,
}

#[derive(Clone, Copy, PartialEq)]
enum OutputTab {
    Results,
    Messages,
    Log,
}

#[derive(Clone, Copy, PartialEq)]
enum Level {
    Info,
    Warning,
    Error,
}

struct Message {
    level: Level,
    text: String,
}

struct LogEntry {
    sql: String,
    connection: String,
    ok: bool,
    detail: String,
}

/// A statement waiting for the danger guard to be confirmed.
struct PendingDanger {
    statements: Vec<String>,
    message: String,
    /// On Prod, the connection name must be typed here.
    confirm: Option<Entity<InputState>>,
    /// Holds focus on the banner when there is no input, so Enter and Esc work.
    focus: FocusHandle,
}

/// The result of "Test connection" in the dialog.
#[derive(Clone, Debug)]
pub(crate) enum ConnTest {
    Idle,
    Testing,
    Ok(String),
    Failed(String),
}

pub(crate) struct ConnectionForm {
    /// Editing this saved connection; `None` makes a new one.
    pub(crate) editing: Option<Uuid>,
    /// Editing, with a password in the keychain: an empty field keeps it.
    has_password: bool,
    pub(crate) engine: Engine,
    /// Paste a URL here to fill the fields below.
    pub(crate) url: Entity<InputState>,
    focus: FocusHandle,
    /// Where focus was before the dialog opened; it goes back there.
    before: Option<FocusHandle>,
    pub(crate) test: ConnTest,
    /// Bumped by each test and each edit: a result for older values is
    /// dropped when it arrives.
    test_run: u64,
    /// Any edit to what the test used clears its result.
    _edits: Vec<Subscription>,
    _url_changes: Subscription,
    /// Host, database, user and file edits keep the Name hint current.
    _name_hint: Vec<Subscription>,
    environment: Environment,
    /// Safety switches, all off for a new connection: the user picks them,
    /// the environment does not.
    read_only: bool,
    manual_commit: bool,
    confirm_by_name: bool,
    pub(crate) name: Entity<InputState>,
    pub(crate) host: Entity<InputState>,
    pub(crate) port: Entity<InputState>,
    pub(crate) database: Entity<InputState>,
    pub(crate) user: Entity<InputState>,
    pub(crate) password: Entity<InputState>,
    pub(crate) path: Entity<InputState>,
    /// For SSH hosts: how to sign in.
    ssh_auth: SshAuthChoice,
    /// For databases: the SSH host to tunnel through.
    via: Option<Uuid>,
    /// PostgreSQL and MySQL: how TLS is used, and its files.
    pub(crate) tls_mode: TlsMode,
    /// The user picked a mode (or a URL named one): Prod no longer
    /// changes it.
    tls_touched: bool,
    pub(crate) ca_file: Entity<InputState>,
    pub(crate) cert_file: Entity<InputState>,
    pub(crate) key_file: Entity<InputState>,
    /// The client key's passphrase (masked; kept in the keychain).
    pub(crate) key_passphrase: Entity<InputState>,
    error: Option<String>,
}

/// A yes/no question about something that cannot be undone.
pub(crate) struct ConfirmDialog {
    pub(crate) title: String,
    pub(crate) message: String,
    pub(crate) yes: &'static str,
    pub(crate) action: ConfirmAction,
    focus: FocusHandle,
    before: Option<FocusHandle>,
}

impl ConfirmDialog {
    /// The message is SQL: shown as code, with Copy SQL.
    fn shows_sql(&self) -> bool {
        matches!(self.action, ConfirmAction::SaveEdits | ConfirmAction::ApplyAlter { .. })
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum ConfirmAction {
    DeleteConnection(Uuid),
    DeleteTunnel(Uuid),
    /// Not destructive: asked only because terminals or tunnels would close.
    SwitchWorkspace(String),
    DeleteWorkspace(String),
    /// Point this tab at a Prod connection: asked once, Enter keeps it as is.
    SwitchToProd(Uuid),
    /// Save the grid's edits; the message is the SQL.
    SaveEdits,
    /// Run a Details tab's ALTER statements; the message is the SQL, the
    /// notes say what goes and how it runs.
    ApplyAlter {
        view: EntityId,
        prod: bool,
        notes: Vec<String>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SshAuthChoice {
    Password,
    Key,
    Agent,
}

enum RunEvent {
    Columns(Vec<Column>),
    Rows(Vec<Vec<Value>>),
    /// A further page of the paused query arrived (or failed).
    Fetched(Result<Summary, DriverError>),
    StatementDone {
        sql: String,
        result: Result<Summary, DriverError>,
        wrote: bool,
    },
    Finished,
}

/// One SQL tab: its editor, its own database session, and everything about
/// its last run. Tabs never share a session, so each has its own
/// transaction and can run while another does.
pub(crate) struct Doc {
    /// "Query 3", shown on the tab.
    title: String,
    /// A sort or filter of many rows is being worked out off the UI thread.
    pub(crate) sorting: bool,
    /// The query as the user wrote it, while the grid shows it run again
    /// with ORDER BY (a sort on the server).
    pub(crate) server_base: Option<String>,
    /// The column it is sorted by, named before the new rows' columns come.
    server_sort_name: Option<String>,
    /// Bumped by each sort or filter, so an older one finishing late is dropped.
    view_gen: u64,
    /// Schemas (PG) or databases (MySQL) of the connection, and the one in
    /// use; `None` for SQLite or before connecting.
    pub(crate) namespaces: Option<olv_drivers::Namespaces>,
    /// The script is big, so long lines scroll instead of wrapping.
    pub(crate) wrap_off: bool,
    /// The one the user picked in this tab, put back after a reconnect.
    namespace_pick: Option<String>,
    /// Bumped by each schema/database switch, so a tree reload that read
    /// the old default before the switch does not put it back after.
    namespace_gen: u64,
    active: Option<Uuid>,
    conn: ConnState,
    tables: Vec<TableRef>,
    /// Columns, indexes and keys of tables looked at, keyed by (schema,
    /// name); loaded on demand and reloaded after DDL.
    expanded: HashMap<TableKey, Detail>,
    /// Tables open in the tree (their columns show under them).
    open_tables: std::collections::HashSet<TableKey>,
    /// The table last clicked in the tree.
    selected_table: Option<TableKey>,
    /// Tree groups flipped from their default (Tables open, the rest closed).
    groups_open: std::collections::HashSet<String>,
    /// "Generate SQL" waiting for this table's columns.
    pending_generate: Option<(TableKey, sidebar::Generate)>,
    /// Tables and columns for autocomplete; shared with the editor's provider.
    schema: crate::completion::SharedSchema,
    editor: Entity<EditorState>,
    table: Entity<TableState<ResultDelegate>>,
    run: RunState,
    output_tab: OutputTab,
    messages: Vec<Message>,
    log: Vec<LogEntry>,
    commit_mode: CommitMode,
    tx_open: bool,
    tx_statements: usize,
    tx_since: Option<Instant>,
    pending: Option<PendingDanger>,
    value_panel: Option<ValuePanel>,
    pub(crate) filter_bar: Option<FilterBar>,
    /// A tab per statement that returned rows in the last run.
    result_tabs: Vec<ResultTab>,
    shown_result: usize,
    /// The read statement behind the grid, which Export runs again.
    result_sql: Option<String>,
    /// Why this result cannot be edited in the grid (footer), if it cannot.
    edit_note: Option<String>,
    /// Grid edits are being saved.
    saving: bool,
    /// The SELECT that Preview (Alt+Enter) ran; the results header says so
    /// while it is the result shown.
    preview_sql: Option<String>,
    /// The newest result has more rows waiting on the server (paged).
    more: bool,
    /// When the last page landed: a paused query idle for [`PAGE_IDLE`]
    /// is closed.
    page_at: Option<Instant>,
    _page_idle: Option<Task<()>>,
    _ticker: Option<Task<()>>,
    /// Where each statement of the current run starts in the editor (bytes).
    run_origins: Vec<Option<usize>>,
    /// Statements finished so far in the current run.
    run_index: usize,
    /// When the current (or last) run began: a script's total time.
    run_started: Option<Instant>,
    /// Editor offset of the last error the server located, for "Go to error".
    error_at: Option<usize>,
    /// What Ctrl+Enter would run right now, kept in step with the cursor.
    target: Option<(RunTarget, std::ops::Range<usize>)>,
    /// Gutter bar beside that range, so the user sees it before running.
    target_mark: GutterDecorationCollection,
    /// Brief fill over what just ran, so the user sees exactly what was sent.
    flash_mark: RangeDecorationCollection,
    flash_task: Option<Task<()>>,
    /// Line, column (1-based) and selected characters, for the editor footer.
    caret: (usize, usize, usize),
    /// Statements of the current run, so a dropped connection can offer them again.
    run_statements: Vec<String>,
    /// What was not run because the connection dropped; "Run again" sends it.
    lost_run: Option<Vec<String>>,
    /// Connection to open when the tab first comes to the front (tabs
    /// restored from the last session connect lazily).
    want: Option<Uuid>,
    _subs: Vec<Subscription>,
}

impl Doc {
    /// The tab's identity: its editor never changes.
    pub(crate) fn id(&self) -> EntityId {
        self.editor.entity_id()
    }

    /// Nothing typed and nothing running: safe to reuse for another connection.
    pub(crate) fn is_blank(&self, cx: &App) -> bool {
        self.editor.read(cx).value().trim().is_empty()
            && !matches!(self.run, RunState::Running { .. })
            && !self.tx_open
    }
}

pub struct Workspace {
    /// The SQL tab in front: its editor, connection, results and run.
    pub(crate) doc: Doc,
    /// The other SQL tabs, waiting.
    pub(crate) parked: Vec<Doc>,
    /// Numbers the next "Query N".
    next_query: usize,
    /// Pinned SQL tabs (terminals keep theirs in `term_info`).
    doc_pinned: std::collections::HashSet<EntityId>,
    focus: FocusHandle,
    store: ConnectionStore,
    secrets: Arc<dyn SecretStore>,
    pub(crate) palette: Option<Palette>,
    /// Side panel width and output panel height, kept across restarts.
    pub(crate) side_width: f32,
    /// The app's own memory use, refreshed every few seconds.
    pub(crate) memory: Option<u64>,
    /// A quiet confirmation in the status bar ("Copied 1 statement"),
    /// cleared after a few seconds.
    pub(crate) status_note: Option<SharedString>,
    status_note_task: Option<Task<()>>,
    pub(crate) output_height: f32,
    pub(crate) export_job: Option<ExportJob>,
    pub(crate) form: Option<ConnectionForm>,
    show_side: bool,
    side_view: SideView,
    /// Per terminal tab: origin and pin, keyed by the view's entity.
    term_info: HashMap<EntityId, TermInfo>,
    /// Most recently closed last.
    closed_tabs: Vec<(TermOrigin, String)>,
    /// Every statement that ran, kept across restarts (history.jsonl).
    history: olv_core::History,
    history_search: Entity<InputState>,
    /// Show every connection's history, not only the active one's.
    history_all: bool,
    show_output: bool,
    /// The results panel under a terminal tab: hidden unless asked for, so
    /// the shell gets the full height. Not saved.
    term_output: bool,
    /// `settings.toml`, next to `connections.toml`.
    settings_path: std::path::PathBuf,
    /// Sheet or islands: how the work area sits on the window.
    pub(crate) layout: olv_core::LayoutStyle,
    /// Rows a read shows first and per "Fetch next" (toolbar picker, saved).
    pub(crate) page_rows: usize,
    /// The tab strip's scroll, and which tab it last brought into view.
    tab_scroll: ScrollHandle,
    tab_scrolled_to: std::cell::Cell<Option<usize>>,
    /// Split right (`None`: one pane).
    pub(crate) split: Option<Split>,
    /// The other pane's tab strip scroll, and whether it is being drawn.
    tab_scroll_other: ScrollHandle,
    tab_scrolled_to_other: std::cell::Cell<Option<usize>>,
    pane_other: bool,
    /// Tunnels started this session, by id (stopped ones are absent).
    tunnel_runs: HashMap<Uuid, pages::TunnelRun>,
    tunnel_form: Option<pages::TunnelForm>,
    /// Settings, as a dialog over the window (like New connection).
    settings_dialog: Option<pages::SettingsDialog>,
    /// "Delete …?" waiting for an answer.
    pub(crate) confirm: Option<ConfirmDialog>,
    /// The connection switcher's list, while open.
    switcher: Option<sidebar::Switcher>,
    /// Narrows the schema tree to matching tables.
    schema_filter: Entity<InputState>,
    _schema_filter_changes: Subscription,
    /// The ER diagram over the window (DB-6), when open.
    pub(crate) diagram: Option<Entity<diagram_view::DiagramView>>,
    /// Where the user put tables on each database's diagram, kept while
    /// the app runs.
    diagram_moves: std::collections::HashMap<(Uuid, String), std::rc::Rc<std::cell::RefCell<crate::diagram::Moves>>>,
    /// The diagram's "Move tables" switch, the same for every map (off: a
    /// drag always moves the map).
    pub(crate) diagram_can_move: std::rc::Rc<std::cell::Cell<bool>>,
    /// Details asked for on a database no tab was connected to: the SQL tab
    /// opened for it, and what to show once it connects.
    details_after_connect: Option<(EntityId, details_tab::Target)>,
    /// Focus mode: the sidebar folds to the rail and only peeks, floating,
    /// when asked (rail icon or Ctrl+B). `show_side` then means "peeking".
    pub(crate) focus_mode: bool,
    /// Whether the sidebar was docked before focus mode, to put it back.
    side_before_focus: bool,
    peek_focus: FocusHandle,
    /// Main-area tabs: the SQL tab first, then terminals.
    tabs: Vec<MainTab>,
    /// Open SSH sessions, shared by terminal tabs and tunnels.
    ssh_pool: crate::ssh::SshPool,
    /// Where host keys are checked and saved.
    known_hosts: std::path::PathBuf,
    /// Looks a command-line client up (tests pass their own).
    find_cli: fn(&str) -> Option<std::path::PathBuf>,
    active_tab: usize,
    /// Briefly outlines a connection row (sidebar "show me").
    reveal: Option<Uuid>,
    /// Side tree rows flipped from their default open/closed state.
    pub(crate) side_toggled: std::collections::HashSet<String>,
    /// The database tree's virtual list, and the shape its heights are for.
    pub(crate) tree_list: ListState,
    pub(crate) tree_list_shape: std::cell::Cell<u64>,
    pub(crate) tree_list_query: std::cell::RefCell<String>,
    /// Databases the side lists but no tab uses: their tables, loaded once.
    pub(crate) side_browse: HashMap<Uuid, sidebar::Browse>,
    /// `session.toml`: restored at start, saved as the user works.
    session_path: std::path::PathBuf,
    /// `<data folder>/macros`: one `.rhai` file per macro.
    pub(crate) macros_dir: std::path::PathBuf,
    pub(crate) macro_list: Vec<olv_macro::MacroFile>,
    /// Shortcuts already bound, as (keys, macro name).
    macro_keys: Vec<(String, String)>,
    /// How each macro's last run ended, for the Macros page.
    macro_status: HashMap<String, olv_macro::Status>,
    /// A notice in the corner that goes by itself.
    toast: Option<String>,
    toast_gen: u64,
    /// The workspace list; this window shows its current one.
    workspaces: olv_core::Workspaces,
    ws_form: Option<workspaces_ui::WorkspaceForm>,
    save_task: Option<Task<()>>,
    /// Terminals and open tunnels of the other workspaces, still running,
    /// by workspace id. They come back when their workspace does.
    away: HashMap<String, workspaces_ui::Away>,
    /// The right-click menu on a grid cell, where it opened.
    pub(crate) cell_menu: Option<(Point<Pixels>, Entity<PopupMenu>, Subscription)>,
    /// The editor open over a grid cell (DB-2).
    pub(crate) cell_editor: Option<grid_edit_ui::CellEditor>,
    /// Re-reads the memory figure; dropped with this workspace's state, so
    /// a switch never leaves an old reader running.
    _memory_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

/// A row in the all-tabs list: index, title, whether it is the active one.
type TabEntry = (usize, String, bool);

/// Editor text is saved this long after the last keystroke.
/// What a new install shows in its first tab.
const DEMO_SQL: &str =
    "-- Ctrl+Enter runs the statement under the cursor; Ctrl+Shift+Enter runs them all.\n\
select status, count(*) as orders, round(sum(amount), 2) as total\n\
from orders\n\
group by status\n\
order by orders desc;\n\n\
select o.id, o.status, o.amount, c.email, o.created_at\n\
from orders o join customers c on c.id = o.customer_id\n\
order by o.id;\n";

pub const AUTOSAVE: std::time::Duration = std::time::Duration::from_secs(2);

/// Fixed chrome sizes the floating sidebar lines up with.
/// The rail: 32 px buttons with 6 px on each side, the same 6 px gap the
/// islands keep from each other and from the window edge.
const RAIL_W: f32 = 52.;
const TITLE_H: f32 = 40.;
const STATUS_H: f32 = 24.;

/// How long a status-bar note stays.
pub(crate) const NOTE_FOR: std::time::Duration = std::time::Duration::from_secs(3);


/// How long the "this ran" fill stays.
pub const FLASH: std::time::Duration = std::time::Duration::from_millis(450);

/// Line and UTF-16 column of a byte offset, as the editor counts them.
fn position_of(text: &str, offset: usize) -> gpui_kit::component::input::Position {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &text[..offset];
    let line = before.matches('\n').count() as u32;
    let col = before
        .rsplit('\n')
        .next()
        .unwrap_or("")
        .encode_utf16()
        .count() as u32;
    gpui_kit::component::input::Position::new(line, col)
}

/// End of the word starting at byte `at` (at least one character, so the
/// squiggle is always visible).
pub fn word_end(sql: &str, at: usize) -> usize {
    let at = at.min(sql.len());
    let rest = &sql[at..];
    let word = rest
        .char_indices()
        .find(|(_, c)| !(c.is_alphanumeric() || *c == '_' || *c == '.' || *c == '"'))
        .map_or(rest.len(), |(i, _)| i);
    let len = if word == 0 {
        rest.chars().next().map_or(0, char::len_utf8)
    } else {
        word
    };
    at + len
}

/// How long the tree may take to load before connecting goes on without it.
const SCHEMA_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// Tables and columns for the tree and autocomplete. Never waits forever: a
/// server (or a network path) that does not answer in time gives a reason
/// instead of an endless "Connecting…", and the stuck query is cancelled.
async fn load_schema(
    session: &mut dyn olv_drivers::Session,
    cancel: &olv_drivers::CancelHandle,
    wait: std::time::Duration,
) -> Result<(Vec<TableRef>, Vec<olv_drivers::ColumnRef>), String> {
    let tables = match tokio::time::timeout(wait, session.list_tables()).await {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => return Err(format!("the table list failed: {}", e.message)),
        Err(_) => {
            cancel.cancel();
            return Err(format!(
                "signed in, but the table list did not arrive in {} s. Small replies get \
                 through and big ones do not, which is usually a VPN or firewall dropping \
                 large packets",
                wait.as_secs()
            ));
        }
    };
    // Columns only feed autocomplete: missing them keeps the tree.
    let columns = match tokio::time::timeout(wait, session.list_columns()).await {
        Ok(c) => c.unwrap_or_default(),
        Err(_) => {
            cancel.cancel();
            Vec::new()
        }
    };
    Ok((tables, columns))
}

/// Groups columns under their tables for autocomplete.
fn build_schema(
    tables: &[TableRef],
    columns: Vec<olv_drivers::ColumnRef>,
    quote: olv_sql::QuoteStyle,
) -> olv_sql::complete::Schema {
    use olv_sql::complete::{Column, Schema, Table};
    let mut out: Vec<Table> = tables
        .iter()
        .map(|t| Table {
            schema: t.schema.clone(),
            name: t.name.clone(),
            view: t.kind == olv_drivers::TableKind::View,
            columns: Vec::new(),
        })
        .collect();
    for c in columns {
        if let Some(t) = out
            .iter_mut()
            .find(|t| t.name == c.table && t.schema == c.schema)
        {
            t.columns.push(Column {
                name: c.name,
                data_type: c.data_type,
            });
        }
    }
    Schema { tables: out, quote }
}

/// What a plain Run executes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunTarget {
    Selection,
    Statement,
}

/// The selection if there is one, else the statement under the cursor.
/// Ranges are trimmed byte ranges into `text`.
pub fn run_target(
    text: &str,
    cursor: usize,
    selection: std::ops::Range<usize>,
) -> Option<(RunTarget, std::ops::Range<usize>)> {
    if selection.start < selection.end && selection.end <= text.len() {
        let raw = &text[selection.clone()];
        let start = selection.start + (raw.len() - raw.trim_start().len());
        let end = selection.end - (raw.len() - raw.trim_end().len());
        return (start < end).then_some((RunTarget::Selection, start..end));
    }
    olv_sql::statement_at(text, cursor).map(|s| (RunTarget::Statement, s.range))
}

/// Split right: two panes side by side, each with its own tabs, address bar
/// and results. The front tab (`active_tab`, `doc`) is in the focused pane.
#[derive(Clone)]
pub(crate) struct Split {
    /// Tabs that live in the right pane; the rest are on the left.
    right: HashSet<EntityId>,
    /// Every tab seen, so a new one joins the pane the user is in.
    known: HashSet<EntityId>,
    /// Whether the keyboard is in the right pane.
    focus_right: bool,
    /// The other pane's front tab.
    other: EntityId,
}

enum MainTab {
    /// A SQL tab, by its Doc id.
    Query(EntityId),
    Terminal(Entity<TerminalView>),
    /// A macro file: editor, dry run and run log.
    Macro(Entity<MacroView>),
    /// One table or database, shown properly (L9).
    Details(Entity<details_tab::DetailsView>),
}

/// How a terminal tab was opened, so a closed one can be opened again.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TermOrigin {
    /// The default local shell.
    Shell,
    /// A connection's own CLI (psql, mysql, sqlite3).
    Cli(Uuid),
    /// A shell on a saved SSH host.
    Ssh(Uuid),
    /// A closed SQL tab: its text and connection come back with it.
    Query {
        connection: Option<Uuid>,
        text: String,
    },
}

pub(crate) struct TermInfo {
    pub(crate) origin: TermOrigin,
    pub(crate) pinned: bool,
    /// A database shell through an SSH host keeps its port forward open
    /// while the tab is.
    pub(crate) tunnel: Option<Arc<olv_ssh::LocalForward>>,
}

/// Every command the palette offers, in the order shown when nothing is
/// typed (most used first). Shortcuts are looked up from the key map, so
/// they are always the real ones.
pub(crate) fn commands() -> Vec<(&'static str, Box<dyn Action>)> {
    vec![
        ("Run statement under the cursor", Box::new(RunStatement)),
        ("Run all statements", Box::new(RunScript)),
        (
            "Preview rows an UPDATE or DELETE would change",
            Box::new(PreviewAffectedRows),
        ),
        ("Cancel running query", Box::new(CancelQuery)),
        ("Commit transaction", Box::new(Commit)),
        ("Roll back transaction", Box::new(Rollback)),
        (
            "Switch auto-commit / manual commit",
            Box::new(ToggleCommitMode),
        ),
        ("Focus SQL editor", Box::new(FocusEditor)),
        ("Show query history", Box::new(ShowHistory)),
        ("Show cell value (JSON, hex)", Box::new(ShowValue)),
        ("Filter results", Box::new(FilterResults)),
        ("Copy selected cell", Box::new(CopyCell)),
        ("Copy selected row (tab-separated)", Box::new(CopyRow)),
        ("Export results as CSV", Box::new(ExportCsv)),
        ("Export results as JSON", Box::new(ExportJson)),
        ("Export results as SQL INSERTs", Box::new(ExportSql)),
        ("Export results as TSV (tab-separated)", Box::new(ExportTsv)),
        (
            "Export results as JSON Lines (NDJSON)",
            Box::new(ExportNdjson),
        ),
        (
            "Export results as a Markdown table",
            Box::new(ExportMarkdown),
        ),
        ("Show or hide connections panel", Box::new(ToggleSidePanel)),
        ("Show or hide output panel", Box::new(ToggleOutputPanel)),
        ("Open details of the selected table", Box::new(ToggleDetails)),
        (
            "Focus mode: fold the sidebar to the rail",
            Box::new(ToggleFocus),
        ),
        ("New connection", Box::new(NewConnection)),
        ("Open settings", Box::new(OpenSettings)),
        ("Connect / reconnect", Box::new(Reconnect)),
        ("Disconnect", Box::new(Disconnect)),
        ("Copy connection URL", Box::new(CopyConnectionUrl)),
        ("Edit connection", Box::new(EditConnection)),
        (
            "Open connection in terminal (CLI)",
            Box::new(OpenInTerminal),
        ),
        ("New SQL editor", Box::new(NewSqlEditor)),
        ("New terminal", Box::new(NewTerminal)),
        ("Close tab", Box::new(CloseTab)),
        ("Reopen closed tab", Box::new(ReopenClosedTab)),
        ("Next tab", Box::new(NextTab)),
        ("Next theme", Box::new(ToggleTheme)),
        ("Theme: Dusk", Box::new(ThemeDusk)),
        ("Theme: Light", Box::new(ThemeLight)),
        ("Theme: Black Metal (Bathory)", Box::new(ThemeBathory)),
    ]
}

/// Indexes into `commands()` whose name has every typed word in it (any
/// order, any case); names starting with the query come first.
#[cfg(test)]
pub(crate) fn palette_matches(query: &str) -> Vec<usize> {
    let names: Vec<String> = commands().into_iter().map(|c| c.0.to_owned()).collect();
    matches_in(&names, query)
}

/// As [`palette_matches`], over any list of names.
pub(crate) fn matches_in(names: &[String], query: &str) -> Vec<usize> {
    let q = query.trim().to_lowercase();
    let words: Vec<&str> = q.split_whitespace().collect();
    let mut hits: Vec<(bool, usize)> = names
        .iter()
        .enumerate()
        .filter(|(_, name)| {
            let n = name.to_lowercase();
            words.iter().all(|w| n.contains(w))
        })
        .map(|(i, name)| (!name.to_lowercase().starts_with(&q), i))
        .collect();
    hits.sort();
    hits.into_iter().map(|(_, i)| i).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExportKind {
    Csv,
    Tsv,
    Json,
    Ndjson,
    Markdown,
    Sql,
}

impl ExportKind {
    /// Menu order and labels: the spreadsheet formats, then the data
    /// formats, then the ones for people and for loading back.
    pub(crate) const ALL: [(&'static str, ExportKind); 6] = [
        ("CSV", ExportKind::Csv),
        ("TSV (tab-separated)", ExportKind::Tsv),
        ("JSON", ExportKind::Json),
        ("JSON Lines (NDJSON)", ExportKind::Ndjson),
        ("Markdown table", ExportKind::Markdown),
        ("SQL INSERT statements", ExportKind::Sql),
    ];
}

/// What Export saves: the rows in the grid (what the user sees), or every
/// row, by running the query again on a second connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExportScope {
    Loaded,
    Rerun,
}

pub(crate) enum ExportState {
    Running,
    Done { rows: u64, secs: f64 },
    Failed(String),
}

/// One export at a time, on its own connection.
pub(crate) struct ExportJob {
    pub(crate) path: std::path::PathBuf,
    pub(crate) progress: olv_grid::export::Progress,
    pub(crate) state: ExportState,
}

/// The table a query reads from, for the INSERT name and the file name:
/// the first name after FROM, unless that is a subquery.
pub(crate) fn source_table(sql: &str) -> Option<String> {
    let lower = sql.to_ascii_lowercase();
    // "from" as a whole word (not "from_date").
    let at = lower.match_indices("from").find(|(i, _)| {
        let before = lower[..*i].chars().last();
        let after = lower[i + 4..].chars().next();
        !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
            && after.is_some_and(char::is_whitespace)
    })?;
    let mut rest = sql[at.0 + 4..].trim_start().chars().peekable();
    let mut parts: Vec<String> = Vec::new();
    loop {
        let mut part = String::new();
        match rest.peek().copied() {
            Some(open @ ('"' | '`' | '[')) => {
                let close = if open == '[' { ']' } else { open };
                rest.next();
                for c in rest.by_ref() {
                    if c == close {
                        break;
                    }
                    part.push(c);
                }
            }
            _ => {
                while let Some(&c) = rest.peek() {
                    if c.is_alphanumeric() || c == '_' || c == '$' {
                        part.push(c);
                        rest.next();
                    } else {
                        break;
                    }
                }
            }
        }
        if part.is_empty() {
            return None; // a subquery or nothing
        }
        parts.push(part);
        if rest.peek() == Some(&'.') {
            rest.next();
        } else {
            return Some(parts.join("."));
        }
    }
}

/// 1234567 → "1,234,567".
pub(crate) fn thousands(n: u64) -> String {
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

/// The words put before a statement to read its plan, per engine.
fn explain_prefix(engine: Option<Engine>) -> Option<&'static str> {
    match engine? {
        Engine::Postgres | Engine::Mysql | Engine::ClickHouse => Some("EXPLAIN "),
        Engine::Sqlite => Some("EXPLAIN QUERY PLAN "),
        _ => None,
    }
}

/// Default panel sizes, until the user drags them.
const SIDE_WIDTH: f32 = 260.;
/// Old default widths: a saved one was never chosen, so it becomes the new one.
const OLD_SIDE_WIDTHS: [f32; 2] = [280., 232.];
/// The narrowest the sidebar goes.
const SIDE_MIN: f32 = 180.;
const OUTPUT_HEIGHT: f32 = 360.;

/// One statement's result when a run returns several.
pub(crate) struct ResultTab {
    /// "orders", from the statement's FROM, else "result".
    pub(crate) name: String,
    /// The statement, so Export follows the shown tab.
    pub(crate) sql: String,
    /// Parked here while another tab is shown; `None` for the shown one
    /// (its rows live in the grid).
    pub(crate) set: Option<olv_grid::ResultSet>,
}

/// The filter row above the grid: which rows of the loaded result show.
pub(crate) struct FilterBar {
    pub(crate) input: Entity<InputState>,
    /// Data column; `None` = any column.
    pub(crate) col: Option<usize>,
    pub(crate) op: olv_grid::view::FilterOp,
    _changes: Subscription,
}

/// The value viewer beside the grid: one cell in full.
pub(crate) struct ValuePanel {
    pub(crate) row: usize,
    pub(crate) col: usize,
    pub(crate) mode: crate::value_view::Mode,
    pub(crate) wrap: bool,
}

pub(crate) struct Palette {
    pub(crate) input: Entity<InputState>,
    pub(crate) selected: usize,
    focus: FocusHandle,
    /// Where focus was, so the command acts there (editor, terminal…).
    before: Option<FocusHandle>,
}

/// Closed tabs remembered for Reopen.
const CLOSED_TABS: usize = 20;

/// Where new terminals start: the user's home folder.
fn dirs_home() -> Option<std::path::PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(Into::into)
}

impl Workspace {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut messages = Vec::new();
        let root = olv_core::config_dir().unwrap_or_else(|_| std::env::temp_dir());
        let current = olv_core::Workspaces::load(&root).current();
        let mut store = match ConnectionStore::load(
            olv_core::Workspaces::load(&root).connections_path(&current.id),
        ) {
            Ok(s) => s,
            Err(e) => {
                messages.push(Message {
                    level: Level::Error,
                    text: e.to_string(),
                });
                ConnectionStore::load(std::env::temp_dir().join("olvanthe-connections.toml"))
                    .expect("temp store")
            }
        };
        // The demo database only seeds the default workspace; a new one
        // starts empty.
        if current.is_default() {
            if let Some(dir) = store.path().parent().map(|p| p.to_path_buf()) {
                demo::ensure(&mut store, &dir);
            }
        }
        let mut this = Self::with_store_at(store, Arc::new(KeyringSecrets), root, window, cx);
        this.doc.messages.extend(messages);
        this
    }

    /// Builds the workspace over a given store and secret store, and opens
    /// the first connection. Tests pass a temporary store here.
    #[cfg(test)]
    pub fn with_store(
        store: ConnectionStore,
        secrets: Arc<dyn SecretStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let root = store
            .path()
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_default();
        Self::with_store_at(store, secrets, root, window, cx)
    }

    /// As `with_store`, with the app data folder given: settings and the
    /// workspace list live there, while the store's own folder holds this
    /// workspace's session and history.
    pub(crate) fn with_store_at(
        store: ConnectionStore,
        secrets: Arc<dyn SecretStore>,
        root: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let doc = Self::new_doc("Query 1".into(), DEMO_SQL, window, cx);
        let first = doc.id();
        let schema_filter = cx.new(|cx| InputState::new(window, cx).placeholder("Find a database or table"));
        let schema_filter_changes = cx.subscribe(&schema_filter, |_, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });
        let focus = cx.focus_handle();

        let mut this = Self {
            doc,
            parked: Vec::new(),
            next_query: 2,
            doc_pinned: Default::default(),
            focus,
            store,
            secrets,
            form: None,
            show_side: true,
            show_output: true,
            term_output: false,
            settings_path: std::path::PathBuf::new(),
            layout: olv_core::LayoutStyle::default(),
            page_rows: olv_core::DEFAULT_PAGE_ROWS,
            tab_scroll: ScrollHandle::new(),
            tab_scrolled_to: Default::default(),
            split: None,
            tab_scroll_other: ScrollHandle::new(),
            tab_scrolled_to_other: Default::default(),
            pane_other: false,
            tunnel_runs: HashMap::new(),
            tunnel_form: None,
            settings_dialog: None,
            confirm: None,
            switcher: None,
            schema_filter: schema_filter.clone(),
            _schema_filter_changes: schema_filter_changes,
            diagram: None,
            diagram_moves: Default::default(),
            diagram_can_move: Default::default(),
            details_after_connect: None,
            focus_mode: false,
            side_before_focus: true,
            peek_focus: cx.focus_handle(),
            tabs: vec![MainTab::Query(first)],
            reveal: None,
            side_toggled: Default::default(),
            tree_list: ListState::new(0, ListAlignment::Top, px(280.)),
            tree_list_shape: std::cell::Cell::new(0),
            tree_list_query: Default::default(),
            side_browse: Default::default(),
            session_path: std::path::PathBuf::new(),
            macros_dir: std::path::PathBuf::new(),
            macro_list: Vec::new(),
            macro_keys: Vec::new(),
            macro_status: HashMap::new(),
            toast: None,
            toast_gen: 0,
            workspaces: olv_core::Workspaces::load(&root),
            ws_form: None,
            save_task: None,
            away: HashMap::new(),
            cell_menu: None,
            cell_editor: None,
            _memory_task: None,
            _subscriptions: Vec::new(),
            side_view: SideView::Connections,
            palette: None,
            side_width: SIDE_WIDTH,
            memory: crate::memory::resident_bytes(),
            status_note: None,
            status_note_task: None,
            output_height: OUTPUT_HEIGHT,
            export_job: None,
            term_info: HashMap::new(),
            closed_tabs: Vec::new(),
            history: olv_core::History::memory(),
            history_search: cx.new(|cx| {
                InputState::new(window, cx).placeholder("Search history: words in any order")
            }),
            history_all: false,
            ssh_pool: crate::ssh::SshPool::default(),
            known_hosts: crate::ssh::default_known_hosts(),
            find_cli: cli::find_on_path,
            active_tab: 0,
        };
        this.settings_path = root.join("settings.toml");
        this.macros_dir = root.join("macros");
        let ws_dir = this
            .store
            .path()
            .parent()
            .map(|d| d.to_path_buf())
            .unwrap_or_default();
        this.session_path = ws_dir.join("session.toml");
        let settings = olv_core::Settings::load(&this.settings_path).unwrap_or_default();
        // Soft studio: the sidebar and the work area are always islands.
        // (A saved "sheet" from before the studio look is ignored.)
        this.layout = olv_core::LayoutStyle::Islands;
        this.page_rows = settings.page_rows();
        this.history = olv_core::History::load(ws_dir.join("history.jsonl"));

        // Pick up where the user left off.
        let saved = olv_core::SessionState::load(&this.session_path);
        this.show_side = saved.show_side;
        this.show_output = saved.show_output;
        this.side_width = saved
            .side_width
            .filter(|w| !OLD_SIDE_WIDTHS.contains(w))
            .unwrap_or(SIDE_WIDTH)
            .clamp(SIDE_MIN, 520.);
        this.output_height = saved
            .output_height
            .unwrap_or(OUTPUT_HEIGHT)
            .clamp(120., 900.);
        if !saved.tabs.is_empty() {
            this.restore_tabs(&saved, window, cx);
        } else if let Some(text) = &saved.editor_text {
            let cursor = position_of(text, saved.cursor);
            this.doc.editor.update(cx, |e, cx| {
                e.set_value(text.clone(), window, cx);
                e.set_cursor_position(cursor, window, cx);
            });
            this.fit_wrap_to_size(window, cx);
        }
        let search = this.history_search.clone();
        this._subscriptions.push(cx.subscribe_in(
            &search,
            window,
            |_, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            },
        ));
        // Memory in the status bar: re-read every 2 s, redraw on a 1 MB change.
        this._memory_task = Some(cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(2))
                .await;
            let now = crate::memory::resident_bytes();
            let alive = this.update(cx, |this, cx| {
                let moved = match (this.memory, now) {
                    (Some(a), Some(b)) => a.abs_diff(b) >= 1 << 20,
                    (a, b) => a != b,
                };
                if moved {
                    this.memory = now;
                    cx.notify();
                }
            });
            if alive.is_err() {
                break;
            }
        }));
        // Quitting saves right away.
        this._subscriptions.push(cx.on_app_quit(|this, cx| {
            this.save_task = None;
            this.save_session(cx);
            async {}
        }));

        // Start with the editor focused, so shortcuts work before any click.
        this.doc.editor.update(cx, |e, cx| e.focus(window, cx));
        // Reopen the last connection, else the first, so there is something
        // to query right away.
        let start = if saved.tabs.is_empty() {
            saved
                .last_connection
                .filter(|id| this.store.get(*id).is_some())
                .or_else(|| this.store.all().first().map(|c| c.id))
        } else {
            this.doc.want.take()
        };
        // Macros first: one may run when this connection connects.
        this.refresh_macros(cx);
        if let Some(id) = start.filter(|id| this.store.get(*id).is_some()) {
            this.connect(id, window, cx);
        }
        this
    }

    /// Runs `f` with tab `id` in front for a moment, so work that finishes
    /// in the background (a run, a connect) lands in the tab that started
    /// it. `None` when that tab was closed meanwhile.
    pub(crate) fn in_doc<R>(&mut self, id: EntityId, f: impl FnOnce(&mut Self) -> R) -> Option<R> {
        if self.doc.id() == id {
            return Some(f(self));
        }
        let ix = self.parked.iter().position(|d| d.id() == id)?;
        std::mem::swap(&mut self.doc, &mut self.parked[ix]);
        let out = f(self);
        // `f` must not switch tabs; find the slot again to be safe.
        let back = self
            .parked
            .iter()
            .position(|d| d.id() == self.doc.id())
            .unwrap_or(ix);
        std::mem::swap(&mut self.doc, &mut self.parked[back]);
        Some(out)
    }

    /// A fresh SQL tab with `text` in its editor.
    fn new_doc(title: String, text: &str, window: &mut Window, cx: &mut Context<Self>) -> Doc {
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("sql")
                .line_number(true)
                // A big script opens unwrapped (see `fit_wrap_to_size`).
                .soft_wrap(text.len() <= NO_WRAP_ABOVE)
                .default_value(text.to_owned())
        });
        let table = cx.new(|cx| {
            TableState::new(ResultDelegate::default(), window, cx)
                .cell_selectable(true)
                // A header click sorts instead.
                .col_selectable(false)
                .row_header(false)
        });
        let (target_mark, flash_mark) = editor.update(cx, |e, cx| {
            (
                e.create_gutter_decorations_collection(Vec::new(), cx),
                e.create_range_decorations_collection(Vec::new(), cx),
            )
        });
        let id = editor.entity_id();
        let ws = cx.entity().downgrade();
        table.update(cx, |t, _| {
            t.delegate_mut().on_sort = Some(std::rc::Rc::new(move |col, window, cx| {
                let _ = ws.update(cx, |this, cx| {
                    if this.doc.id() == id {
                        this.sort_column(col, window, cx);
                    }
                });
            }));
        });
        let schema = crate::completion::SharedSchema::default();
        editor.update(cx, |e, _| {
            e.lsp_mut().completion_provider =
                Some(std::rc::Rc::new(crate::completion::SqlCompletions {
                    schema: schema.clone(),
                }));
        });
        let id = editor.entity_id();
        let subs = vec![
            // Cursor moves and edits notify the editor; keep the run target in step.
            cx.observe(&editor, move |this, _, cx| {
                if this.doc.id() == id {
                    this.refresh_target(cx);
                }
            }),
            // Typing schedules an autosave; a big script stops wrapping. The
            // editor drops an error's squiggle on an edit but not its hover
            // box, so that goes here.
            cx.subscribe_in(
                &editor,
                window,
                |this, editor, ev: &InputEvent, window, cx| {
                    if matches!(ev, InputEvent::Change) {
                        editor.update(cx, |e, cx| e.clear_diagnostic_popover(cx));
                        this.fit_wrap_to_size(window, cx);
                        this.save_session_soon(window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &table,
                window,
                move |this, _, ev: &TableEvent, window, cx| {
                    if this.doc.id() != id {
                        return;
                    }
                    // Grid columns count the row number column; data ones do not.
                    let data = |c: &usize| crate::grid::data_col(*c);
                    match ev {
                        TableEvent::DoubleClickedCell(r, c) => {
                            if let Some(c) = data(c) {
                                // An editable result: type into the cell.
                                if this.can_edit(c, cx) {
                                    this.open_cell_editor(*r, c, window, cx)
                                } else {
                                    this.show_value_at(*r, c, cx)
                                }
                            }
                        }
                        TableEvent::RightClickedCell(r, c) => {
                            if let Some(c) = data(c) {
                                this.open_cell_menu(*r, c, window, cx)
                            }
                        }
                        // The open viewer follows the selection.
                        TableEvent::SelectCell(r, c) if this.doc.value_panel.is_some() => {
                            if let Some(c) = data(c) {
                                this.show_value_at(*r, c, cx)
                            }
                        }
                        _ => {}
                    }
                },
            ),
        ];
        Doc {
            title,
            active: None,
            conn: ConnState::Disconnected,
            tables: Vec::new(),
            expanded: HashMap::new(),
            open_tables: Default::default(),
            selected_table: None,
            namespaces: None,
            namespace_pick: None,
            namespace_gen: 0,
            wrap_off: text.len() > NO_WRAP_ABOVE,
            groups_open: Default::default(),
            pending_generate: None,
            schema,
            editor,
            table,
            run: RunState::Idle,
            output_tab: OutputTab::Results,
            messages: Vec::new(),
            log: Vec::new(),
            commit_mode: CommitMode::Auto,
            tx_open: false,
            tx_statements: 0,
            tx_since: None,
            pending: None,
            value_panel: None,
            filter_bar: None,
            result_tabs: Vec::new(),
            shown_result: 0,
            result_sql: None,
            edit_note: None,
            saving: false,
            sorting: false,
            server_base: None,
            server_sort_name: None,
            view_gen: 0,
            preview_sql: None,
            run_origins: Vec::new(),
            run_index: 0,
            run_started: None,
            error_at: None,
            target: None,
            target_mark,
            flash_mark,
            flash_task: None,
            caret: (1, 1, 0),
            run_statements: Vec::new(),
            more: false,
            page_at: None,
            _page_idle: None,
            lost_run: None,
            _ticker: None,
            want: None,
            _subs: subs,
        }
    }

    /// Saves the session after [`AUTOSAVE`] of quiet; each call restarts the wait.
    fn save_session_soon(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(AUTOSAVE).await;
            let _ = this.update(cx, |this, cx| this.save_session(cx));
        }));
    }

    fn save_session(&mut self, cx: &mut Context<Self>) {
        if self.session_path.as_os_str().is_empty() {
            return;
        }
        let tabs: Vec<olv_core::SavedTab> = self
            .query_docs()
            .map(|d| {
                let (text, cursor) = d
                    .editor
                    .read_with(cx, |e, _| (e.value().to_string(), e.cursor()));
                olv_core::SavedTab {
                    title: d.title.clone(),
                    connection: d.active.or(d.want),
                    text,
                    cursor,
                }
            })
            .collect();
        let front = self
            .query_docs()
            .position(|d| d.id() == self.doc.id())
            .unwrap_or(0);
        let state = olv_core::SessionState {
            tabs,
            front,
            last_connection: self.doc.active,
            editor_text: None,
            cursor: 0,
            show_side: if self.focus_mode {
                self.side_before_focus
            } else {
                self.show_side
            },
            show_output: self.show_output,
            side_width: Some(self.side_width),
            output_height: Some(self.output_height),
        };
        if let Err(e) = state.save(&self.session_path) {
            self.info(Level::Warning, format!("Could not save the session: {e}"));
        }
    }

    /// Brings back the SQL tabs of the last session. Only the front one
    /// connects now; the others connect when first shown.
    fn restore_tabs(
        &mut self,
        saved: &olv_core::SessionState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut docs: Vec<Doc> = saved
            .tabs
            .iter()
            .map(|t| {
                let mut d = Self::new_doc(t.title.clone(), &t.text, window, cx);
                let at = position_of(&t.text, t.cursor);
                d.editor
                    .update(cx, |e, cx| e.set_cursor_position(at, window, cx));
                d.want = t.connection.filter(|id| self.is_database(*id));
                d
            })
            .collect();
        self.next_query = saved
            .tabs
            .iter()
            .filter_map(|t| t.title.strip_prefix("Query ")?.parse::<usize>().ok())
            .max()
            .unwrap_or(0)
            + 1;
        self.tabs = docs.iter().map(|d| MainTab::Query(d.id())).collect();
        let front = saved.front.min(docs.len() - 1);
        self.doc = docs.remove(front);
        self.parked = docs;
        self.active_tab = front;
    }

    /// Every SQL tab's Doc, in tab order.
    fn query_docs(&self) -> impl Iterator<Item = &Doc> {
        self.tabs.iter().filter_map(|t| match t {
            MainTab::Query(id) => self.doc_ref(*id),
            MainTab::Terminal(_) | MainTab::Macro(_) | MainTab::Details(_) => None,
        })
    }

    pub(crate) fn doc_ref(&self, id: EntityId) -> Option<&Doc> {
        if self.doc.id() == id {
            Some(&self.doc)
        } else {
            self.parked.iter().find(|d| d.id() == id)
        }
    }

    /// Some SQL tab holds an open session on this connection.
    fn is_open(&self, id: Uuid) -> bool {
        std::iter::once(&self.doc)
            .chain(&self.parked)
            .any(|d| d.active == Some(id) && matches!(d.conn, ConnState::Connected { .. }))
    }

    fn active_config(&self) -> Option<&ConnectionConfig> {
        self.doc.active.and_then(|id| self.store.get(id))
    }

    fn info(&mut self, level: Level, text: impl Into<String>) {
        self.doc.messages.push(Message {
            level,
            text: text.into(),
        });
    }

    // ---- connections -------------------------------------------------------

    fn connect(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let doc_id = self.doc.id();
        let Some(config) = self.store.get(id).cloned() else {
            return;
        };
        // SQL tabs talk to databases; an SSH host has nothing to run SQL on.
        if config.engine == Engine::Ssh {
            return;
        }
        if self.doc.active == Some(id) && matches!(self.doc.conn, ConnState::Connected { .. }) {
            return;
        }
        if self.doc.tx_open {
            self.info(
                Level::Warning,
                "Commit or roll back the open transaction before switching connections.",
            );
            self.doc.output_tab = OutputTab::Messages;
            cx.notify();
            return;
        }
        if self.doc.active != Some(id) {
            self.doc.namespace_pick = None;
        }
        let pick = self.doc.namespace_pick.clone();
        self.doc.namespaces = None;
        self.doc.active = Some(id);
        self.doc.conn = ConnState::Connecting;
        self.doc.more = false;
        self.doc.tables.clear();
        self.doc.expanded.clear();
        self.doc.open_tables.clear();
        self.doc.selected_table = None;
        *self.doc.schema.borrow_mut() = Default::default();
        self.doc.commit_mode = config.commit_mode();
        let secrets = self.secrets.clone();
        let route = match olv_core::ssh_route(self.store.all(), &config) {
            Ok(r) => r,
            Err(why) => {
                self.info(Level::Error, why.clone());
                self.doc.conn = ConnState::Failed(why);
                cx.notify();
                return;
            }
        };
        let pool = self.ssh_pool.clone();
        let known_hosts = self.known_hosts.clone();
        let conn_name = config.name.clone();
        let pending = io::spawn(async move {
            // Through an SSH host: forward a free local port to the database
            // and point the driver at it.
            let (target, tunnel) =
                open_target(&config, &route, &*secrets, &pool, &known_hosts).await?;
            let connected = olv_drivers::connect(&target, &*secrets).await;
            let mut session = match connected {
                Ok(s) => s,
                Err(mut e) => {
                    // Name the tunnel when it is the likely cause.
                    if let Some(t) = &tunnel {
                        if let Some(why) = t.forward.last_error() {
                            e.message = format!("{why} (via {})", t.host);
                        }
                    }
                    return Err(e);
                }
            };
            let version = session.server_version().await.unwrap_or_default();
            let role = session.whoami().await.ok().flatten();
            // The tab's picked schema survives a reconnect. Before the tree
            // loads: on MySQL the database decides which tables it shows.
            if let Some(p) = &pick {
                let _ = session.use_namespace(p).await;
            }
            let namespaces = session.namespaces().await.ok().flatten();
            let cancel = session.cancel_handle();
            let transport = session.transport();
            let (tables, columns) = load_schema(&mut *session, &cancel, SCHEMA_WAIT)
                .await
                .map_err(DriverError::connect)?;
            Ok::<_, DriverError>((
                session, version, role, tables, columns, cancel, tunnel, namespaces, transport,
            ))
        });
        cx.spawn_in(window, async move |this, cx| {
            let executor = cx.background_executor().clone();
            let result = pending
                .wait(&executor)
                .await
                .map_err(DriverError::connect)
                .and_then(|r| r);
            let _ = this.update_in(cx, |this, window, cx| {
                let connected = this.in_doc(doc_id, |this| {
                    if this.doc.active != Some(id) {
                        return false; // the user picked another connection meanwhile
                    }
                    let ok = result.is_ok();
                    match result {
                        Ok((
                            session,
                            version,
                            role,
                            tables,
                            columns,
                            cancel,
                            tunnel,
                            ns,
                            transport,
                        )) => {
                            this.doc.namespaces = ns;
                            let quote = this.active_config().map_or(Default::default(), |c| {
                            crate::grid_edit::quote_style(c.engine)
                        });
                        *this.doc.schema.borrow_mut() = build_schema(&tables, columns, quote);
                            this.doc.tables = tables;
                            this.doc.conn = ConnState::Connected {
                                session: Arc::new(AsyncMutex::new(session)),
                                cancel,
                                version,
                                role,
                                tunnel,
                                transport,
                            };
                        }
                        Err(e) => {
                            // Logged in Messages; the banner over the editor
                            // says it plainly, with Retry and Edit.
                            this.info(Level::Error, format!("Could not connect: {}", e.message));
                            this.doc.conn = ConnState::Failed(e.message);
                        }
                    }
                    cx.notify();
                    ok
                });
                // Macros set to run when this connection connects.
                if connected == Some(true) {
                    this.macros_on_connect(&conn_name, window, cx);
                }
                // Details waiting for this tab to connect (or to fail).
                if this.details_after_connect.as_ref().is_some_and(|(d, _)| *d == doc_id) {
                    let (_, target) = this.details_after_connect.take().unwrap();
                    if connected == Some(true) && this.doc.id() == doc_id {
                        this.open_details(target, window, cx);
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn refresh_tables(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let doc_id = self.doc.id();
        let ConnState::Connected { session, .. } = &self.doc.conn else {
            return;
        };
        let session = session.clone();
        let gen = self.doc.namespace_gen;
        let pending = io::spawn(async move {
            let mut s = session.lock().await;
            let cancel = s.cancel_handle();
            let loaded = load_schema(&mut **s, &cancel, SCHEMA_WAIT).await;
            // New or dropped schemas show in the picker too.
            let ns = s.namespaces().await.ok().flatten();
            loaded.map(|(tables, columns)| (tables, columns, ns))
        });
        cx.spawn_in(window, async move |this, cx| {
            let executor = cx.background_executor().clone();
            let result = pending.wait(&executor).await;
            if let Ok(Err(why)) = &result {
                let why = why.clone();
                let _ = this.update(cx, |this, cx| {
                    let _ = this.in_doc(doc_id, |this| {
                        this.info(Level::Warning, format!("Tables not refreshed: {why}."));
                        cx.notify();
                    });
                });
            }
            if let Ok(Ok((tables, columns, ns))) = result {
                let _ = this.update_in(cx, |this, window, cx| {
                    let _ = this.in_doc(doc_id, |this| {
                        if this.doc.namespace_gen != gen {
                            // A switch happened since this reload began: its
                            // default is stale, and for MySQL so are its tables
                            // (the switch reloads those itself).
                            let database =
                                this.doc.namespaces.as_ref().is_some_and(|n| {
                                    n.kind == olv_drivers::NamespaceKind::Database
                                });
                            if database {
                                return;
                            }
                        } else if ns.is_some() {
                            this.doc.namespaces = ns;
                        }
                        let quote = this.active_config().map_or(Default::default(), |c| {
                            crate::grid_edit::quote_style(c.engine)
                        });
                        *this.doc.schema.borrow_mut() = build_schema(&tables, columns, quote);
                        this.doc.tables = tables;
                        // Open tables stay open and show their new shape.
                        let open: Vec<TableKey> = this.doc.expanded.keys().cloned().collect();
                        for key in open {
                            match this
                                .doc
                                .tables
                                .iter()
                                .find(|t| table_key(t) == key)
                                .cloned()
                            {
                                Some(t) => this.load_detail(t, window, cx),
                                None => {
                                    this.doc.expanded.remove(&key);
                                    this.doc.open_tables.remove(&key);
                                }
                            }
                        }
                        cx.notify();
                    });
                });
            }
        })
        .detach();
    }

    // ---- query history ---------------------------------------------------------

    /// Adds a finished statement to the history file.
    fn remember(&mut self, sql: &str, result: Result<&Summary, ()>) {
        let (Some(id), Some(name)) = (
            self.doc.active,
            self.active_config().map(|c| c.name.clone()),
        ) else {
            return;
        };
        let mut entry = olv_core::HistoryEntry::now(id, &name, sql);
        match result {
            Ok(s) => {
                entry.rows = Some(s.rows_affected.unwrap_or(s.rows));
                entry.ms = s.elapsed.as_millis() as u64;
            }
            Err(()) => entry.ok = false,
        }
        if let Err(e) = self.history.record(entry) {
            self.info(Level::Warning, format!("Could not save query history: {e}"));
        }
    }

    // ---- export -----------------------------------------------------------------------

    /// What Export would run: the query behind the grid, else the
    /// statement under the cursor. Only reads: it runs again.
    fn export_sql(&self, cx: &App) -> Result<String, String> {
        let sql = match &self.doc.result_sql {
            Some(s) => s.clone(),
            None => {
                let e = self.doc.editor.read(cx);
                let text = e.value().to_string();
                match run_target(&text, e.cursor(), e.selected_range()) {
                    Some((_, r)) => text[r].to_owned(),
                    None => return Err("Run a query first: Export saves its rows.".into()),
                }
            }
        };
        if !olv_sql::is_read_only(&sql) {
            return Err(
                "Only queries that read (SELECT, WITH, SHOW…) can be exported: export runs the query again."
                    .into(),
            );
        }
        Ok(sql.trim().trim_end_matches(';').to_owned())
    }

    fn export_format(&self, kind: ExportKind, sql: &str) -> olv_grid::export::Format {
        use olv_grid::export::{Dialect, Format};
        match kind {
            ExportKind::Csv => Format::Csv,
            ExportKind::Tsv => Format::Tsv,
            ExportKind::Json => Format::Json,
            ExportKind::Ndjson => Format::Ndjson,
            ExportKind::Markdown => Format::Markdown,
            ExportKind::Sql => Format::Sql {
                table: source_table(sql).unwrap_or_else(|| "exported_rows".into()),
                dialect: match self.active_config().map(|c| c.engine) {
                    Some(Engine::Mysql) => Dialect::MySql,
                    Some(Engine::Sqlite) => Dialect::Sqlite,
                    Some(Engine::SqlServer) => Dialect::SqlServer,
                    Some(Engine::ClickHouse) => Dialect::ClickHouse,
                    _ => Dialect::Postgres,
                },
            },
        }
    }

    /// Asks where to save, then starts the export.
    pub(crate) fn export_results(
        &mut self,
        kind: ExportKind,
        scope: ExportScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let checked = match scope {
            ExportScope::Rerun => self.export_sql(cx),
            ExportScope::Loaded => self.loaded_export_name(cx),
        };
        let sql = match checked {
            Ok(s) => s,
            Err(why) => {
                self.info(Level::Warning, why);
                self.doc.output_tab = OutputTab::Messages;
                self.show_output = true;
                return cx.notify();
            }
        };
        let ext = self.export_format(kind, &sql).extension();
        let name = format!(
            "{}.{ext}",
            source_table(&sql)
                .map(|t| t.replace('.', "_"))
                .unwrap_or_else(|| "result".into())
        );
        let dir = dirs_home()
            .map(|h| h.join("Downloads"))
            .filter(|d| d.is_dir())
            .or_else(dirs_home)
            .unwrap_or_else(|| ".".into());
        let chosen = cx.prompt_for_new_path(&dir, Some(&name));
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(path))) = chosen.await {
                let _ = this.update_in(cx, |this, window, cx| match scope {
                    ExportScope::Rerun => this.start_export(kind, path, window, cx),
                    ExportScope::Loaded => this.start_loaded_export(kind, path, cx),
                });
            }
        })
        .detach();
    }

    /// Runs the export query on a second connection and streams its rows
    /// into `path` (written as `path.part`, renamed when complete).
    pub(crate) fn start_export(
        &mut self,
        kind: ExportKind,
        path: std::path::PathBuf,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            self.export_job,
            Some(ExportJob {
                state: ExportState::Running,
                ..
            })
        ) {
            self.info(
                Level::Warning,
                "An export is already running. Cancel it first.",
            );
            return cx.notify();
        }
        let ConnState::Connected { tunnel, .. } = &self.doc.conn else {
            self.info(
                Level::Warning,
                "Connect to a database first: pick one on the left.",
            );
            return cx.notify();
        };
        let Some(mut target) = self.active_config().cloned() else {
            return;
        };
        // Through the same SSH tunnel when there is one.
        if let Some(t) = tunnel {
            target.host = Some("127.0.0.1".into());
            target.port = Some(t.forward.local.port());
        }
        let sql = match self.export_sql(cx) {
            Ok(s) => s,
            Err(why) => {
                self.info(Level::Warning, why);
                return cx.notify();
            }
        };
        let format = self.export_format(kind, &sql);
        let progress = olv_grid::export::Progress::default();
        let secrets = self.secrets.clone();
        let (p, dest) = (progress.clone(), path.clone());
        let pending = io::spawn(async move {
            let mut part = dest.clone().into_os_string();
            part.push(".part");
            let part = std::path::PathBuf::from(part);
            let mut session = olv_drivers::connect(&target, &*secrets).await?;
            let file = std::fs::File::create(&part)
                .map_err(|e| DriverError::query(format!("Cannot write {}: {e}", part.display())))?;
            let mut sink = olv_grid::export::ExportSink::new(
                std::io::BufWriter::with_capacity(1 << 20, file),
                format,
                p.clone(),
            );
            let ran = session.execute(&sql, &mut sink).await;
            let written = sink.finish();
            let outcome = match (ran, written) {
                (Err(e), _) => Err(e),
                (Ok(_), Err(e)) => Err(DriverError::query(format!("Writing the file failed: {e}"))),
                (Ok(_), Ok(_)) if p.cancelled() => Err(DriverError::cancelled()),
                (Ok(_), Ok(rows)) => std::fs::rename(&part, &dest).map(|_| rows).map_err(|e| {
                    DriverError::query(format!("Cannot save {}: {e}", dest.display()))
                }),
            };
            if outcome.is_err() {
                let _ = std::fs::remove_file(&part);
            }
            outcome
        });
        self.watch_export(path, progress, pending, cx);
    }

    /// Shows an export's progress in the status bar and its outcome when done.
    fn watch_export(
        &mut self,
        path: std::path::PathBuf,
        progress: olv_grid::export::Progress,
        pending: io::Pending<Result<u64, DriverError>>,
        cx: &mut Context<Self>,
    ) {
        let started = Instant::now();
        self.export_job = Some(ExportJob {
            path,
            progress,
            state: ExportState::Running,
        });
        cx.notify();

        // Redraw the row count while it runs.
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(250))
                .await;
            let running = this.update(cx, |this, cx| {
                cx.notify();
                matches!(
                    this.export_job,
                    Some(ExportJob {
                        state: ExportState::Running,
                        ..
                    })
                )
            });
            if !matches!(running, Ok(true)) {
                break;
            }
        })
        .detach();

        cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let result = pending.wait(&executor).await;
            let _ = this.update(cx, |this, cx| {
                let Some(job) = &mut this.export_job else {
                    return;
                };
                let file = job.path.display().to_string();
                match result {
                    Ok(Ok(rows)) => {
                        let secs = started.elapsed().as_secs_f64();
                        job.state = ExportState::Done { rows, secs };
                        this.info(
                            Level::Info,
                            format!(
                                "Exported {} rows to {file} in {}.",
                                thousands(rows),
                                took(std::time::Duration::from_secs_f64(secs))
                            ),
                        );
                    }
                    Ok(Err(e)) if e.kind == ErrorKind::Cancelled => {
                        this.export_job = None;
                        this.info(Level::Warning, "Export cancelled; no file was saved.");
                    }
                    Ok(Err(e)) => {
                        job.state = ExportState::Failed(e.message.clone());
                        this.info(Level::Error, format!("Export failed: {}", e.message));
                    }
                    Err(e) => {
                        job.state = ExportState::Failed(e.clone());
                        this.info(Level::Error, format!("Export failed: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn cancel_export(&mut self, cx: &mut Context<Self>) {
        if let Some(job) = &self.export_job {
            job.progress.cancel();
        }
        cx.notify();
    }

    fn export_csv(&mut self, _: &ExportCsv, w: &mut Window, cx: &mut Context<Self>) {
        self.export_results(ExportKind::Csv, ExportScope::Loaded, w, cx);
    }
    fn export_json(&mut self, _: &ExportJson, w: &mut Window, cx: &mut Context<Self>) {
        self.export_results(ExportKind::Json, ExportScope::Loaded, w, cx);
    }
    fn export_sql_action(&mut self, _: &ExportSql, w: &mut Window, cx: &mut Context<Self>) {
        self.export_results(ExportKind::Sql, ExportScope::Loaded, w, cx);
    }
    fn export_tsv(&mut self, _: &ExportTsv, w: &mut Window, cx: &mut Context<Self>) {
        self.export_results(ExportKind::Tsv, ExportScope::Loaded, w, cx);
    }
    fn export_ndjson(&mut self, _: &ExportNdjson, w: &mut Window, cx: &mut Context<Self>) {
        self.export_results(ExportKind::Ndjson, ExportScope::Loaded, w, cx);
    }
    fn export_markdown(&mut self, _: &ExportMarkdown, w: &mut Window, cx: &mut Context<Self>) {
        self.export_results(ExportKind::Markdown, ExportScope::Loaded, w, cx);
    }

    /// For a loaded export: the query (for the file and table name), or an
    /// error when the grid is empty.
    fn loaded_export_name(&self, cx: &App) -> Result<String, String> {
        if self.doc.table.read(cx).delegate().result.rows.is_empty() {
            return Err("Nothing to export yet: run a query first.".into());
        }
        Ok(self
            .doc
            .result_sql
            .clone()
            .unwrap_or_default()
            .trim()
            .trim_end_matches(';')
            .to_owned())
    }

    /// Whether the grid holds only part of the query's rows (stopped,
    /// cancelled, cut at the limit, or more pages left on the server).
    pub(crate) fn result_is_partial(&self) -> bool {
        if self.doc.more && self.doc.shown_result + 1 >= self.doc.result_tabs.len() {
            return true;
        }
        match &self.doc.run {
            RunState::Done(s) => s.stopped_early,
            RunState::Running { .. } | RunState::Failed(_) => true,
            RunState::Idle => false,
        }
    }

    /// Saves the rows in the grid, as shown, from memory: nothing is run.
    pub(crate) fn start_loaded_export(
        &mut self,
        kind: ExportKind,
        path: std::path::PathBuf,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            self.export_job,
            Some(ExportJob {
                state: ExportState::Running,
                ..
            })
        ) {
            self.info(
                Level::Warning,
                "An export is already running. Cancel it first.",
            );
            return cx.notify();
        }
        let sql = self.doc.result_sql.clone().unwrap_or_default();
        let format = self.export_format(kind, &sql);
        // As shown: sorted and filtered here.
        let (columns, rows, order) = {
            let d = self.doc.table.read(cx).delegate();
            (
                d.result.columns.clone(),
                d.result.rows.clone(),
                d.view.clone(),
            )
        };
        let progress = olv_grid::export::Progress::default();
        let (p, dest) = (progress.clone(), path.clone());
        let pending = io::spawn(async move {
            olv_grid::export::save_rows(&dest, format, columns, rows, order, &p).map_err(
                |e| match e.kind() {
                    std::io::ErrorKind::Interrupted => DriverError::cancelled(),
                    _ => DriverError::query(format!("Writing the file failed: {e}")),
                },
            )
        });
        self.watch_export(path, progress, pending, cx);
    }

    /// The status-bar item for the current export.
    fn render_export_status(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let job = self.export_job.as_ref()?;
        let file = job
            .path
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_default();
        let base = h_flex().gap_2().items_center();
        Some(match &job.state {
            ExportState::Running => base
                .child(icons::export().size(px(12.)))
                .child(format!(
                    "Exporting {file} · {} rows",
                    thousands(job.progress.rows())
                ))
                .child(
                    button("export-cancel")
                        .ghost()
                        .small()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_export(cx))),
                )
                .into_any_element(),
            ExportState::Done { rows, secs } => {
                let path = job.path.clone();
                base.child(
                    div()
                        .text_color(colors::ok_text())
                        .child(icons::ok_mark().size(px(12.))),
                )
                .child(format!(
                    "Exported {file} · {} rows · {}",
                    thousands(*rows),
                    took(std::time::Duration::from_secs_f64(*secs))
                ))
                .child(
                    button("export-reveal")
                        .ghost()
                        .xsmall()
                        .icon(icons::folder())
                        .tooltip("Show in folder")
                        .on_click(move |_, _, cx| cx.reveal_path(&path)),
                )
                .child(
                    button("export-dismiss")
                        .ghost()
                        .xsmall()
                        .icon(icons::close())
                        .tooltip("Dismiss")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.export_job = None;
                            cx.notify();
                        })),
                )
                .into_any_element()
            }
            ExportState::Failed(why) => base
                .text_color(colors::error_text())
                .child(icons::error().size(px(12.)))
                .child(
                    div()
                        .max_w(px(420.))
                        .truncate()
                        .child(format!("Export of {file} failed: {why}")),
                )
                .child(
                    button("export-dismiss")
                        .ghost()
                        .xsmall()
                        .icon(icons::close())
                        .tooltip("Dismiss")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.export_job = None;
                            cx.notify();
                        })),
                )
                .into_any_element(),
        })
    }

    /// A panel edge was dragged: remember it (saved with the session).
    pub(crate) fn panel_resized(
        &mut self,
        side: Option<f32>,
        output: Option<f32>,
        cx: &mut Context<Self>,
    ) {
        if let Some(w) = side {
            self.side_width = w.clamp(SIDE_MIN, 520.);
        }
        if let Some(h) = output {
            self.output_height = h.clamp(120., 900.);
        }
        self.save_session(cx);
    }

    // ---- result tabs --------------------------------------------------------------------

    /// Shows another statement's result from the last run.
    pub(crate) fn show_result(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix == self.doc.shown_result || matches!(self.doc.run, RunState::Running { .. }) {
            return;
        }
        let Some(next) = self.doc.result_tabs.get_mut(ix).and_then(|t| t.set.take()) else {
            return;
        };
        let current = self.doc.table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            let current = d.take();
            d.load(next);
            t.refresh(cx);
            current
        });
        if let Some(tab) = self.doc.result_tabs.get_mut(self.doc.shown_result) {
            tab.set = Some(current);
        }
        self.doc.shown_result = ix;
        self.doc.result_sql = self.doc.result_tabs.get(ix).map(|t| t.sql.clone());
        self.doc.value_panel = None;
        self.doc.filter_bar = None;
        self.sync_more(cx);
        cx.notify();
    }

    /// Rows in a result tab (the shown one reads the grid).
    fn result_tab_rows(&self, ix: usize, cx: &App) -> usize {
        match self.doc.result_tabs.get(ix).and_then(|t| t.set.as_ref()) {
            Some(set) => set.rows.len(),
            None => self.doc.table.read(cx).delegate().result.rows.len(),
        }
    }

    fn render_result_tabs(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.doc.result_tabs.len() < 2 {
            return None;
        }
        let running = matches!(self.doc.run, RunState::Running { .. });
        let mut strip = h_flex()
            .id("result-tabs")
            .h(px(30.))
            .flex_shrink_0()
            .px_2()
            .gap_1()
            .overflow_x_scroll()
            .border_b_1()
            .border_color(colors::border());
        for (ix, tab) in self.doc.result_tabs.iter().enumerate() {
            let shown = ix == self.doc.shown_result;
            let rows = self.result_tab_rows(ix, cx);
            strip = strip.child(
                h_flex()
                    .id(("result-tab", ix))
                    .debug_selector(move || format!("result-{ix}"))
                    .h(px(24.))
                    .px_2()
                    .gap_2()
                    .flex_shrink_0()
                    .rounded(px(4.))
                    .text_size(px(ts::SMALL))
                    .when(shown, |d| {
                        d.bg(colors::bg_selected())
                            .text_color(colors::text())
                            .font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(!shown, |d| {
                        d.text_color(colors::text_muted()).when(!running, |d| {
                            d.cursor_pointer()
                                .hover(|d| d.bg(colors::bg_elevated()).text_color(colors::text()))
                        })
                    })
                    .child(
                        div()
                            .text_color(colors::text_muted())
                            .child((ix + 1).to_string()),
                    )
                    .child(tab.name.clone())
                    .child(
                        div()
                            .font_weight(FontWeight(crate::fonts::UI_WEIGHT))
                            .text_color(colors::text_muted())
                            .child(thousands(rows as u64)),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.show_result(ix, cx))),
            );
        }
        Some(strip.into_any_element())
    }

    // ---- sort and filter here ----------------------------------------------------------

    /// A header click: ascending, descending, then back to the server's order.
    /// When more rows wait on the server, asks: the loaded rows here, or all
    /// of them on the server.
    pub(crate) fn sort_column(&mut self, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        let d = self.doc.table.read(cx).delegate();
        let now = d.sort.or(d.server_sort);
        let next = match now {
            Some(s) if s.col == col && !s.descending => Some(olv_grid::view::Sort {
                col,
                descending: true,
            }),
            Some(s) if s.col == col => None,
            _ => Some(olv_grid::view::Sort {
                col,
                descending: false,
            }),
        };
        let running = matches!(self.doc.run, RunState::Running { .. });
        if self.result_is_partial() && !running {
            return self.open_sort_menu(next, window, cx);
        }
        self.sort_here(next, cx);
    }

    fn sort_here(&mut self, next: Option<olv_grid::view::Sort>, cx: &mut Context<Self>) {
        self.doc
            .table
            .update(cx, |t, _| t.delegate_mut().sort = next);
        self.refresh_view(cx);
    }

    /// The query as the user wrote it, when it can run again sorted.
    fn sortable_sql(&self) -> Option<String> {
        let sql = self
            .doc
            .server_base
            .clone()
            .or(self.doc.result_sql.clone())?;
        let sql = sql.trim().trim_end_matches(';').trim().to_owned();
        (!sql.is_empty() && olv_sql::is_read_only(&sql)).then_some(sql)
    }

    /// Runs the query again, sorted by the server (`None`: as it was).
    /// By column position, so any name, quoting or duplicate works.
    pub(crate) fn sort_on_server(
        &mut self,
        next: Option<olv_grid::view::Sort>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(base) = self.sortable_sql() else {
            self.info(
                Level::Warning,
                "Only a query that reads (SELECT, WITH…) can run again sorted.",
            );
            return cx.notify();
        };
        let sql = match next {
            Some(s) => format!(
                "select * from (\n{base}\n) olv_sorted\norder by {} {}",
                s.col + 1,
                if s.descending { "desc" } else { "asc" }
            ),
            None => base.clone(),
        };
        let name = next.and_then(|s| {
            let d = self.doc.table.read(cx).delegate();
            d.result.columns.get(s.col).map(|c| c.name.clone())
        });
        self.preview(sql, window, cx);
        self.doc.server_sort_name = name;
        // After `start`, which clears both.
        self.doc.server_base = next.map(|_| base);
        self.doc
            .table
            .update(cx, |t, _| t.delegate_mut().server_sort = next);
        cx.notify();
    }

    fn open_sort_menu(
        &mut self,
        next: Option<olv_grid::view::Sort>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let at = window.mouse_position();
        let ws = cx.entity().downgrade();
        let loaded = self.doc.table.read(cx).delegate().result.rows.len() as u64;
        let server_sorted = self.doc.server_base.is_some();
        let can_rerun = self.sortable_sql().is_some();
        let (here, there) = match next {
            Some(s) => {
                let way = if s.descending {
                    "descending"
                } else {
                    "ascending"
                };
                (
                    format!("Sort the {} loaded here, {way}", rows_word(loaded)),
                    Some(format!(
                        "Sort all rows on the server, {way} (runs the query again)"
                    )),
                )
            }
            None => (
                "Show the loaded rows as they came".to_owned(),
                server_sorted.then(|| "Run the query again without the sort".to_owned()),
            ),
        };
        let there = there.filter(|_| can_rerun);
        let icon = match next {
            Some(s) if s.descending => icons::sort_down(),
            Some(_) => icons::sort_up(),
            None => icons::reopen(),
        };
        window.defer(cx, move |window, cx| {
            let menu_ws = ws.clone();
            let menu = PopupMenu::build(window, cx, move |menu, _, cx| {
                let ws_here = menu_ws.clone();
                let mut menu = crate::menu_state::track_menu(menu, cx)
                    .min_w(px(MENU_MIN_W + 60.))
                    .item(
                        PopupMenuItem::new(here)
                            .icon(icons::in_menu(icon))
                            .on_click(move |_, _, cx| {
                                let _ = ws_here.update(cx, |this, cx| this.sort_here(next, cx));
                            }),
                    );
                if let Some(there) = there {
                    let ws_there = menu_ws.clone();
                    menu = menu.item(
                        PopupMenuItem::new(there)
                            .icon(icons::in_menu(icons::server()))
                            .on_click(move |_, window, cx| {
                                let _ = ws_there
                                    .update(cx, |this, cx| this.sort_on_server(next, window, cx));
                            }),
                    );
                }
                menu
            });
            menu.focus_handle(cx).focus(window, cx);
            let sub = window.subscribe(&menu, cx, {
                let ws = ws.clone();
                move |_, _: &DismissEvent, _, cx| {
                    let _ = ws.update(cx, |this, cx| {
                        this.cell_menu = None;
                        cx.notify();
                    });
                }
            });
            let _ = ws.update(cx, |this, cx| {
                this.cell_menu = Some((at, menu, sub));
                cx.notify();
            });
        });
    }

    /// Works the shown rows out again from the sort and the filter. Many
    /// rows: off the UI thread, the footer says so meanwhile.
    pub(crate) fn refresh_view(&mut self, cx: &mut Context<Self>) {
        let (rows, columns, filter, sort) = {
            let d = self.doc.table.read(cx).delegate();
            (
                d.result.rows.clone(),
                d.result.columns.clone(),
                d.filter.clone(),
                d.sort,
            )
        };
        self.doc.view_gen += 1;
        let gen = self.doc.view_gen;
        if rows.len() <= VIEW_INLINE_ROWS {
            let view = olv_grid::view::view(&rows, &columns, filter.as_ref(), sort);
            self.doc.sorting = false;
            self.set_view(view, cx);
            return;
        }
        self.doc.sorting = true;
        let doc_id = self.doc.id();
        let job = cx
            .background_executor()
            .spawn(async move { olv_grid::view::view(&rows, &columns, filter.as_ref(), sort) });
        cx.spawn(async move |this, cx| {
            let view = job.await;
            let _ = this.update(cx, |this, cx| {
                if this.doc.id() == doc_id && this.doc.view_gen == gen {
                    this.doc.sorting = false;
                    this.set_view(view, cx);
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// The footer's word on a sort or filter done here (not the database's
    /// collation: said in the sort's tooltip-free words).
    fn view_footer(&self, cx: &App) -> Vec<(Icon, String)> {
        let d = self.doc.table.read(cx).delegate();
        let mut out = Vec::new();
        if self.doc.sorting {
            out.push((icons::spinner(), "Sorting…".into()));
            return out;
        }
        let by_server = d.sort.is_none() && d.server_sort.is_some();
        if let Some(s) = d.sort.or(d.server_sort) {
            let name = match (by_server, d.result.columns.get(s.col)) {
                (false, Some(c)) => c.name.clone(),
                // Running: the new columns are not here yet.
                _ => self.doc.server_sort_name.clone().unwrap_or_default(),
            };
            let (icon, way) = match s.descending {
                true => (icons::sort_down(), "descending"),
                false => (icons::sort_up(), "ascending"),
            };
            out.push((
                icon.text_color(colors::accent()),
                match by_server {
                    true => format!("Sorted by the server by {name}, {way}"),
                    false => format!("Sorted here by {name}, {way}"),
                },
            ));
        }
        if d.filter.as_ref().is_some_and(|f| !f.is_empty()) {
            out.push((
                icons::filter().text_color(colors::accent()),
                format!(
                    "{} of {} shown",
                    fmt_count(d.shown() as u64),
                    fmt_count(d.result.rows.len() as u64)
                ),
            ));
        }
        out
    }

    /// Ctrl+F in the grid, the Filter button: opens the filter row (or puts
    /// the cursor back in it).
    pub(crate) fn filter_results(
        &mut self,
        _: &FilterResults,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.doc.table.read(cx).delegate().result.columns.is_empty() {
            self.info(
                Level::Info,
                "Run a query first: the filter works on its rows.",
            );
            return cx.notify();
        }
        self.doc.output_tab = OutputTab::Results;
        self.show_output = true;
        if let Some(bar) = &self.doc.filter_bar {
            bar.input.update(cx, |s, cx| s.focus(window, cx));
            return cx.notify();
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Filter the loaded rows…"));
        let changes = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::Change) {
                this.apply_filter(cx);
            }
        });
        input.update(cx, |s, cx| s.focus(window, cx));
        self.doc.filter_bar = Some(FilterBar {
            input,
            col: None,
            op: olv_grid::view::FilterOp::Contains,
            _changes: changes,
        });
        cx.notify();
    }

    /// The bar's words become the grid's filter.
    pub(crate) fn apply_filter(&mut self, cx: &mut Context<Self>) {
        let filter = self
            .doc
            .filter_bar
            .as_ref()
            .map(|b| olv_grid::view::Filter {
                col: b.col,
                op: b.op,
                text: b.input.read(cx).value().to_string(),
            });
        let filter = filter.filter(|f| !f.is_empty());
        self.doc
            .table
            .update(cx, |t, _| t.delegate_mut().filter = filter);
        self.refresh_view(cx);
    }

    /// Esc or the clear button: every loaded row again.
    pub(crate) fn close_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.doc.filter_bar = None;
        self.apply_filter(cx);
        self.doc.table.focus_handle(cx).focus(window, cx);
    }

    fn set_filter_col(&mut self, col: Option<usize>, cx: &mut Context<Self>) {
        if let Some(b) = &mut self.doc.filter_bar {
            b.col = col;
        }
        self.apply_filter(cx);
    }

    fn set_filter_op(
        &mut self,
        op: olv_grid::view::FilterOp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(b) = &mut self.doc.filter_bar {
            b.op = op;
            if op.takes_text() {
                b.input.update(cx, |s, cx| s.focus(window, cx));
            }
        }
        self.apply_filter(cx);
    }

    fn render_filter_bar(&self, bar: &FilterBar, cx: &mut Context<Self>) -> AnyElement {
        let columns: Vec<String> = self
            .doc
            .table
            .read(cx)
            .delegate()
            .result
            .columns
            .iter()
            .map(|c| c.name.clone())
            .collect();
        let col_label = bar
            .col
            .and_then(|c| columns.get(c).cloned())
            .unwrap_or_else(|| "Any column".into());
        let (now_col, now_op) = (bar.col, bar.op);
        let ws = cx.entity().downgrade();
        let ws_op = ws.clone();
        h_flex()
            .id("filter-bar")
            .debug_selector(|| "filter-bar".into())
            .flex_shrink_0()
            .h(px(34.))
            .px_2()
            .gap_1()
            .border_b_1()
            .border_color(colors::border())
            .child(
                icons::filter()
                    .size(px(14.))
                    .text_color(colors::text_muted()),
            )
            .child(
                button("filter-col")
                    .debug_selector(|| "filter-col".into())
                    .outline()
                    .small()
                    .label(col_label)
                    .dropdown_caret(true)
                    .tooltip("Which column to look in")
                    .dropdown_menu(move |menu, _, cx| {
                        let mut menu = crate::menu_state::track_menu(menu, cx)
                            .min_w(px(MENU_MIN_W))
                            .max_h(px(360.))
                            .scrollable(columns.len() + 1 > MENU_SCROLL_FROM);
                        let choices = std::iter::once((None, "Any column".to_owned())).chain(
                            columns
                                .iter()
                                .cloned()
                                .enumerate()
                                .map(|(i, n)| (Some(i), n)),
                        );
                        for (col, name) in choices {
                            let ws = ws.clone();
                            menu = menu.item(
                                PopupMenuItem::new(name).checked(col == now_col).on_click(
                                    move |_, _, cx| {
                                        let _ =
                                            ws.update(cx, |this, cx| this.set_filter_col(col, cx));
                                    },
                                ),
                            );
                        }
                        menu
                    }),
            )
            .child(
                button("filter-op")
                    .debug_selector(|| "filter-op".into())
                    .outline()
                    .small()
                    .label(now_op.label())
                    .dropdown_caret(true)
                    .dropdown_menu(move |menu, _, cx| {
                        let mut menu =
                            crate::menu_state::track_menu(menu, cx).min_w(px(MENU_MIN_W));
                        for op in olv_grid::view::FilterOp::ALL {
                            let ws = ws_op.clone();
                            menu = menu.item(
                                PopupMenuItem::new(op.label())
                                    .checked(op == now_op)
                                    .on_click(move |_, window, cx| {
                                        let _ = ws.update(cx, |this, cx| {
                                            this.set_filter_op(op, window, cx)
                                        });
                                    }),
                            );
                        }
                        menu
                    }),
            )
            .child(div().flex_1().min_w_0().when(now_op.takes_text(), |d| {
                d.child(Input::new(&bar.input).small().cleanable(false))
            }))
            .child(
                button("filter-close")
                    .debug_selector(|| "filter-close".into())
                    .ghost()
                    .small()
                    .icon(icons::filter_off())
                    .tooltip("Clear the filter (Esc)")
                    .on_click(cx.listener(|this, _, window, cx| this.close_filter(window, cx))),
            )
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" {
                    cx.stop_propagation();
                    this.close_filter(window, cx);
                }
            }))
            .into_any_element()
    }

    fn set_view(&mut self, view: Option<Vec<u32>>, cx: &mut Context<Self>) {
        self.doc.table.update(cx, |t, cx| {
            t.delegate_mut().view = view.map(std::sync::Arc::new);
            t.refresh(cx);
        });
        cx.notify();
    }

    // ---- value viewer -----------------------------------------------------------------

    /// A cell by its place on screen (sorted, filtered).
    fn cell_value(&self, row: usize, col: usize, cx: &App) -> Option<Value> {
        self.doc.table.read(cx).delegate().value(row, col).cloned()
    }

    /// Opens (or moves) the value viewer to a cell, in the mode that suits it.
    pub(crate) fn show_value_at(&mut self, row: usize, col: usize, cx: &mut Context<Self>) {
        let Some(v) = self.cell_value(row, col, cx) else {
            return;
        };
        let wrap = self.doc.value_panel.as_ref().is_none_or(|p| p.wrap);
        self.doc.value_panel = Some(ValuePanel {
            row,
            col,
            mode: crate::value_view::default_mode(&v),
            wrap,
        });
        cx.notify();
    }

    fn show_value(&mut self, _: &ShowValue, _: &mut Window, cx: &mut Context<Self>) {
        if self.doc.value_panel.take().is_some() {
            return cx.notify();
        }
        let (r, c) = self.selected_data_cell(cx).unwrap_or((0, 0));
        self.doc.output_tab = OutputTab::Results;
        self.show_output = true;
        self.show_value_at(r, c, cx);
        cx.notify();
    }

    /// The selected grid cell as (row, data column).
    pub(crate) fn selected_data_cell(&self, cx: &App) -> Option<(usize, usize)> {
        let (r, c) = self.doc.table.read(cx).selected_cell()?;
        Some((r, crate::grid::data_col(c)?))
    }

    /// Ctrl+C in the grid: the selected cell as text. NULL leaves the
    /// clipboard as it was and says so.
    fn copy_cell(&mut self, _: &CopyCell, _: &mut Window, cx: &mut Context<Self>) {
        let Some((r, c)) = self.selected_data_cell(cx) else {
            return self.info(Level::Info, "Select a cell to copy it.");
        };
        let Some(v) = self.cell_value(r, c, cx) else {
            return;
        };
        if matches!(v, Value::Null) {
            self.info(Level::Info, "Nothing copied: the cell is NULL.");
            return cx.notify();
        }
        let text = crate::value_view::copy_text(&v, crate::value_view::Mode::Text);
        let n = text.chars().count() as u64;
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        let unit = if n == 1 { "character" } else { "characters" };
        self.info(
            Level::Info,
            format!("Copied the cell ({} {unit}).", thousands(n)),
        );
        cx.notify();
    }

    /// Ctrl+Shift+C in the grid: the selected cell's whole row, tab-separated
    /// so it pastes into a spreadsheet as one row.
    fn copy_row(&mut self, _: &CopyRow, _: &mut Window, cx: &mut Context<Self>) {
        let Some((r, _)) = self.selected_data_cell(cx) else {
            return self.info(Level::Info, "Select a cell to copy its row.");
        };
        let Some(row) = self.doc.table.read(cx).delegate().row(r).cloned() else {
            return;
        };
        let text = row_tsv(&row);
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.info(
            Level::Info,
            format!("Copied row {} ({} values).", r + 1, row.len()),
        );
        cx.notify();
    }

    /// Right-click on a grid cell: selects it and opens a menu of what can be
    /// copied from there, where the pointer is. (The table's own menu only
    /// opens on rows while cells are selectable.)
    pub(crate) fn open_cell_menu(
        &mut self,
        r: usize,
        c: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.doc.table.update(cx, |t, cx| {
            t.set_selected_cell(r, crate::grid::grid_col(c), cx)
        });
        let at = window.mouse_position();
        let ws = cx.entity().downgrade();
        let table_focus = self.doc.table.focus_handle(cx);
        // Editing (DB-2): offered when this result can be written back.
        let (has_edit, editable, deleted) = {
            let d = self.doc.table.read(cx).delegate();
            let row = d.data_row(r);
            match d.edit.as_ref() {
                Some(e) => (
                    true,
                    e.locked(c).is_none(),
                    row.is_some_and(|row| e.deleted.contains(&row)),
                ),
                None => (false, false, false),
            }
        };
        let (name, loaded) = {
            let t = self.doc.table.read(cx);
            let res = &t.delegate().result;
            (
                res.columns
                    .get(c)
                    .map(|x| x.name.clone())
                    .unwrap_or_default(),
                // As shown: after the filter.
                t.delegate().shown(),
            )
        };
        // Built after this click is handled, so the press does not take the
        // focus back from the menu.
        window.defer(cx, move |window, cx| {
            let menu_ws = ws.clone();
            let menu = PopupMenu::build(window, cx, move |menu, _, cx| {
                let menu = crate::menu_state::track_menu(menu, cx)
                    .min_w(px(MENU_MIN_W))
                    .action_context(table_focus.clone());
                type Act = fn(&mut Workspace, usize, usize, &mut Window, &mut Context<Workspace>);
                let item = |label: String, icon: Icon, f: Act| {
                    let ws = menu_ws.clone();
                    PopupMenuItem::new(label)
                        .icon(icons::in_menu(icon))
                        .on_click(move |_, window, cx| {
                            let _ = ws.update(cx, |this, cx| f(this, r, c, window, cx));
                        })
                };
                let menu = if has_edit {
                    let menu = if editable && !deleted {
                        menu.item(item("Edit value".into(), icons::edit(), |this, r, c, w, cx| {
                            this.open_cell_editor(r, c, w, cx)
                        }))
                        .item(item("Set NULL".into(), icons::set_null(), |this, r, c, w, cx| {
                            this.set_cell_null(r, c, w, cx)
                        }))
                    } else {
                        menu
                    };
                    menu.item(item(
                        if deleted { "Keep row".into() } else { "Delete row".into() },
                        if deleted { icons::keep_row() } else { icons::delete() },
                        |this, r, _, _, cx| this.toggle_delete_row(r, cx),
                    ))
                    .item(item("Add row".into(), icons::plus(), |this, _, _, w, cx| {
                        this.add_grid_row(w, cx)
                    }))
                    .separator()
                } else {
                    menu
                };
                menu.item(
                    item("Copy value".into(), icons::copy(), |this, _, _, w, cx| {
                        this.copy_cell(&CopyCell, w, cx)
                    })
                    .action(Box::new(CopyCell)),
                )
                .item(
                    item("Copy row".into(), icons::copy_row(), |this, _, _, w, cx| {
                        this.copy_row(&CopyRow, w, cx)
                    })
                    .action(Box::new(CopyRow)),
                )
                .item(item(
                    format!("Copy column name \"{}\"", cut_name(&name)),
                    icons::column_name(),
                    |this, _, c, _, cx| this.copy_column_name(c, cx),
                ))
                .item(item(
                    match loaded {
                        1 => "Copy column (1 value)".to_string(),
                        n => format!("Copy column ({} values)", thousands(n as u64)),
                    },
                    icons::copy_column(),
                    |this, _, c, _, cx| this.copy_column(c, cx),
                ))
                .separator()
                .item(item(
                    "Open in value viewer".into(),
                    icons::value(),
                    |this, r, c, _, cx| this.show_value_at(r, c, cx),
                ))
            });
            menu.focus_handle(cx).focus(window, cx);
            let sub = window.subscribe(&menu, cx, {
                let ws = ws.clone();
                move |_, _: &DismissEvent, _, cx| {
                    let _ = ws.update(cx, |this, cx| {
                        this.cell_menu = None;
                        cx.notify();
                    });
                }
            });
            let _ = ws.update(cx, |this, cx| {
                this.cell_menu = Some((at, menu, sub));
                cx.notify();
            });
        });
    }

    fn copy_column_name(&mut self, c: usize, cx: &mut Context<Self>) {
        let Some(name) = self
            .doc
            .table
            .read(cx)
            .delegate()
            .result
            .columns
            .get(c)
            .map(|x| x.name.clone())
        else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(name.clone()));
        self.info(Level::Info, format!("Copied the column name {name}."));
        cx.notify();
    }

    /// Every loaded value of one column, one per line (NULL as an empty line),
    /// e.g. to paste into an `in (…)` list or a spreadsheet column.
    fn copy_column(&mut self, c: usize, cx: &mut Context<Self>) {
        let (name, text, n) = {
            let d = self.doc.table.read(cx).delegate();
            let Some(col) = d.result.columns.get(c) else {
                return;
            };
            // As shown: sorted and filtered here.
            let lines: Vec<String> = d
                .shown_rows()
                .map(|row| match row.get(c) {
                    None | Some(Value::Null) => String::new(),
                    Some(v) => crate::value_view::copy_text(v, crate::value_view::Mode::Text),
                })
                .collect();
            (col.name.clone(), lines.join("\n"), lines.len())
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        let what = if n == 1 { "value" } else { "values" };
        self.info(
            Level::Info,
            format!("Copied {} {what} of {name}.", thousands(n as u64)),
        );
        cx.notify();
    }

    pub(crate) fn copy_value(&mut self, cx: &mut Context<Self>) {
        let Some(p) = &self.doc.value_panel else {
            return;
        };
        let Some(v) = self.cell_value(p.row, p.col, cx) else {
            return;
        };
        let text = crate::value_view::copy_text(&v, p.mode);
        let n = text.chars().count();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.info(Level::Info, format!("Copied the value ({n} characters)."));
        cx.notify();
    }

    fn render_value_panel(&self, p: &ValuePanel, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::value_view::{self as vv, Mode};
        let value = self.cell_value(p.row, p.col, cx);
        let column = self
            .doc
            .table
            .read(cx)
            .delegate()
            .result
            .columns
            .get(p.col)
            .map(|c| c.name.clone())
            .unwrap_or_default();
        let mode_btn = |m: Mode| {
            button(SharedString::from(format!("vv-{}", m.label())))
                .small()
                .label(m.label())
                // A view switch, not an action: quiet, selected state only.
                .ghost()
                .selected(p.mode == m)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(p) = &mut this.doc.value_panel {
                        p.mode = m;
                    }
                    cx.notify();
                }))
        };
        let modes = value.as_ref().map(vv::modes).unwrap_or_default();
        let (text, cut) = match &value {
            Some(v) => vv::render(v, p.mode),
            None => ("This cell is not in the current result.".into(), false),
        };
        let null = matches!(value, Some(Value::Null));

        v_flex()
            .w(px(400.))
            .h_full()
            .flex_shrink_0()
            .border_l_1()
            .border_color(colors::border())
            .bg(colors::bg_panel())
            .child(
                h_flex()
                    .h(px(34.))
                    .pl_3()
                    .pr_1()
                    .gap_1()
                    .border_b_1()
                    .border_color(colors::border())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(ts::SMALL))
                            .child(format!("{column} · row {}", p.row + 1)),
                    )
                    .children(modes.into_iter().map(mode_btn))
                    .child(
                        button("vv-wrap")
                            .xsmall()
                            .icon(icons::wrap())
                            .when(p.wrap, |b| b.primary())
                            .when(!p.wrap, |b| b.ghost())
                            .tooltip(if p.wrap {
                                "Wrap lines: on"
                            } else {
                                "Wrap lines: off"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(p) = &mut this.doc.value_panel {
                                    p.wrap = !p.wrap;
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        button("vv-copy")
                            .ghost()
                            .xsmall()
                            .icon(icons::copy())
                            .tooltip("Copy the whole value")
                            .on_click(cx.listener(|this, _, _, cx| this.copy_value(cx))),
                    )
                    .child(
                        button("vv-close")
                            .ghost()
                            .xsmall()
                            .icon(icons::close())
                            .tooltip("Close value viewer")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.doc.value_panel = None;
                                cx.notify();
                            })),
                    ),
            )
            .child({
                let body = div()
                    .id("vv-scroll")
                    .flex_1()
                    .min_h_0()
                    .p_3()
                    .font_family(crate::fonts::mono())
                    .text_size(px(ts::MONO))
                    .when(null, |d| d.italic().text_color(colors::text_muted()))
                    .child(
                        div()
                            .when(!p.wrap, |d| d.whitespace_nowrap())
                            .when(p.wrap, |d| d.whitespace_normal())
                            .child(text),
                    );
                // Visible bars: down always, across when lines do not wrap.
                if p.wrap {
                    body.overflow_y_scrollbar()
                } else {
                    body.overflow_scrollbar()
                }
            })
            .when(cut, |d| {
                d.child(
                    div()
                        .px_3()
                        .py_2()
                        .border_t_1()
                        .border_color(colors::border())
                        .child(small_text(
                            "Showing the start only. Copy takes the whole value.",
                        )),
                )
            })
    }

    // ---- command palette ------------------------------------------------------------

    fn open_palette(
        &mut self,
        _: &OpenCommandPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.palette.is_some() {
            return self.close_palette(&PaletteClose, window, cx);
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Type a command"));
        let sub = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::Change) {
                if let Some(p) = &mut this.palette {
                    p.selected = 0;
                }
                cx.notify();
            }
        });
        self._subscriptions.push(sub);
        // Remember where focus is *before* the search field takes it.
        let before = window.focused(cx);
        input.update(cx, |s, cx| s.focus(window, cx));
        self.palette = Some(Palette {
            input,
            selected: 0,
            focus: cx.focus_handle(),
            before,
        });
        cx.notify();
    }

    fn close_palette(&mut self, _: &PaletteClose, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.palette.take() {
            match p.before {
                Some(f) => f.focus(window, cx),
                None => self.doc.editor.update(cx, |e, cx| e.focus(window, cx)),
            }
        }
        cx.notify();
    }

    /// Everything the palette offers: the commands, then each macro.
    pub(crate) fn palette_entries(&self) -> Vec<(String, Box<dyn Action>)> {
        let mut all: Vec<(String, Box<dyn Action>)> = commands()
            .into_iter()
            .map(|(n, a)| (n.to_owned(), a))
            .collect();
        for m in &self.macro_list {
            all.push((
                format!("Run macro: {}", m.name),
                Box::new(RunMacro {
                    name: m.name.clone(),
                }),
            ));
            all.push((
                format!("Dry run macro: {}", m.name),
                Box::new(DryRunMacro {
                    name: m.name.clone(),
                }),
            ));
        }
        all
    }

    fn palette_hits(&self, cx: &App) -> Vec<usize> {
        let Some(p) = &self.palette else {
            return Vec::new();
        };
        let names: Vec<String> = self.palette_entries().into_iter().map(|e| e.0).collect();
        matches_in(&names, &p.input.read(cx).value())
    }

    fn palette_move(&mut self, down: bool, cx: &mut Context<Self>) {
        let n = self.palette_hits(cx).len();
        let Some(p) = &mut self.palette else { return };
        if n == 0 {
            return;
        }
        p.selected = if down {
            (p.selected + 1) % n
        } else {
            (p.selected + n - 1) % n
        };
        cx.notify();
    }

    fn palette_up(&mut self, _: &PaletteUp, _: &mut Window, cx: &mut Context<Self>) {
        self.palette_move(false, cx);
    }

    fn palette_down(&mut self, _: &PaletteDown, _: &mut Window, cx: &mut Context<Self>) {
        self.palette_move(true, cx);
    }

    fn palette_run(&mut self, _: &PaletteRun, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = &self.palette else { return };
        let selected = p.selected;
        let hits = self.palette_hits(cx);
        if let Some(&ix) = hits.get(selected) {
            self.run_command(ix, window, cx);
        }
    }

    /// Closes the palette, puts focus back, then runs the command there, as
    /// if its shortcut had been pressed.
    pub(crate) fn run_command(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, action)) = self.palette_entries().into_iter().nth(ix) else {
            return;
        };
        self.close_palette(&PaletteClose, window, cx);
        window.dispatch_action(action, cx);
    }

    fn show_history_action(
        &mut self,
        _: &ShowHistory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_history(window, cx);
    }

    fn render_palette(
        &self,
        p: &Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let query = p.input.read(cx).value().to_string();
        let hits = self.palette_hits(cx);
        let all = self.palette_entries();
        let mut list = v_flex().p_1();
        for (row, &ix) in hits.iter().enumerate() {
            let (name, action) = &all[ix];
            let keys = window
                .highest_precedence_binding_for_action(action.as_ref())
                .map(|b| {
                    b.keystrokes()
                        .iter()
                        .map(|k| gpui_kit::component::kbd::Kbd::format(k.as_keystroke()))
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            let selected = row == p.selected;
            list = list.child(
                h_flex()
                    .id(("cmd", ix))
                    .h(px(32.))
                    .px_2()
                    .gap_2()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .when(selected, |d| d.bg(colors::bg_selected()))
                    .when(!selected, |d| d.hover(|d| d.bg(colors::bg_elevated())))
                    .child(div().flex_1().truncate().child(name.clone()))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(ts::SMALL))
                            .text_color(colors::text_muted())
                            .child(keys),
                    )
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.run_command(ix, window, cx)),
                    ),
            );
        }
        if hits.is_empty() {
            list = list.child(div().px_2().py_2().child(small_text(format!(
                "No command matches \"{}\".",
                query.trim()
            ))));
        }
        // A scrim over the window; clicking it closes the palette.
        div()
            .id("palette-scrim")
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .justify_center()
            // Top-aligned: the palette is as tall as its list (up to its
            // max), not stretched to the max.
            .items_start()
            .pt(px(72.))
            .bg(gpui::hsla(0., 0., 0., 0.35))
            .on_click(
                cx.listener(|this, _, window, cx| this.close_palette(&PaletteClose, window, cx)),
            )
            .child(
                v_flex()
                    .id("palette")
                    .key_context("CommandPalette")
                    .track_focus(&p.focus)
                    .on_action(cx.listener(Self::palette_up))
                    .on_action(cx.listener(Self::palette_down))
                    .on_action(cx.listener(Self::palette_run))
                    .on_action(cx.listener(Self::close_palette))
                    // Clicks inside must not reach the scrim.
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .w(px(560.))
                    .max_h(px(460.))
                    .bg(colors::bg_elevated())
                    .border_1()
                    .border_color(colors::border())
                    .rounded(px(8.))
                    .shadow_lg()
                    .child(div().p_2().child(Input::new(&p.input)))
                    .child(
                        div()
                            .id("palette-list")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scrollbar()
                            .border_t_1()
                            .border_color(colors::border())
                            .child(list),
                    ),
            )
    }

    /// History in the side panel: opens it, or closes the panel when it is
    /// already showing.
    pub(crate) fn show_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.show_side && self.side_view == SideView::History {
            self.show_side = false;
        } else {
            self.show_side = true;
            self.side_view = SideView::History;
            self.history_search.update(cx, |s, cx| s.focus(window, cx));
        }
        cx.notify();
    }

    /// A rail page: opens it, or hides the sidebar if it is already showing.
    pub(crate) fn show_page(&mut self, view: SideView, cx: &mut Context<Self>) {
        if self.show_side && self.side_view == view {
            self.show_side = false;
        } else {
            self.show_side = true;
            self.side_view = view;
        }
        cx.notify();
    }

    fn show_connections(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.side_view == SideView::Connections {
            self.toggle_side(&ToggleSidePanel, window, cx);
        } else {
            self.side_view = SideView::Connections;
            self.show_side = true;
            cx.notify();
        }
    }

    /// Says something small in the status bar for a few seconds.
    pub(crate) fn note(
        &mut self,
        text: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.status_note = Some(text.into());
        self.status_note_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(NOTE_FOR).await;
            let _ = this.update(cx, |this, cx| {
                this.status_note = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// History click: the statement in a new SQL tab on the connection it
    /// ran on, not run. A deleted connection falls back to this tab's.
    pub(crate) fn history_to_new_tab(
        &mut self,
        ran_on: Uuid,
        sql: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let conn = if self.is_database(ran_on) {
            Some(ran_on)
        } else {
            let here = self.doc.active;
            let name = here
                .and_then(|id| self.store.get(id))
                .map(|c| c.name.clone());
            self.note(
                match name {
                    Some(n) => format!("Its connection is gone; opened on {n}"),
                    None => "Its connection is gone; pick one for this tab".into(),
                },
                window,
                cx,
            );
            here
        };
        let text = format!("{};", sql.trim_end().trim_end_matches(';'));
        self.picked(window, cx);
        self.open_query_tab(conn, &text, window, cx);
    }

    pub(crate) fn copy_history_sql(
        &mut self,
        sql: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(sql));
        self.note("Copied 1 statement", window, cx);
    }

    /// Runs a past statement again on the active connection (guards apply).
    pub(crate) fn rerun_from_history(
        &mut self,
        sql: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.doc.run_origins = vec![None];
        self.start(
            vec![sql.trim_end_matches(';').to_owned()],
            false,
            window,
            cx,
        );
    }

    fn render_history(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.history_search.read(cx).value().to_string();
        let scope = if self.history_all {
            None
        } else {
            self.doc.active
        };
        let found = self.history.search(&query, scope);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let active_name = self.active_config().map(|c| c.name.clone());

        let scope_btn = |id: &'static str, label: &'static str, all: bool| {
            button(id)
                .small()
                .label(label)
                .ghost()
                .selected(self.history_all == all)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.history_all = all;
                    cx.notify();
                }))
        };

        let mut list = v_flex().px_2();
        for (i, e) in found.iter().take(300).enumerate() {
            // Preview the SQL itself, not a leading comment or blank line.
            let mut lines = e
                .sql
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with("--"));
            let first = lines
                .next()
                .unwrap_or_else(|| e.sql.lines().next().unwrap_or_default())
                .to_owned();
            let more = lines.next().is_some();
            let mut facts = Vec::new();
            if e.ok {
                if let Some(r) = e.rows {
                    facts.push(format!(
                        "{} {}",
                        thousands(r),
                        if r == 1 { "row" } else { "rows" }
                    ));
                }
                facts.push(took(std::time::Duration::from_millis(e.ms)));
            } else {
                facts.push("Failed".into());
            }
            if scope.is_none() {
                facts.push(e.connection_name.clone());
            }
            facts.push(ago(now.saturating_sub(e.at)));
            let (open_sql, run_sql, menu_sql) = (e.sql.clone(), e.sql.clone(), e.sql.clone());
            let ran_on = e.connection;
            let can_run = active_name.is_some();
            let tip = match &active_name {
                Some(n) => format!("Run again on {n}"),
                None => "Connect to run it again".into(),
            };
            list = list.child(
                v_flex()
                    .id(SharedString::from(format!("hist-{i}")))
                    .debug_selector(move || format!("hist-{i}"))
                    .px_2()
                    .py_2()
                    .gap_1()
                    .rounded(px(4.))
                    .group("hist-row")
                    .cursor_pointer()
                    .hover(|d| d.bg(colors::bg_elevated()))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .w(px(16.))
                                    .flex_shrink_0()
                                    .text_color(if e.ok {
                                        colors::ok_text()
                                    } else {
                                        colors::error_text()
                                    })
                                    .child(
                                        if e.ok {
                                            icons::ok_mark()
                                        } else {
                                            icons::error()
                                        }
                                        .size(px(13.)),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_family(crate::fonts::mono())
                                    .text_size(px(ts::MONO))
                                    .child(if more { format!("{first} …") } else { first }),
                            )
                            // Run again and the menu show on the row under the
                            // mouse; right-click gives the same menu.
                            .child(
                                h_flex()
                                    .invisible()
                                    .group_hover("hist-row", |s| s.visible())
                                    .child(
                                        button(SharedString::from(format!("hist-run-{i}")))
                                            .debug_selector(move || format!("hist-run-{i}"))
                                            .ghost()
                                            .xsmall()
                                            .icon(icons::play())
                                            .tooltip(tip)
                                            .off(active_name.is_none())
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.rerun_from_history(run_sql.clone(), window, cx)
                                            })),
                                    )
                                    .child(
                                        button(SharedString::from(format!("hist-more-{i}")))
                                            .debug_selector(move || format!("hist-more-{i}"))
                                            .ghost()
                                            .xsmall()
                                            .icon(icons::more())
                                            .tooltip("More")
                                            .dropdown_menu(history_menu(
                                                cx.entity().downgrade(),
                                                ran_on,
                                                menu_sql.clone(),
                                                can_run,
                                            )),
                                    ),
                            ),
                    )
                    .child(div().pl_6().child(small_text(facts.join(" · "))))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.history_to_new_tab(ran_on, open_sql.clone(), window, cx)
                    }))
                    .context_menu(history_menu(
                        cx.entity().downgrade(),
                        ran_on,
                        e.sql.clone(),
                        can_run,
                    )),
            );
        }
        if found.is_empty() {
            let msg = if !query.trim().is_empty() {
                format!("Nothing in history matches \"{}\".", query.trim())
            } else if scope.is_some() {
                "No queries on this connection yet. Statements you run appear here.".into()
            } else {
                "No queries yet. Statements you run appear here.".into()
            };
            list = list.child(div().px_2().py_2().child(small_text(msg)));
        }

        v_flex()
            .size_full()
            .child(
                h_flex()
                    .h(px(36.))
                    .pl_4()
                    .pr_2()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(ts::SMALL))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(colors::text_muted())
                            .child("History"),
                    )
                    .when(self.doc.active.is_some(), |d| {
                        d.child(scope_btn("hist-this", "This connection", false))
                    })
                    .child(scope_btn("hist-all", "All", true)),
            )
            .child(
                div().px_2().pt_1().pb_2().child(
                    Input::new(&self.history_search)
                        .small()
                        .cleanable(true)
                        .prefix(icons::search().size(px(13.))),
                ),
            )
            .child(
                div()
                    .id("history-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(list),
            )
    }

    /// Opens or closes a table in the tree; opening loads its detail once.
    pub(crate) fn toggle_table(
        &mut self,
        table: TableRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = table_key(&table);
        if !self.doc.open_tables.remove(&key) {
            self.doc.open_tables.insert(key.clone());
            if let std::collections::hash_map::Entry::Vacant(e) = self.doc.expanded.entry(key) {
                e.insert(Detail::Loading);
                self.load_detail(table, window, cx);
            }
        }
        cx.notify();
    }

    fn load_detail(&mut self, table: TableRef, window: &mut Window, cx: &mut Context<Self>) {
        let doc_id = self.doc.id();
        let ConnState::Connected { session, .. } = &self.doc.conn else {
            return;
        };
        let session = session.clone();
        let key = table_key(&table);
        let pending = io::spawn(async move { session.lock().await.describe_table(&table).await });
        cx.spawn_in(window, async move |this, cx| {
            let executor = cx.background_executor().clone();
            let detail = match pending.wait(&executor).await {
                Ok(Ok(d)) => Detail::Ready(d),
                Ok(Err(e)) => Detail::Failed(e.message),
                Err(e) => Detail::Failed(e.to_string()),
            };
            let _ = this.update_in(cx, |this, window, cx| {
                let _ = this.in_doc(doc_id, |this| {
                    // Only if the connection was not reset meanwhile.
                    if let Some(slot) = this.doc.expanded.get_mut(&key) {
                        *slot = detail;
                        this.detail_arrived(&key, window, cx);
                        cx.notify();
                    }
                });
            });
        })
        .detach();
    }

    // ---- running SQL -------------------------------------------------------

    /// Recomputes what Run would execute and marks it in the gutter.
    /// Wrapping long lines means laying out every line of the script: a
    /// 3 MB paste froze the window for 3 s with it, 0.14 s without. Big
    /// scripts scroll sideways instead; small ones wrap as before.
    pub(crate) fn fit_wrap_to_size(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let len = self.doc.editor.read(cx).value().len();
        let wrap = if self.doc.wrap_off {
            len < WRAP_AGAIN_BELOW
        } else {
            len <= NO_WRAP_ABOVE
        };
        if wrap == !self.doc.wrap_off {
            return;
        }
        if !wrap {
            return self.stop_wrapping(window, cx);
        }
        self.doc.wrap_off = false;
        self.doc
            .editor
            .update(cx, |e, cx| e.set_soft_wrap(true, window, cx));
    }

    /// Runs before the editor inserts a paste: a big one switches wrapping
    /// off first, since the insert itself lays out every wrapped line.
    fn paste_guard(
        &self,
        cx: &mut Context<Self>,
    ) -> impl Fn(&ClipboardItem, &mut Window, &mut App) -> bool + 'static {
        let ws = cx.entity().downgrade();
        move |item, window, cx| {
            let big = item.text().is_some_and(|t| t.len() > NO_WRAP_ABOVE);
            if big {
                let _ = ws.update(cx, |this, cx| this.stop_wrapping(window, cx));
                // The paste scrolls to the caret against the old, wrapped
                // layout and lands near the top: once the new layout is
                // drawn, bring the caret into view again.
                let ws = ws.clone();
                window.on_next_frame(move |window, _| {
                    window.on_next_frame(move |window, cx| {
                        let _ = ws.update(cx, |this, cx| {
                            this.doc.editor.update(cx, |e, cx| {
                                let at = e.cursor_position();
                                e.set_cursor_position(at, window, cx);
                            })
                        });
                    });
                });
            }
            false // the editor still does the paste
        }
    }

    fn stop_wrapping(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.doc.wrap_off {
            return;
        }
        self.doc.wrap_off = true;
        self.doc
            .editor
            .update(cx, |e, cx| e.set_soft_wrap(false, window, cx));
        self.note(
            "Big script: long lines scroll sideways instead of wrapping, so typing stays fast.",
            window,
            cx,
        );
    }

    fn refresh_target(&mut self, cx: &mut Context<Self>) {
        let (target, caret) = self.doc.editor.read_with(cx, |e, _| {
            let text = e.value();
            let sel = e.selected_range();
            let at = position_of(&text, e.cursor());
            let selected = text.get(sel.clone()).map_or(0, |t| t.chars().count());
            (
                run_target(&text, e.cursor(), sel),
                (at.line as usize + 1, at.character as usize + 1, selected),
            )
        });
        if caret != self.doc.caret {
            self.doc.caret = caret;
            cx.notify();
        }
        if target == self.doc.target {
            return;
        }
        let marks = target
            .iter()
            .map(|(_, r)| GutterDecoration::new(r.clone()).with_color(colors::accent().into()))
            .collect();
        self.doc.target_mark.set(marks, cx);
        self.doc.target = target;
        cx.notify();
    }

    /// Fills the ranges that were just sent, then fades them after [`FLASH`].
    fn flash(
        &mut self,
        ranges: Vec<std::ops::Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let doc_id = self.doc.id();
        let color = gpui_kit::Hsla::from(colors::accent()).opacity(0.22);
        let fills = ranges
            .into_iter()
            .map(|r| {
                RangeDecoration::new(r)
                    .with_style(RangeDecorationStyle::Fill)
                    .with_color(color)
            })
            .collect();
        self.doc.flash_mark.set(fills, cx);
        self.doc.flash_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(FLASH).await;
            let _ = this.update(cx, |this, cx| {
                this.in_doc(doc_id, |this| this.doc.flash_mark.clear(cx))
            });
        }));
    }

    fn run_statement(&mut self, _: &RunStatement, window: &mut Window, cx: &mut Context<Self>) {
        let (text, cursor, selection) = self.doc.editor.read_with(cx, |e, _| {
            let text = e.value().to_string();
            let sel = e.selected_range();
            (text, e.cursor(), sel)
        });
        let Some((_, range)) = run_target(&text, cursor, selection) else {
            return;
        };
        let (sql, origin) = (text[range.clone()].to_owned(), range.start);
        self.flash(vec![range], window, cx);
        // Remember where it starts, so an error position maps back to the editor.
        self.doc.run_origins = vec![Some(origin)];
        self.start(vec![sql], false, window, cx);
    }

    /// DX-1: the rows the UPDATE / DELETE under the cursor (or held by the
    /// risk banner) would change, read with a SELECT. Nothing is changed;
    /// the statement stays in the editor to run when it looks right.
    fn preview_affected_rows(
        &mut self,
        _: &PreviewAffectedRows,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sql = match self.doc.pending.take() {
            Some(p) => p
                .statements
                .iter()
                .find(|s| olv_sql::preview_select(s).is_ok())
                .or(p.statements.first())
                .cloned(),
            None => {
                let (text, cursor, selection) = self.doc.editor.read_with(cx, |e, _| {
                    (e.value().to_string(), e.cursor(), e.selected_range())
                });
                run_target(&text, cursor, selection).map(|(_, r)| text[r].to_owned())
            }
        };
        let Some(sql) = sql else { return };
        match olv_sql::preview_select(&sql) {
            Ok(select) => {
                let what = if sql
                    .split_whitespace()
                    .any(|w| w.eq_ignore_ascii_case("delete"))
                {
                    "delete"
                } else {
                    "change"
                };
                self.info(
                    Level::Info,
                    format!(
                        "Preview: the rows this statement would {what}. Nothing was changed;                          run it with {}+Enter when it looks right.",
                        mod_key()
                    ),
                );
                let busy = matches!(self.doc.run, RunState::Running { .. });
                self.preview(select.clone(), window, cx);
                if !busy {
                    self.doc.preview_sql = Some(select);
                }
            }
            Err(e) => {
                self.info(Level::Warning, e.message());
                self.doc.output_tab = OutputTab::Messages;
            }
        }
        self.doc.editor.update(cx, |e, cx| e.focus(window, cx));
        cx.notify();
    }

    /// Lays the SQL out, one clause per line: the selection if there is one,
    /// else the whole editor. Nothing runs; Ctrl+Z puts the old text back.
    fn format_sql(&mut self, _: &FormatSql, window: &mut Window, cx: &mut Context<Self>) {
        let dialect = match self.doc.active.and_then(|id| self.store.get(id)).map(|c| c.engine) {
            Some(Engine::Postgres) => olv_sql::FormatDialect::Postgres,
            Some(Engine::SqlServer) => olv_sql::FormatDialect::SqlServer,
            _ => olv_sql::FormatDialect::Generic,
        };
        let changed = self.doc.editor.update(cx, |e, cx| {
            let text = e.value().to_string();
            let sel = e.selected_range();
            let out = if !sel.is_empty() && sel.end <= text.len() {
                let part = &text[sel.clone()];
                let new = olv_sql::format_sql(part, dialect);
                if new == part {
                    return false;
                }
                e.replace(new, window, cx);
                true
            } else {
                if text.trim().is_empty() {
                    return false;
                }
                let new = olv_sql::format_sql(&text, dialect);
                if new == text {
                    return false;
                }
                e.replace_all(new, window, cx);
                true
            };
            e.focus(window, cx);
            out
        });
        if changed {
            self.refresh_target(cx);
            self.note(format!("Formatted · {}+Z to undo", mod_key()), window, cx);
        }
        cx.notify();
    }

    /// Explain: the plan for the statement under the cursor (or the
    /// selection), read with the engine's EXPLAIN. The statement itself is
    /// not run; EXPLAIN ANALYZE is left to the user to type.
    fn explain(&mut self, _: &ExplainQuery, window: &mut Window, cx: &mut Context<Self>) {
        let engine = self.active_config().map(|c| c.engine);
        let Some(prefix) = explain_prefix(engine) else {
            let what = engine.map(|e| e.label().to_string()).unwrap_or("this tab".into());
            self.info(
                Level::Warning,
                format!("Explain is not ready for {what} yet; type the plan query by hand."),
            );
            self.doc.output_tab = OutputTab::Messages;
            cx.notify();
            return;
        };
        let (text, cursor, selection) = self.doc.editor.read_with(cx, |e, _| {
            (e.value().to_string(), e.cursor(), e.selected_range())
        });
        let Some((_, range)) = run_target(&text, cursor, selection) else {
            return;
        };
        let stmt = text[range.clone()].trim().trim_end_matches(';').trim_end().to_owned();
        let sql = if stmt
            .split_whitespace()
            .next()
            .is_some_and(|w| w.eq_ignore_ascii_case("explain"))
        {
            stmt
        } else {
            format!("{prefix}{stmt}")
        };
        self.flash(vec![range], window, cx);
        self.doc.run_origins = vec![None];
        self.start(vec![sql], false, window, cx);
    }

    /// "/": the Databases side, with its find field focused.
    fn focus_side_find(&mut self, _: &FocusSideFind, window: &mut Window, cx: &mut Context<Self>) {
        self.show_side = true;
        self.focus_mode = false;
        self.side_view = SideView::Connections;
        let f = self.schema_filter.clone();
        f.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    fn run_script(&mut self, _: &RunScript, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.doc.editor.read_with(cx, |e, _| e.value().to_string());
        let parts = olv_sql::split(&text);
        let stmts: Vec<String> = parts.iter().map(|s| s.text(&text).to_owned()).collect();
        if !stmts.is_empty() {
            self.doc.run_origins = parts.iter().map(|s| Some(s.range.start)).collect();
            self.flash(parts.iter().map(|s| s.range.clone()).collect(), window, cx);
            self.start(stmts, false, window, cx);
        }
    }

    /// Puts the editor's cursor at a byte offset and focuses it.
    fn jump_to(&mut self, offset: usize, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.doc.editor.read(cx).value().to_string();
        let at = position_of(&text, offset);
        self.doc.editor.update(cx, |e, cx| {
            e.set_cursor_position(at, window, cx);
            e.focus(window, cx);
        });
    }

    /// Red squiggle under a failed statement; hovering shows the message.
    /// The editor drops it by itself on the next edit.
    fn mark_error(
        &mut self,
        range: std::ops::Range<usize>,
        message: String,
        cx: &mut Context<Self>,
    ) {
        self.doc.editor.update(cx, |e, cx| {
            let text = e.value().to_string();
            let (start, end) = (
                position_of(&text, range.start),
                position_of(&text, range.end),
            );
            if let Some(d) = e.diagnostics_mut() {
                d.clear();
                d.push(
                    Diagnostic::new(start..end, message).with_severity(DiagnosticSeverity::Error),
                );
            }
            // A box still up for the last error would point at old text.
            e.clear_diagnostic_popover(cx);
            cx.notify();
        });
    }

    /// Takes the squiggles away, and the hover box with them: the editor
    /// keeps that box separately and would leave it floating.
    fn clear_error_marks(&mut self, cx: &mut Context<Self>) {
        self.doc.editor.update(cx, |e, cx| {
            if let Some(d) = e.diagnostics_mut().filter(|d| !d.is_empty()) {
                d.clear();
                cx.notify();
            }
            e.clear_diagnostic_popover(cx);
        });
    }

    /// Checks the guards, then runs the statements one after another.
    fn start(
        &mut self,
        statements: Vec<String>,
        confirmed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let doc_id = self.doc.id();
        if !matches!(self.doc.run, RunState::Running { .. }) {
            // Any run replaces a preview; Preview marks its own afterwards.
            self.doc.preview_sql = None;
        }
        if matches!(self.doc.run, RunState::Running { .. }) {
            self.info(
                Level::Warning,
                "A statement is still running. Cancel it first (Ctrl+.).",
            );
            return;
        }
        // A new result replaces the grid: edits waiting to be saved would
        // be lost without a word.
        let unsaved = self.pending_edits(cx);
        if unsaved > 0 {
            self.info(
                Level::Warning,
                format!(
                    "{unsaved} grid change{} not saved yet: Save or Discard them first.",
                    if unsaved == 1 { " is" } else { "s are" }
                ),
            );
            cx.notify();
            return;
        }
        self.doc.edit_note = None;
        self.doc.lost_run = None;
        let ConnState::Connected { session, .. } = &self.doc.conn else {
            self.info(
                Level::Warning,
                "Connect to a database first: pick one on the left.",
            );
            self.doc.output_tab = OutputTab::Messages;
            cx.notify();
            return;
        };
        let session = session.clone();
        let Some(config) = self.active_config().cloned() else {
            return;
        };

        if config.is_read_only() {
            if let Some(w) = statements.iter().find(|s| !olv_sql::is_read_only(s)) {
                let first = w.lines().next().unwrap_or_default().to_owned();
                self.info(
                    Level::Error,
                    format!("{} is read-only, so this was not run: {first}", config.name),
                );
                self.doc.output_tab = OutputTab::Messages;
                cx.notify();
                return;
            }
        }

        if !confirmed {
            if let Some(d) = statements.iter().find_map(|s| olv_sql::classify(s)) {
                let target = d.target.map(|t| format!(" ({t})")).unwrap_or_default();
                let confirm = config.confirms_by_name().then(|| {
                    cx.new(|cx| {
                        InputState::new(window, cx)
                            .placeholder(format!("Type {} to confirm", config.name))
                    })
                });
                // Keyboard first: focus goes where typing is needed (the
                // name field on Prod, otherwise the banner itself).
                let focus = cx.focus_handle();
                match &confirm {
                    Some(input) => input.update(cx, |s, cx| s.focus(window, cx)),
                    None => focus.focus(window, cx),
                }
                self.doc.pending = Some(PendingDanger {
                    statements,
                    message: format!("{}{target} on {}", d.kind.message(), config.name),
                    confirm,
                    focus,
                });
                self.doc.output_tab = OutputTab::Results;
                self.show_output = true;
                cx.notify();
                return;
            }
        }
        self.doc.pending = None;

        let manual = self.doc.commit_mode == CommitMode::Manual;
        let mut need_begin = manual && !self.doc.tx_open;
        let mut in_tx = manual && self.doc.tx_open;
        self.doc.table.update(cx, |t, cx| {
            t.delegate_mut().reset(Vec::new());
            t.refresh(cx);
        });
        // New rows: the old filter's words may not fit them.
        self.doc.filter_bar = None;
        // A server sort is set again by `sort_on_server` after this.
        self.doc.server_base = None;
        self.doc
            .table
            .update(cx, |t, _| t.delegate_mut().server_sort = None);
        self.doc.result_tabs.clear();
        self.doc.shown_result = 0;
        self.doc.run_index = 0;
        self.doc.more = false;
        self.doc.page_at = None;
        let ws = cx.entity().downgrade();
        self.doc.table.update(cx, |t, _| {
            t.delegate_mut().on_load_more = Some(std::rc::Rc::new(move |window, cx| {
                let _ = ws.update(cx, |this, cx| {
                    if this.doc.id() == doc_id {
                        this.fetch_page(this.page_rows, window, cx);
                    }
                });
            }));
        });
        self.doc.error_at = None;
        self.clear_error_marks(cx);
        self.doc.run = RunState::Running {
            started: Instant::now(),
            cancelling: false,
        };
        self.doc.run_started = Some(Instant::now());
        self.doc.output_tab = OutputTab::Results;

        let mailbox = Mailbox::new();
        let out = mailbox.clone();
        self.doc.run_statements = statements.clone();
        let page_rows = self.page_rows;
        // The statements run in a spawned task; the UI only reads the mailbox.
        let _ = io::spawn(async move {
            let mut s = session.lock().await;
            let last = statements.len().saturating_sub(1);
            for (i, sql) in statements.into_iter().enumerate() {
                let wrote = !olv_sql::is_read_only(&sql);
                let mut began_here = false;
                if need_begin && wrote {
                    if let Err(e) = s.begin().await {
                        out.push(RunEvent::StatementDone {
                            sql,
                            result: Err(e),
                            wrote: false,
                        });
                        break;
                    }
                    need_begin = false;
                    began_here = true;
                }
                // Inside the user's transaction: a failure undoes only this
                // statement, the work before it still waits for Commit.
                let guarded = in_tx && s.statement_guard().await;
                let mut sink = MailboxSink {
                    out: out.clone(),
                    sent: 0,
                };
                // The last statement's rows come a page at a time; earlier
                // ones (Run all) come whole, since one session pages one.
                let result = if i == last {
                    s.execute_paged(&sql, page_rows, &mut sink).await
                } else {
                    s.execute(&sql, &mut sink).await
                };
                let failed = result.is_err();
                if guarded {
                    s.statement_guard_end(!failed).await;
                }
                if began_here {
                    if failed {
                        // The transaction holds nothing but this failure:
                        // end it, or it would stay open and broken unseen.
                        let _ = s.rollback().await;
                    } else {
                        in_tx = true;
                    }
                }
                out.push(RunEvent::StatementDone { sql, result, wrote });
                if failed {
                    break;
                }
            }
            out.push(RunEvent::Finished);
        });

        self.watch_run(doc_id, mailbox, window, cx);
    }

    /// Drains the run's mailbox once per frame. Also repaints every ~250 ms
    /// so the elapsed timer in the footer moves while a slow query runs.
    fn watch_run(
        &mut self,
        doc_id: EntityId,
        mailbox: Mailbox<RunEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.doc._ticker = Some(cx.spawn_in(window, async move |this, cx| {
            let mut ticks = 0u32;
            loop {
                cx.background_executor().timer(io::TICK).await;
                ticks += 1;
                let events = mailbox.drain();
                let finished = events.iter().any(|e| matches!(e, RunEvent::Finished));
                let alive = this
                    .update_in(cx, |this, window, cx| {
                        let _ = this.in_doc(doc_id, |this| {
                            let had_events = !events.is_empty();
                            for ev in events {
                                this.on_run_event(ev, window, cx);
                            }
                            if had_events || ticks.is_multiple_of(15) {
                                cx.notify();
                            }
                        });
                    })
                    .is_ok();
                if finished || !alive {
                    break;
                }
            }
        }));
        cx.notify();
    }

    fn on_run_event(&mut self, ev: RunEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            RunEvent::Columns(cols) => {
                // A new result: park the shown one in its tab, show the new one.
                let sql = self
                    .doc
                    .run_statements
                    .get(self.doc.run_index)
                    .cloned()
                    .unwrap_or_default();
                let parked = self.doc.table.update(cx, |t, cx| {
                    let d = t.delegate_mut();
                    let old = (!d.result.columns.is_empty()).then(|| d.take());
                    d.reset(cols);
                    t.refresh(cx);
                    old
                });
                if let (Some(old), Some(tab)) =
                    (parked, self.doc.result_tabs.get_mut(self.doc.shown_result))
                {
                    tab.set = Some(old);
                }
                self.doc.result_tabs.push(ResultTab {
                    name: source_table(&sql).unwrap_or_else(|| "result".into()),
                    sql,
                    set: None,
                });
                self.doc.shown_result = self.doc.result_tabs.len() - 1;
            }
            RunEvent::Rows(rows) => {
                let viewed = self.doc.table.update(cx, |t, cx| {
                    let d = t.delegate_mut();
                    d.push_rows(rows);
                    let viewed = d.sort.is_some() || d.filter.is_some();
                    t.refresh(cx);
                    viewed
                });
                // A new page joins the sort and the filter.
                if viewed {
                    self.refresh_view(cx);
                }
            }
            RunEvent::StatementDone { sql, result, wrote } => {
                let connection = self
                    .active_config()
                    .map(|c| c.name.clone())
                    .unwrap_or_default();
                let origin = self
                    .doc
                    .run_origins
                    .get(self.doc.run_index)
                    .copied()
                    .flatten();
                self.doc.run_index += 1;
                match result {
                    Ok(summary) => {
                        for n in &summary.notices {
                            self.info(Level::Info, n.clone());
                        }
                        if wrote && self.doc.commit_mode == CommitMode::Manual {
                            if !self.doc.tx_open {
                                self.doc.tx_since = Some(Instant::now());
                            }
                            self.doc.tx_open = true;
                            self.doc.tx_statements += 1;
                        }
                        if is_ddl(&sql) {
                            self.refresh_tables(window, cx);
                        }
                        self.remember(&sql, Ok(&summary));
                        if !wrote {
                            self.doc.result_sql = Some(sql.clone());
                            self.check_editable(sql.clone(), window, cx);
                        }
                        self.doc.more = summary.more;
                        if summary.more {
                            self.arm_page_idle(window, cx);
                        }
                        self.doc.log.push(LogEntry {
                            sql,
                            connection,
                            ok: true,
                            detail: summary_line(&summary),
                        });
                        self.doc.run = RunState::Done(summary);
                    }
                    Err(e) => {
                        let mut text = match &e.code {
                            Some(code) => format!("[{code}] {}", e.message),
                            None => e.message.clone(),
                        };
                        // Map the server's character position back to the editor.
                        self.doc.error_at = match (e.position, origin) {
                            (Some(p), Some(o)) => {
                                let byte = sql
                                    .char_indices()
                                    .nth(p)
                                    .map(|(b, _)| b)
                                    .unwrap_or(sql.len());
                                Some(o + byte)
                            }
                            _ => None,
                        };
                        // Underline it: from the server's spot to the end of that
                        // word, or the whole statement when it gave no spot.
                        if let (Some(o), false) = (origin, e.kind == ErrorKind::Cancelled) {
                            let range = match self.doc.error_at {
                                Some(at) => at..word_end(&sql, at - o) + o,
                                None => o..o + sql.len(),
                            };
                            let mark = if e.code.as_deref() == Some(plain_errors::BROKEN_TX) {
                                format!("{}\n{}", e.message, plain_errors::BROKEN_TX_PLAIN)
                            } else {
                                e.message.clone()
                            };
                            self.mark_error(range, mark, cx);
                        }
                        if let Some(p) = e.position {
                            text.push_str(&format!(" (at character {})", p + 1));
                        }
                        if let Some(h) = &e.hint {
                            text.push_str(&format!(". Hint: {h}"));
                        }
                        let level = if e.kind == ErrorKind::Cancelled {
                            Level::Warning
                        } else {
                            Level::Error
                        };
                        self.info(level, text);
                        if e.kind != ErrorKind::Cancelled {
                            self.remember(&sql, Err(()));
                        }
                        self.doc.log.push(LogEntry {
                            sql,
                            connection,
                            ok: false,
                            detail: e.message.clone(),
                        });
                        let lost = e.kind == ErrorKind::Connect;
                        self.doc.run = RunState::Failed(e);
                        if lost {
                            // This statement and the ones after it never ran.
                            let rest = self
                                .doc
                                .run_statements
                                .get(self.doc.run_index.saturating_sub(1)..)
                                .map(<[String]>::to_vec)
                                .unwrap_or_default();
                            self.connection_lost(rest, window, cx);
                        }
                    }
                }
            }
            RunEvent::Fetched(result) => {
                let loaded = self.doc.table.read(cx).delegate().result.rows.len() as u64;
                match result {
                    Ok(page) => {
                        for n in &page.notices {
                            self.info(Level::Info, n.clone());
                        }
                        self.doc.more = page.more;
                        if page.more {
                            self.arm_page_idle(window, cx);
                        }
                        // The footer counts the whole result, not this page.
                        self.doc.run = RunState::Done(Summary {
                            rows: loaded,
                            ..page
                        });
                    }
                    Err(e) => {
                        self.doc.more = false;
                        let level = if e.kind == ErrorKind::Cancelled {
                            Level::Warning
                        } else {
                            Level::Error
                        };
                        self.info(level, format!("Fetching more rows stopped: {}", e.message));
                        let lost = e.kind == ErrorKind::Connect;
                        self.doc.run = RunState::Failed(e);
                        if lost {
                            self.connection_lost(Vec::new(), window, cx);
                        }
                    }
                }
            }
            RunEvent::Finished => {
                if matches!(self.doc.run, RunState::Running { .. }) {
                    self.doc.run = RunState::Idle;
                }
                // A script: the footer shows only its last statement, so say
                // how much of it ran and how long it all took.
                let total = self.doc.run_statements.len();
                if total > 1 {
                    let ran = self.doc.run_index.min(total);
                    let ok = matches!(self.doc.run, RunState::Done(_));
                    let took = self.doc.run_started.map(|t| took(t.elapsed()));
                    let what = if ok {
                        format!("Ran {} statements", fmt_count(ran as u64))
                    } else {
                        format!(
                            "Stopped at statement {} of {}",
                            fmt_count(ran as u64),
                            fmt_count(total as u64)
                        )
                    };
                    let text = match took {
                        Some(t) => format!("{what} in {t}."),
                        None => format!("{what}."),
                    };
                    self.info(Level::Info, text);
                }
                self.sync_more(cx);
            }
        }
        cx.notify();
    }

    // ---- paging -----------------------------------------------------------------------

    /// Rows of the newest result still wait on the server, and it is the
    /// one shown.
    pub(crate) fn can_fetch_more(&self, cx: &App) -> bool {
        self.doc.more
            && self.doc.shown_result + 1 >= self.doc.result_tabs.len()
            && !matches!(self.doc.run, RunState::Running { .. })
            && matches!(self.doc.conn, ConnState::Connected { .. })
            && self.doc.table.read(cx).delegate().result.rows.len() < FETCH_LIMIT
    }

    /// Lets scrolling near the end ask for the next page, when there is one.
    fn sync_more(&mut self, cx: &mut Context<Self>) {
        let on = self.can_fetch_more(cx);
        self.doc
            .table
            .update(cx, |t, _| t.delegate_mut().has_more = on);
    }

    /// Loads up to `n` more rows of the paused query into the grid (never
    /// past [`FETCH_LIMIT`]).
    pub(crate) fn fetch_page(&mut self, n: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_fetch_more(cx) {
            return;
        }
        let ConnState::Connected { session, .. } = &self.doc.conn else {
            return;
        };
        let session = session.clone();
        let loaded = self.doc.table.read(cx).delegate().result.rows.len();
        let n = n.min(FETCH_LIMIT - loaded);
        let doc_id = self.doc.id();
        self.doc
            .table
            .update(cx, |t, _| t.delegate_mut().has_more = false);
        self.doc.run = RunState::Running {
            started: Instant::now(),
            cancelling: false,
        };
        let mailbox = Mailbox::new();
        let out = mailbox.clone();
        let _ = io::spawn(async move {
            let mut s = session.lock().await;
            let mut sink = MailboxSink {
                out: out.clone(),
                sent: loaded,
            };
            let result = s.fetch_more(n, &mut sink).await;
            out.push(RunEvent::Fetched(result));
            out.push(RunEvent::Finished);
        });
        self.watch_run(doc_id, mailbox, window, cx);
        cx.notify();
    }

    fn fetch_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.fetch_page(self.page_rows, window, cx);
    }

    /// The toolbar's rows picker: takes effect on the next read and the
    /// next "Fetch next"; saved with the other settings.
    pub(crate) fn set_page_rows(&mut self, n: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.page_rows = n;
        self.save_settings("Rows per page");
        self.note(
            format!("Reads show {} rows at a time.", fmt_count(n as u64)),
            window,
            cx,
        );
        cx.notify();
    }

    fn fetch_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.fetch_page(FETCH_LIMIT, window, cx);
    }

    /// Closes the paused query once it has sat for [`PAGE_IDLE`].
    fn arm_page_idle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let at = Instant::now();
        self.doc.page_at = Some(at);
        let doc_id = self.doc.id();
        self.doc._page_idle = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(PAGE_IDLE).await;
            let _ = this.update(cx, |this, cx| {
                this.in_doc(doc_id, |this| {
                    if this.doc.more && this.doc.page_at == Some(at) {
                        this.close_paged(cx);
                        this.info(
                            Level::Info,
                            "The paused query was closed after 10 minutes without use, \
                             so it does not hold the server. Run it again to load more rows.",
                        );
                    }
                });
                cx.notify();
            });
        }));
    }

    /// Ends the paused query on the server; the rows shown stay.
    pub(crate) fn close_paged(&mut self, cx: &mut Context<Self>) {
        if !self.doc.more {
            return;
        }
        self.doc.more = false;
        self.doc.page_at = None;
        if let RunState::Done(s) = &mut self.doc.run {
            s.more = false;
        }
        self.doc
            .table
            .update(cx, |t, _| t.delegate_mut().has_more = false);
        if let ConnState::Connected { session, .. } = &self.doc.conn {
            let session = session.clone();
            let _ = io::spawn(async move { session.lock().await.close_paged().await });
        }
    }

    /// The server dropped the session (restart, network, idle kill). Reconnect
    /// once, say what happened, and offer to run the lost statements again;
    /// never re-run by itself, since a write may already have landed.
    fn connection_lost(&mut self, rest: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.doc.active else { return };
        if self.doc.tx_open {
            self.info(
                Level::Warning,
                "The open transaction ended with the connection; the server rolled it back.",
            );
        }
        self.doc.tx_open = false;
        self.doc.tx_statements = 0;
        self.doc.tx_since = None;
        self.info(Level::Warning, "Connection lost. Reconnecting…");
        self.doc.conn = ConnState::Disconnected;
        self.doc.lost_run = (!rest.is_empty()).then_some(rest);
        // Manual commit is a guard the user turned on in this tab: a dropped
        // connection must not quietly turn it back into auto-commit.
        let mode = self.doc.commit_mode;
        self.connect(id, window, cx);
        self.doc.commit_mode = mode;
    }

    fn run_again(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(statements) = self.doc.lost_run.take() {
            self.doc.run_origins = vec![None; statements.len()];
            self.start(statements, false, window, cx);
        }
    }

    /// Enter in the danger guard: runs only once the typed name matches.
    fn confirm_danger(&mut self, _: &ConfirmDanger, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = &self.doc.pending else { return };
        let name = self
            .active_config()
            .map(|c| c.name.clone())
            .unwrap_or_default();
        let ok = p
            .confirm
            .as_ref()
            .is_none_or(|i| i.read(cx).value().trim() == name);
        if ok {
            let p = self.doc.pending.take().expect("checked above");
            // The banner (and its focused field) goes away: give the keyboard
            // back to the editor so Commit/Rollback shortcuts keep working.
            self.doc.editor.update(cx, |e, cx| e.focus(window, cx));
            self.start(p.statements, true, window, cx);
        }
    }

    /// Esc in the danger guard: nothing runs, and typing goes back to the editor.
    fn cancel_danger(&mut self, _: &CancelDanger, window: &mut Window, cx: &mut Context<Self>) {
        if self.doc.pending.take().is_some() {
            self.info(Level::Info, "Cancelled. Nothing was run.");
            self.doc.editor.update(cx, |e, cx| e.focus(window, cx));
            cx.notify();
        }
    }

    fn cancel_query(&mut self, _: &CancelQuery, _: &mut Window, cx: &mut Context<Self>) {
        if let (RunState::Running { cancelling, .. }, ConnState::Connected { cancel, .. }) =
            (&mut self.doc.run, &self.doc.conn)
        {
            if *cancelling {
                return; // already asked; the server is on it
            }
            *cancelling = true;
            cancel.cancel();
            self.info(Level::Warning, "Cancel requested.");
            cx.notify();
        }
    }

    fn finish_transaction(&mut self, commit: bool, window: &mut Window, cx: &mut Context<Self>) {
        let doc_id = self.doc.id();
        // A broken transaction the tab did not start (a typed BEGIN) can
        // still be rolled back from the error's button.
        let broken = !commit
            && matches!(&self.doc.run, RunState::Failed(e) if e.code.as_deref() == Some(plain_errors::BROKEN_TX));
        if !self.doc.tx_open && !broken {
            return;
        }
        let ConnState::Connected { session, .. } = &self.doc.conn else {
            return;
        };
        let session = session.clone();
        let n = self.doc.tx_statements;
        // Ending the transaction ends a paused query in it (the session
        // closes it first either way).
        self.doc.more = false;
        self.doc.page_at = None;
        self.doc
            .table
            .update(cx, |t, _| t.delegate_mut().has_more = false);
        let pending = io::spawn(async move {
            let mut s = session.lock().await;
            if commit {
                s.commit().await
            } else {
                s.rollback().await
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let executor = cx.background_executor().clone();
            let result = pending
                .wait(&executor)
                .await
                .map_err(DriverError::query)
                .and_then(|r| r);
            let _ = this.update(cx, |this, cx| {
                let _ = this.in_doc(doc_id, |this| {
                    match result {
                        Ok(()) => {
                            this.doc.tx_open = false;
                            this.doc.tx_statements = 0;
                            this.doc.tx_since = None;
                            let verb = if commit { "Committed" } else { "Rolled back" };
                            if n == 0 {
                                this.info(Level::Info, format!("{verb}. The tab is ready to run again."));
                            } else {
                                this.info(
                                    Level::Info,
                                    format!("{verb} {n} statement{}.", if n == 1 { "" } else { "s" }),
                                );
                            }
                            if let RunState::Failed(e) = &this.doc.run {
                                if e.code.as_deref() == Some(plain_errors::BROKEN_TX) {
                                    this.doc.run = RunState::Idle;
                                }
                            }
                        }
                        Err(e) => this.info(Level::Error, e.message),
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    fn commit(&mut self, _: &Commit, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_transaction(true, window, cx);
    }

    fn rollback(&mut self, _: &Rollback, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_transaction(false, window, cx);
    }

    fn toggle_commit_mode(&mut self, _: &ToggleCommitMode, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(e) = self
            .active_config()
            .map(|c| c.engine)
            .filter(|e| !e.has_transactions())
        {
            self.info(
                Level::Info,
                format!(
                    "{} has no transactions: every statement is saved when it runs.",
                    e.label()
                ),
            );
        } else if self.doc.tx_open {
            self.info(
                Level::Warning,
                "Commit or roll back before switching to auto-commit.",
            );
        } else {
            self.doc.commit_mode = match self.doc.commit_mode {
                CommitMode::Auto => CommitMode::Manual,
                CommitMode::Manual => CommitMode::Auto,
            };
        }
        cx.notify();
    }

    /// Peeks at a table from the schema tree. The editor is left alone: the
    /// user's SQL is never replaced as a side effect.
    fn preview(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        self.doc.run_origins = vec![None];
        self.start(
            vec![sql.trim_end_matches(';').to_owned()],
            false,
            window,
            cx,
        );
    }

    // ---- new connection form ----------------------------------------------

    fn open_form(&mut self, _: &NewConnection, window: &mut Window, cx: &mut Context<Self>) {
        self.open_conn_form(None, window, cx);
    }

    /// The same dialog, filled with a saved connection. Saving keeps its id,
    /// so tabs, history and tunnels stay pointed at it.
    pub(crate) fn edit_connection(
        &mut self,
        id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.form.as_ref().is_some_and(|f| f.editing != Some(id)) {
            self.form = None;
        }
        self.open_conn_form(Some(id), window, cx);
    }

    fn open_conn_form(&mut self, edit: Option<Uuid>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(f) = &self.form {
            f.name.update(cx, |s, cx| s.focus(window, cx));
            return;
        }
        let saved = edit.and_then(|id| self.store.get(id).cloned());
        let has_password = saved
            .as_ref()
            .is_some_and(|c| matches!(self.secrets.get(c.id), Ok(Some(_))));
        // Read focus before a field takes it, so closing gives it back.
        let before = window.focused(cx);
        let field =
            |placeholder: &str, value: &str, window: &mut Window, cx: &mut Context<Self>| {
                let (p, v) = (placeholder.to_owned(), value.to_owned());
                cx.new(|cx| InputState::new(window, cx).placeholder(p).default_value(v))
            };
        // A saved connection shows its own engine's hints, not PostgreSQL's.
        let hints = EngineDefaults::of(saved.as_ref().map_or(Engine::Postgres, |c| c.engine));
        let url = field(hints.url_hint, "", window, cx);
        let url_changes =
            cx.subscribe_in(&url, window, |this, url, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::Change) {
                    let text = url.read(cx).value().to_string();
                    this.fill_from_url(&text, window, cx);
                }
            });
        let s = saved.as_ref();
        let or =
            |v: Option<&String>, default: &str| v.cloned().unwrap_or_else(|| default.to_owned());
        let key_path = s.and_then(|c| match &c.ssh_auth {
            Some(olv_core::SshAuth::Key { path }) => Some(path.clone()),
            _ => None,
        });
        let (host, database, user, path) = match s {
            Some(c) => (
                field("localhost", &or(c.host.as_ref(), ""), window, cx),
                field(
                    hints.database_hint,
                    &or(c.database.as_ref(), ""),
                    window,
                    cx,
                ),
                field(hints.user, &or(c.user.as_ref(), ""), window, cx),
                field(
                    "C:\\data\\app.sqlite",
                    &or(c.path.as_ref().or(key_path.as_ref()), ""),
                    window,
                    cx,
                ),
            ),
            None => (
                field("localhost", "localhost", window, cx),
                field("postgres", "postgres", window, cx),
                field("postgres", "postgres", window, cx),
                field("C:\\data\\app.sqlite", "", window, cx),
            ),
        };
        let name_hint = [&host, &database, &user, &path]
            .into_iter()
            .map(|e| {
                cx.subscribe_in(e, window, |this, _, ev: &InputEvent, window, cx| {
                    if matches!(ev, InputEvent::Change) {
                        this.refresh_name_hint(window, cx);
                    }
                })
            })
            .collect();
        let engine = s.map_or(Engine::Postgres, |c| c.engine);
        let port = s
            .and_then(|c| c.port)
            .map_or_else(|| "5432".to_owned(), |p| p.to_string());
        let password_hint = if has_password {
            "Saved. Type to change it"
        } else {
            ""
        };
        let ssh_auth = match s.and_then(|c| c.ssh_auth.as_ref()) {
            Some(olv_core::SshAuth::Key { .. }) => SshAuthChoice::Key,
            Some(olv_core::SshAuth::Agent) => SshAuthChoice::Agent,
            _ => SshAuthChoice::Password,
        };
        let name = field(
            "",
            &s.map(|c| c.name.clone()).unwrap_or_default(),
            window,
            cx,
        );
        let tls = s.map(|c| c.tls()).unwrap_or_default();
        let tls_file =
            |v: &Option<String>, hint: &str, window: &mut Window, cx: &mut Context<Self>| {
                field(hint, v.as_deref().unwrap_or(""), window, cx)
            };
        let ca_file = tls_file(&tls.ca_file, "Empty: the CAs this PC trusts", window, cx);
        let cert_file = tls_file(&tls.cert_file, "client.crt (PEM)", window, cx);
        let key_file = tls_file(&tls.key_file, "client.key (PEM)", window, cx);
        let has_key_passphrase = saved.as_ref().is_some_and(|c| {
            matches!(
                self.secrets.get(olv_core::key_passphrase_id(c.id)),
                Ok(Some(_))
            )
        });
        let passphrase_hint = match has_key_passphrase {
            true => "Saved in the keychain (type to change)",
            false => "Only if the key has one",
        };
        let key_passphrase = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(passphrase_hint)
        });
        // New: the URL first (paste and go). Editing: the name.
        if edit.is_some() {
            name.update(cx, |s, cx| s.focus(window, cx));
        } else {
            url.update(cx, |s, cx| s.focus(window, cx));
        }
        self.form = Some(ConnectionForm {
            editing: edit,
            has_password,
            engine,
            environment: s.map_or(Environment::Local, |c| c.environment),
            read_only: s.is_some_and(|c| c.is_read_only()),
            manual_commit: s.is_some_and(|c| c.commit_mode() == CommitMode::Manual),
            confirm_by_name: s.is_some_and(|c| c.confirms_by_name()),
            url,
            focus: cx.focus_handle(),
            before,
            test: ConnTest::Idle,
            test_run: 0,
            _edits: Vec::new(),
            _url_changes: url_changes,
            _name_hint: name_hint,
            name,
            host,
            port: field("5432", &port, window, cx),
            database,
            user,
            password: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder(password_hint)
            }),
            path,
            ssh_auth,
            via: s.and_then(|c| c.via),
            tls_mode: tls.mode,
            tls_touched: s.is_some_and(|c| c.tls.is_some()),
            ca_file,
            cert_file,
            key_file,
            key_passphrase,
            error: None,
        });
        if let Some(f) = &self.form {
            let watched = [
                &f.host,
                &f.port,
                &f.database,
                &f.user,
                &f.password,
                &f.path,
                &f.ca_file,
                &f.cert_file,
                &f.key_file,
                &f.key_passphrase,
            ]
            .map(|e| e.clone());
            let edits = watched
                .iter()
                .map(|e| {
                    cx.subscribe_in(e, window, |this, _, ev: &InputEvent, _, cx| {
                        if matches!(ev, InputEvent::Change) {
                            this.forget_test(cx);
                        }
                    })
                })
                .collect();
            if let Some(f) = &mut self.form {
                f._edits = edits;
            }
        }
        self.refresh_name_hint(window, cx);
        cx.notify();
    }

    /// The fields changed: the last test result no longer says anything
    /// about them.
    fn forget_test(&mut self, cx: &mut Context<Self>) {
        if let Some(f) = &mut self.form {
            if !matches!(f.test, ConnTest::Idle) {
                f.test = ConnTest::Idle;
                f.test_run += 1;
                cx.notify();
            }
        }
    }

    /// The empty Name field shows the name the connection will get.
    fn refresh_name_hint(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = &self.form else { return };
        let read = |e: &Entity<InputState>| e.read(cx).value().trim().to_owned();
        let path = read(&f.path);
        let hint = if f.engine == Engine::Sqlite && path.is_empty() {
            "Named after the file if left empty".to_owned()
        } else {
            crate::conn_url::default_name(
                f.engine,
                &read(&f.host),
                &read(&f.database),
                &read(&f.user),
                &path,
            )
        };
        f.name
            .clone()
            .update(cx, |s, cx| s.set_placeholder(hint, window, cx));
    }

    fn close_form(&mut self, _: &ConnDialogClose, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(f) = self.form.take() {
            match f.before {
                Some(h) => h.focus(window, cx),
                None => self.doc.editor.update(cx, |e, cx| e.focus(window, cx)),
            }
        }
        cx.notify();
    }

    fn submit_form(&mut self, _: &ConnDialogSubmit, window: &mut Window, cx: &mut Context<Self>) {
        self.save_form(window, cx);
    }

    /// Picking an engine fills its usual port, user and database, and its
    /// hints. A database the user typed stays.
    fn pick_engine(&mut self, e: Engine, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else { return };
        // A saved connection keeps its kind; make a new one for another.
        if form.engine != e && form.editing.is_none() {
            let (old, new) = (EngineDefaults::of(form.engine), EngineDefaults::of(e));
            set_input(&form.port, new.port, window, cx);
            set_input(&form.user, new.user, window, cx);
            if form.database.read(cx).value().trim() == old.database {
                set_input(&form.database, new.database, window, cx);
            }
            form.database
                .update(cx, |s, cx| s.set_placeholder(new.database_hint, window, cx));
            form.url
                .update(cx, |s, cx| s.set_placeholder(new.url_hint, window, cx));
            form.engine = e;
            form.test = ConnTest::Idle;
            form.error = None;
            self.refresh_name_hint(window, cx);
        }
        cx.notify();
    }

    /// A pasted URL fills the fields it names; half-typed text fills nothing.
    pub(crate) fn fill_from_url(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(u) = crate::conn_url::parse(text) else {
            return;
        };
        if let Some(e) = u.engine {
            self.pick_engine(e, window, cx);
        }
        let Some(f) = &mut self.form else { return };
        let port = u.port.map(|p| p.to_string());
        for (input, value) in [
            (&f.host, u.host.as_deref()),
            (&f.port, port.as_deref()),
            (&f.database, u.database.as_deref()),
            (&f.user, u.user.as_deref()),
            (&f.password, u.password.as_deref()),
            (&f.path, u.path.as_deref()),
            (&f.ca_file, u.ca_file.as_deref()),
            (&f.cert_file, u.cert_file.as_deref()),
            (&f.key_file, u.key_file.as_deref()),
        ] {
            if let Some(v) = value {
                set_input(input, v, window, cx);
            }
        }
        if let Some(mode) = u.tls_mode {
            f.tls_mode = mode;
            f.tls_touched = true;
        }
        f.test = ConnTest::Idle;
        f.error = None;
        // Setting a field in code sends no change event.
        self.refresh_name_hint(window, cx);
        cx.notify();
    }

    /// The connection the dialog describes, and the password typed (may be
    /// empty). `None` after putting the reason in the dialog.
    fn form_config(&mut self, cx: &mut Context<Self>) -> Option<(ConnectionConfig, String)> {
        let saved = self
            .form
            .as_ref()?
            .editing
            .and_then(|id| self.store.get(id).cloned());
        let form = self.form.as_mut()?;
        let read =
            |e: &Entity<InputState>, cx: &Context<Self>| e.read(cx).value().trim().to_owned();
        let fail = |form: &mut ConnectionForm, why: &str| {
            form.error = Some(why.to_owned());
            form.test = ConnTest::Idle;
            None
        };
        let (host, database, user, path) = (
            read(&form.host, cx),
            read(&form.database, cx),
            read(&form.user, cx),
            read(&form.path, cx),
        );
        let mut name = read(&form.name, cx);
        if name.is_empty() {
            name = crate::conn_url::default_name(form.engine, &host, &database, &user, &path);
        }
        // Editing keeps what the dialog does not show (folder,
        // start-up SQL) and the id everything points at.
        let mut config = match saved {
            Some(mut c) => {
                c.name = name;
                c
            }
            None => ConnectionConfig::new(name, form.engine),
        };
        config.environment = form.environment;
        if form.engine != Engine::Ssh {
            config.read_only = Some(form.read_only);
            config.commit_mode = form.engine.has_transactions().then_some(if form.manual_commit {
                CommitMode::Manual
            } else {
                CommitMode::Auto
            });
            config.confirm_by_name = Some(form.confirm_by_name);
        }
        if form.engine != Engine::Sqlite {
            config.via = form.via;
        }
        let port = read(&form.port, cx);
        if form.engine != Engine::Sqlite && !port.is_empty() && port.parse::<u16>().is_err() {
            return fail(form, "The port is a number from 1 to 65535.");
        }
        match form.engine {
            Engine::Sqlite => {
                if path.is_empty() {
                    return fail(form, "Enter the SQLite file path.");
                }
                config.path = Some(path);
                config.port = None;
            }
            Engine::Ssh => {
                config.host = Some(host).filter(|s| !s.is_empty());
                config.port = port.parse().ok().or(Some(22));
                config.user = Some(user).filter(|s| !s.is_empty());
                config.ssh_auth = Some(match form.ssh_auth {
                    SshAuthChoice::Password => olv_core::SshAuth::Password,
                    SshAuthChoice::Agent => olv_core::SshAuth::Agent,
                    SshAuthChoice::Key => {
                        if path.is_empty() {
                            return fail(
                                form,
                                "Enter the private key file, e.g. ~/.ssh/id_ed25519.",
                            );
                        }
                        // Said here, not after a host key question in the
                        // terminal.
                        if !crate::ssh::expand(&path).is_file() {
                            return fail(form, &format!("There is no key file at {path}."));
                        }
                        olv_core::SshAuth::Key { path }
                    }
                });
                if config.host.is_none() || config.user.is_none() {
                    return fail(form, "An SSH host needs a host name and a user.");
                }
            }
            _ => {
                if host.is_empty() {
                    return fail(form, "Enter the host, e.g. localhost or 10.0.0.5.");
                }
                config.host = Some(host);
                config.port = port.parse().ok();
                config.database = Some(database).filter(|s| !s.is_empty());
                config.user = Some(user).filter(|s| !s.is_empty());
                if has_tls_settings(form.engine) {
                    let opt = |s: String| Some(s).filter(|s| !s.is_empty());
                    let client =
                        form.tls_mode != TlsMode::Off && takes_client_certificate(form.engine);
                    let tls = TlsSettings {
                        mode: form.tls_mode,
                        ca_file: opt(read(&form.ca_file, cx)).filter(|_| form.tls_mode.checks_ca()),
                        cert_file: opt(read(&form.cert_file, cx)).filter(|_| client),
                        key_file: opt(read(&form.key_file, cx)).filter(|_| client),
                        key_passphrase: None,
                    };
                    if tls.cert_file.is_some() != tls.key_file.is_some() {
                        return fail(
                            form,
                            "A client certificate needs both files: the certificate and its key.",
                        );
                    }
                    // Said here, not as a failed connect later.
                    for (what, file) in [
                        ("CA file", &tls.ca_file),
                        ("certificate file", &tls.cert_file),
                        ("key file", &tls.key_file),
                    ] {
                        if let Some(f) = file {
                            if !crate::ssh::expand(f).is_file() {
                                return fail(form, &format!("There is no {what} at {f}."));
                            }
                        }
                    }
                    config.tls = (tls != TlsSettings::default()).then_some(tls);
                }
            }
        }
        // A deleted or looping chain is said here, before saving.
        if config.via.is_some() {
            let mut all: Vec<ConnectionConfig> = self
                .store
                .all()
                .iter()
                .filter(|c| c.id != config.id)
                .cloned()
                .collect();
            all.push(config.clone());
            if let Err(why) = olv_core::ssh_route(&all, &config) {
                return fail(form, &why);
            }
        }
        form.error = None;
        Some((config, read(&form.password, cx)))
    }

    fn save_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((config, password)) = self.form_config(cx) else {
            cx.notify();
            return;
        };
        if !password.is_empty() {
            if let Err(e) = self.secrets.set(config.id, &password) {
                if let Some(f) = &mut self.form {
                    f.error = Some(e.to_string());
                }
                cx.notify();
                return;
            }
        }
        // The key's passphrase: kept while a key file is set, gone with it.
        let passphrase_id = olv_core::key_passphrase_id(config.id);
        let passphrase = self
            .form
            .as_ref()
            .map(|f| f.key_passphrase.read(cx).value().to_string())
            .unwrap_or_default();
        let has_key = config.tls.as_ref().is_some_and(|t| t.key_file.is_some());
        let kept = match (has_key, passphrase.is_empty()) {
            (true, false) => self.secrets.set(passphrase_id, &passphrase),
            (true, true) => Ok(()),
            (false, _) => self.secrets.delete(passphrase_id),
        };
        if let Err(e) = kept {
            if let Some(f) = &mut self.form {
                f.error = Some(e.to_string());
            }
            cx.notify();
            return;
        }
        let id = config.id;
        if let Err(e) = self.store.upsert(config) {
            if let Some(f) = &mut self.form {
                f.error = Some(e.to_string());
            }
            cx.notify();
            return;
        }
        let edited = self.form.as_ref().is_some_and(|f| f.editing.is_some());
        if edited && self.store.get(id).is_some_and(|c| c.engine == Engine::Ssh) {
            // Its address, sign-in or jump host may have changed: the next
            // use signs in afresh, also for the hosts that go through it.
            let all = self.store.all();
            let stale: Vec<Uuid> = all
                .iter()
                .filter(|c| {
                    c.id == id
                        || olv_core::ssh_route(all, c).is_ok_and(|r| r.iter().any(|h| h.id == id))
                })
                .map(|c| c.id)
                .collect();
            let pool = self.ssh_pool.clone();
            let _ = io::spawn(async move { pool.forget(&stale).await });
        }
        self.close_form(&ConnDialogClose, window, cx);
        if edited {
            // Tabs on it pick up the new settings now; open terminals keep
            // their session until they are opened again.
            let name = self
                .store
                .get(id)
                .map(|c| c.name.clone())
                .unwrap_or_default();
            if self.is_open(id) {
                self.reconnect_id(id, window, cx);
            } else if self.doc.active == Some(id) && matches!(self.doc.conn, ConnState::Failed(_)) {
                // It failed before the edit; the edit is likely the fix.
                self.connect(id, window, cx);
            }
            self.info(Level::Info, format!("Saved {name}."));
            cx.notify();
            return;
        }
        // Same as a click in the tree: a database connects in a SQL tab,
        // an SSH host opens its shell (never becomes a SQL tab's connection).
        self.open_connection(id, window, cx);
    }

    /// Connects with what the dialog holds, without saving anything, and
    /// says how it went: "Connected · PostgreSQL 17.2 · 41 ms".
    pub(crate) fn test_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.form.as_ref().map(|f| &f.test), Some(ConnTest::Testing)) {
            return;
        }
        let Some((config, password)) = self.form_config(cx) else {
            cx.notify();
            return;
        };
        let route = olv_core::ssh_route(self.store.all(), &config);
        let passphrase = self
            .form
            .as_ref()
            .map(|f| f.key_passphrase.read(cx).value().to_string())
            .filter(|p| !p.is_empty());
        let secrets: Arc<dyn SecretStore> = Arc::new(TypedPassword {
            id: config.id,
            password: Some(password).filter(|p| !p.is_empty()),
            passphrase,
            inner: self.secrets.clone(),
        });
        let pool = self.ssh_pool.clone();
        let known_hosts = self.known_hosts.clone();
        let pending = io::spawn(async move {
            let started = Instant::now();
            let done = |what: String| format!("{what} · {}", took(started.elapsed()));
            let route = route.map_err(DriverError::connect)?;
            if config.engine == Engine::Ssh {
                // Signs in only (the hops before it may come from the
                // pool); the host itself is not kept for later.
                let jump = match route.is_empty() {
                    true => None,
                    false => Some(
                        crate::ssh::session_for(&route, &*secrets, &pool, &known_hosts)
                            .await
                            .map_err(DriverError::connect)?,
                    ),
                };
                let me = crate::ssh::SshPool::default();
                let chain: Vec<_> = std::iter::once(config.clone()).collect();
                match jump {
                    None => crate::ssh::session_for(&chain, &*secrets, &me, &known_hosts).await,
                    Some(j) => {
                        crate::ssh::session_through(&j, &config, &*secrets, &known_hosts).await
                    }
                }
                .map_err(DriverError::connect)?;
                return Ok(done(match route.last() {
                    Some(h) => format!("Signed in through {}", h.name),
                    None => "Signed in".into(),
                }));
            }
            let via = !route.is_empty();
            let (target, _tunnel) =
                open_target(&config, &route, &*secrets, &pool, &known_hosts).await?;
            let mut session = olv_drivers::connect(&target, &*secrets).await?;
            let version = session.server_version().await.unwrap_or_default();
            let mut what = if version.is_empty() {
                "Connected".to_owned()
            } else {
                format!("Connected · {version}")
            };
            let host = config.host.as_deref().unwrap_or("localhost");
            if let Some((_, words)) = transport_words(session.transport(), host, via) {
                what = format!("{what} · {words}");
            }
            Ok::<_, DriverError>(done(what))
        });
        let run = match &mut self.form {
            Some(f) => {
                f.test = ConnTest::Testing;
                f.test_run += 1;
                f.test_run
            }
            None => 0,
        };
        cx.spawn_in(window, async move |this, cx| {
            let executor = cx.background_executor().clone();
            let result = pending
                .wait(&executor)
                .await
                .map_err(DriverError::connect)
                .and_then(|r| r);
            let _ = this.update(cx, |this, cx| {
                if let Some(f) = this.form.as_mut().filter(|f| f.test_run == run) {
                    f.test = match result {
                        Ok(msg) => ConnTest::Ok(msg),
                        Err(e) => ConnTest::Failed(e.message),
                    };
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

impl Workspace {
    fn ask(
        &mut self,
        title: String,
        message: String,
        yes: &'static str,
        action: ConfirmAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let before = window.focused(cx);
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        self.confirm = Some(ConfirmDialog {
            title,
            message,
            yes,
            action,
            focus,
            before,
        });
        cx.notify();
    }

    /// "Delete …?" for a connection, saying what else leans on it.
    pub(crate) fn ask_delete_connection(
        &mut self,
        id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(c) = self.store.get(id) else { return };
        let name = c.name.clone();
        let mut message = if c.engine == Engine::Ssh {
            format!("{name} is removed from this computer with its saved password. It cannot be undone. Open terminals stay open.")
        } else {
            format!("{name} is removed from this computer with its saved password. It cannot be undone. Tabs on it keep their SQL.")
        };
        let dbs = self
            .store
            .all()
            .iter()
            .filter(|d| d.via == Some(id))
            .count();
        let tunnels = self.store.tunnels().iter().filter(|t| t.via == id).count();
        let plural =
            |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        let leaning: Vec<String> = [
            (dbs > 0).then(|| plural(dbs, "database", "databases")),
            (tunnels > 0).then(|| plural(tunnels, "tunnel", "tunnels")),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !leaning.is_empty() {
            message.push_str(&format!(
                " {} {} through it and will need another SSH host.",
                leaning.join(" and "),
                if dbs + tunnels == 1 { "goes" } else { "go" }
            ));
        }
        self.ask(
            format!("Delete {name}?"),
            message,
            "Delete",
            ConfirmAction::DeleteConnection(id),
            window,
            cx,
        );
    }

    pub(crate) fn ask_delete_tunnel(
        &mut self,
        id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(t) = self.store.tunnel(id) else {
            return;
        };
        let name = t.name.clone();
        self.ask(
            format!("Delete {name}?"),
            "The tunnel is stopped and removed. It cannot be undone; the SSH host stays.".into(),
            "Delete",
            ConfirmAction::DeleteTunnel(id),
            window,
            cx,
        );
    }

    fn close_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(c) = self.confirm.take() {
            if let Some(h) = c.before {
                h.focus(window, cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn confirm_yes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(action) = self.confirm.as_ref().map(|c| c.action.clone()) else {
            return;
        };
        self.close_confirm(window, cx);
        match action {
            ConfirmAction::DeleteConnection(id) => self.delete_connection(id, cx),
            ConfirmAction::DeleteTunnel(id) => self.delete_tunnel(id, cx),
            ConfirmAction::SwitchWorkspace(id) => self.switch_workspace(&id, window, cx),
            ConfirmAction::DeleteWorkspace(id) => self.delete_workspace(&id, window, cx),
            ConfirmAction::SwitchToProd(id) => self.connect(id, window, cx),
            ConfirmAction::SaveEdits => self.run_save(window, cx),
            ConfirmAction::ApplyAlter { view, .. } => {
                let found = self.tabs.iter().find_map(|t| match t {
                    MainTab::Details(v) if v.entity_id() == view => Some(v.clone()),
                    _ => None,
                });
                if let Some(v) = found {
                    let in_tx = self.session_in_transaction(&v.read(cx).shared_session());
                    v.update(cx, |v, cx| v.run_alter(in_tx, window, cx));
                }
            }
        }
    }

    /// The address bar's picker: any database at any time, text kept.
    /// Moving a tab onto Prod from somewhere else asks once first.
    pub(crate) fn pick_connection(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let to_prod = self
            .store
            .get(id)
            .is_some_and(|c| c.environment == Environment::Prod);
        let from_prod = self
            .active_config()
            .is_some_and(|c| c.environment == Environment::Prod);
        if to_prod && !from_prod && self.doc.active != Some(id) {
            let name = self.store.get(id).map(|c| c.name.clone()).unwrap_or_default();
            self.ask(
                format!("Switch this tab to {name} (Prod)?"),
                "Your text stays. From now on, Run changes real data.".into(),
                "Switch to Prod",
                ConfirmAction::SwitchToProd(id),
                window,
                cx,
            );
            return;
        }
        self.connect(id, window, cx);
    }

    /// Forgets a saved connection. Refused while a tab on it has an open
    /// transaction; tabs on it are left without a connection.
    pub(crate) fn delete_connection(&mut self, id: Uuid, cx: &mut Context<Self>) {
        let Some(name) = self.store.get(id).map(|c| c.name.clone()) else {
            return;
        };
        if !self.disconnect_id(id, cx) {
            return;
        }
        for d in std::iter::once(&mut self.doc).chain(self.parked.iter_mut()) {
            if d.active == Some(id) {
                d.active = None;
            }
            if d.want == Some(id) {
                d.want = None;
            }
        }
        if let Err(e) = self.store.remove(id) {
            self.info(Level::Error, format!("Could not delete {name}: {e}"));
            cx.notify();
            return;
        }
        let _ = self.secrets.delete(id);
        let _ = self.secrets.delete(olv_core::key_passphrase_id(id));
        self.save_session(cx);
        self.info(Level::Info, format!("Deleted {name}."));
        cx.notify();
    }

    fn render_confirm(&self, c: &ConfirmDialog, cx: &mut Context<Self>) -> impl IntoElement {
        dialog_scrim("confirm-scrim").child(
            dialog_box(
                "confirm-dialog",
                if c.shows_sql() { 640. } else { 440. },
            )
                .key_context("ConfirmDialog")
                .track_focus(&c.focus)
                .on_action(
                    cx.listener(|this, _: &ConnDialogClose, w, cx| this.close_confirm(w, cx)),
                )
                .on_action(cx.listener(|this, _: &ConnDialogSubmit, w, cx| {
                    if matches!(
                        this.confirm.as_ref().map(|c| &c.action),
                        Some(ConfirmAction::SwitchToProd(_))
                    ) {
                        this.close_confirm(w, cx)
                    } else {
                        this.confirm_yes(w, cx)
                    }
                }))
                .child(dialog_header(
                    c.title.clone(),
                    "confirm-close",
                    cx.listener(|this, _, w, cx| this.close_confirm(w, cx)),
                ))
                .child(match c.action {
                    // The statements Save runs, as they will run.
                    // The box carries margin and border and clips; inside it
                    // long statements scroll sideways (the kit's scroll
                    // wrapper drops margins, so they cannot sit on one div).
                    ConfirmAction::SaveEdits | ConfirmAction::ApplyAlter { .. } => div()
                        .m_4()
                        .rounded(px(6.))
                        .border_1()
                        .border_color(colors::border())
                        .bg(colors::bg_base())
                        .overflow_hidden()
                        .child(
                            div()
                                .id("confirm-sql")
                                .debug_selector(|| "confirm-sql".into())
                                .w_full()
                                .max_h(px(300.))
                                .overflow_scrollbar()
                                .p_3()
                                .font_family(crate::fonts::mono())
                                .text_size(px(ts::MONO))
                                .text_color(colors::text())
                                .children(c.message.lines().map(|l| div().whitespace_nowrap().child(l.to_string()))),
                        )
                        .into_any_element(),
                    _ => div()
                        .p_4()
                        .text_size(px(ts::BODY))
                        .text_color(colors::text_soft())
                        .child(c.message.clone())
                        .into_any_element(),
                })
                .when_some(
                    match &c.action {
                        ConfirmAction::ApplyAlter { notes, .. } => Some(notes.clone()),
                        _ => None,
                    },
                    |d, notes| {
                        d.child(
                            v_flex()
                                .debug_selector(|| "confirm-notes".into())
                                .mx_4()
                                .mb_3()
                                .gap_1()
                                .text_size(px(ts::SMALL))
                                .text_color(colors::text_soft())
                                .children(notes.into_iter().map(|n| {
                                    let warn = n.starts_with("Dropping") || n.starts_with("A new type");
                                    h_flex()
                                        .items_start()
                                        .gap_1p5()
                                        .child(
                                            div().pt(px(1.)).child(
                                                if warn { icons::warning() } else { icons::info() }
                                                    .size(px(13.))
                                                    .text_color(if warn { colors::warn() } else { colors::text_muted() }),
                                            ),
                                        )
                                        .child(div().flex_1().min_w_0().child(n))
                                })),
                        )
                    },
                )
                .child(
                    dialog_footer()
                        .justify_end()
                        .when(c.shows_sql(), |d| {
                            let sql = c.message.clone();
                            d.child(
                                button("confirm-copy")
                                    .debug_selector(|| "confirm-copy".into())
                                    .small()
                                    .ghost()
                                    .icon(icons::copy())
                                    .label("Copy SQL")
                                    .tooltip("Copy the statements")
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(sql.clone()));
                                        this.note("Copied the SQL", w, cx);
                                    })),
                            )
                            .child(div().flex_1())
                        })
                        .child(
                            button("confirm-no")
                                .debug_selector(|| "confirm-no".into())
                                .small()
                                .ghost()
                                .label("Cancel")
                                .tooltip("Keep it (Esc)")
                                .on_click(cx.listener(|this, _, w, cx| this.close_confirm(w, cx))),
                        )
                        .child(
                            button("confirm-yes")
                                .debug_selector(|| "confirm-yes".into())
                                .small()
                                .map(|b| match c.action {
                                    ConfirmAction::SwitchWorkspace(_) => b.primary(),
                                    ConfirmAction::ApplyAlter { prod: false, .. } => b.primary(),
                                    ConfirmAction::SaveEdits
                                        if !self.active_config().is_some_and(|c| {
                                            c.environment == Environment::Prod
                                        }) =>
                                    {
                                        b.primary()
                                    }
                                    _ => b.danger(),
                                })
                                .label(c.yes)
                                .tooltip(match c.action {
                                    ConfirmAction::SwitchToProd(_) => c.yes.to_string(),
                                    _ => format!("{} (Enter)", c.yes),
                                })
                                .on_click(cx.listener(|this, _, w, cx| this.confirm_yes(w, cx))),
                        ),
                ),
        )
    }
}

/// Through an SSH host: forward a free local port to the database and point
/// a copy of the config at it. Direct connections come back unchanged.
async fn open_target(
    config: &ConnectionConfig,
    route: &[ConnectionConfig],
    secrets: &dyn SecretStore,
    pool: &crate::ssh::SshPool,
    known_hosts: &std::path::Path,
) -> Result<(ConnectionConfig, Option<Tunnel>), DriverError> {
    let mut target = config.clone();
    if route.is_empty() {
        return Ok((target, None));
    }
    let ssh = crate::ssh::session_for(route, secrets, pool, known_hosts)
        .await
        .map_err(DriverError::connect)?;
    let remote_host = config.host.clone().unwrap_or_else(|| "localhost".into());
    let remote_port = config.port.or(config.engine.default_port()).unwrap_or(5432);
    let fwd = ssh
        .forward(&remote_host, remote_port)
        .await
        .map_err(|e| DriverError::connect(e.to_string()))?;
    target.host = Some("127.0.0.1".into());
    target.port = Some(fwd.local.port());
    // TLS still checks the certificate for the server's own name.
    target.tls_name = Some(remote_host);
    Ok((
        target,
        Some(Tunnel {
            forward: Arc::new(fwd),
            host: route
                .iter()
                .map(|h| h.name.as_str())
                .collect::<Vec<_>>()
                .join(" → "),
        }),
    ))
}

/// Engines whose dialog has a Security row (the others always encrypt, or
/// are files and SSH).
fn has_tls_settings(engine: Engine) -> bool {
    matches!(
        engine,
        Engine::Postgres | Engine::Mysql | Engine::SqlServer | Engine::ClickHouse
    )
}

/// SQL Server signs in by password or Windows account, never by a TLS
/// client certificate.
fn takes_client_certificate(engine: Engine) -> bool {
    matches!(engine, Engine::Postgres | Engine::Mysql)
}

/// What the status bar and Test connection say about encryption, and
/// whether it is a warning. `None` where nothing is worth saying: a file,
/// or plain text to this PC or inside an SSH tunnel.
fn transport_words(t: Transport, host: &str, tunnel: bool) -> Option<(bool, &'static str)> {
    match t {
        Transport::File => None,
        Transport::Tls { verified: true } => Some((false, "TLS")),
        Transport::Tls { verified: false } => Some((false, "TLS, not verified")),
        Transport::Plain if tunnel || olv_drivers::is_loopback(host) => None,
        Transport::Plain => Some((true, "Not encrypted")),
    }
}

/// Secrets for "Test connection": the password typed in the dialog for the
/// connection being made, the keychain for everything else (its SSH host).
struct TypedPassword {
    id: Uuid,
    password: Option<String>,
    /// The client key's passphrase, when typed.
    passphrase: Option<String>,
    inner: Arc<dyn SecretStore>,
}

impl SecretStore for TypedPassword {
    fn get(&self, id: Uuid) -> Result<Option<String>, olv_core::SecretError> {
        let typed = match id {
            _ if id == self.id => &self.password,
            _ if id == olv_core::key_passphrase_id(self.id) => &self.passphrase,
            _ => &None,
        };
        match typed {
            Some(p) => Ok(Some(p.clone())),
            None => self.inner.get(id),
        }
    }
    fn set(&self, id: Uuid, secret: &str) -> Result<(), olv_core::SecretError> {
        self.inner.set(id, secret)
    }
    fn delete(&self, id: Uuid) -> Result<(), olv_core::SecretError> {
        self.inner.delete(id)
    }
}

fn set_input(e: &Entity<InputState>, v: &str, window: &mut Window, cx: &mut App) {
    let v = v.to_owned();
    e.update(cx, |s, cx| s.set_value(v, window, cx));
}

fn is_ddl(sql: &str) -> bool {
    let first = sql
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(first.as_str(), "create" | "drop" | "alter")
}

/// The right-click menu on a connection. Each item acts on that connection;
/// its action is there so the menu shows the matching shortcut.
fn connection_menu(
    ws: WeakEntity<Workspace>,
    id: Uuid,
    ssh: bool,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    type Handler = fn(&mut Workspace, Uuid, &mut Window, &mut Context<Workspace>);
    move |menu, _, cx| {
        let menu = crate::menu_state::track_menu(menu, cx).min_w(px(MENU_MIN_W));
        let item = |label: &'static str, icon: Icon, action: Box<dyn Action>, f: Handler| {
            let ws = ws.clone();
            PopupMenuItem::new(label)
                .icon(icons::in_menu(icon))
                .action(action)
                .on_click(move |_, window, cx| {
                    let _ = ws.update(cx, |this, cx| {
                        // Opened from the connection list: the list's
                        // job is done.
                        this.close_switcher(window, cx);
                        f(this, id, window, cx)
                    });
                })
        };
        let plain = |label: &'static str, icon: Icon, f: Handler| {
            let ws = ws.clone();
            PopupMenuItem::new(label)
                .icon(icons::in_menu(icon))
                .on_click(move |_, window, cx| {
                    let _ = ws.update(cx, |this, cx| {
                        // Opened from the connection list: the list's
                        // job is done.
                        this.close_switcher(window, cx);
                        f(this, id, window, cx)
                    });
                })
        };
        let menu = if ssh {
            menu.item(plain(
                "Open terminal",
                icons::terminal(),
                |this, id, w, cx| this.open_ssh_terminal(id, w, cx),
            ))
        } else {
            menu.item(item(
                "Open SQL editor",
                icons::sql_file(),
                Box::new(FocusEditor),
                Workspace::open_sql_for,
            ))
            .item(plain(
                "Database details",
                icons::database(),
                Workspace::open_database_details,
            ))
            .item(item(
                "Open in terminal",
                icons::terminal(),
                Box::new(OpenInTerminal),
                Workspace::open_cli_for,
            ))
            .separator()
            .item(item(
                "Connect / reconnect",
                icons::reconnect(),
                Box::new(Reconnect),
                Workspace::reconnect_id,
            ))
            .item(item(
                "Disconnect",
                icons::unplug(),
                Box::new(Disconnect),
                |this, id, _, cx| {
                    this.disconnect_id(id, cx);
                },
            ))
            .item(item(
                "Copy connection URL",
                icons::copy(),
                Box::new(CopyConnectionUrl),
                |this, id, _, cx| this.copy_url_for(id, cx),
            ))
        };
        menu.separator()
            .item(plain("Edit…", icons::edit(), Workspace::edit_connection))
            .item(plain(
                "Delete…",
                icons::delete(),
                Workspace::ask_delete_connection,
            ))
    }
}

/// A column name cut for a menu label.
fn cut_name(name: &str) -> String {
    const MAX: usize = 32;
    if name.chars().count() > MAX {
        format!("{}…", name.chars().take(MAX - 1).collect::<String>())
    } else {
        name.to_string()
    }
}

/// The menu on a history row (right-click or its ⋯).
fn history_menu(
    ws: WeakEntity<Workspace>,
    ran_on: Uuid,
    sql: String,
    can_run: bool,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    move |menu, _, cx| {
        let menu = crate::menu_state::track_menu(menu, cx).min_w(px(MENU_MIN_W));
        type Act = fn(&mut Workspace, Uuid, String, &mut Window, &mut Context<Workspace>);
        let item = |label: &'static str, icon: Icon, f: Act| {
            let (ws, sql) = (ws.clone(), sql.clone());
            PopupMenuItem::new(label)
                .icon(icons::in_menu(icon))
                .on_click(move |_, window, cx| {
                    let _ = ws.update(cx, |this, cx| f(this, ran_on, sql.clone(), window, cx));
                })
        };
        menu.item(item(
            "Open in new tab",
            icons::sql_file(),
            |this, id, sql, w, cx| this.history_to_new_tab(id, sql, w, cx),
        ))
        .item(item(
            "Insert at cursor",
            icons::insert(),
            |this, _, sql, w, cx| this.insert_at_caret(&sql, w, cx),
        ))
        .item(
            item(
                "Run again in this tab",
                icons::play(),
                |this, _, sql, w, cx| this.rerun_from_history(sql, w, cx),
            )
            .disabled(!can_run),
        )
        .separator()
        .item(item("Copy SQL", icons::copy(), |this, _, sql, w, cx| {
            this.copy_history_sql(sql, w, cx)
        }))
    }
}

/// Right-click on a tab. The SQL tab (`tab` None) only offers Reopen and
/// Close others.
fn tab_menu(
    ws: WeakEntity<Workspace>,
    tab: Option<EntityId>,
    pinned: bool,
    last_closed: Option<String>,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    move |menu, _, cx| {
        let menu = crate::menu_state::track_menu(menu, cx).min_w(px(MENU_MIN_W));
        let on = |f: fn(&mut Workspace, Option<EntityId>, &mut Window, &mut Context<Workspace>)| {
            let ws = ws.clone();
            move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                let _ = ws.update(cx, |this, cx| f(this, tab, window, cx));
            }
        };
        let mut menu = menu;
        if tab.is_some() {
            menu = menu
                .item(
                    PopupMenuItem::new(if pinned { "Unpin tab" } else { "Pin tab" })
                        .icon(icons::in_menu(if pinned {
                            icons::pin_off()
                        } else {
                            icons::pin()
                        }))
                        .on_click(on(|this, tab, _, cx| {
                            if let Some(id) = tab {
                                this.toggle_pin(id, cx);
                            }
                        })),
                )
                .item(
                    PopupMenuItem::new("Split right")
                        .icon(icons::in_menu(icons::split_right()))
                        .action(Box::new(SplitRight))
                        .on_click(on(|this, tab, window, cx| {
                            if let Some(ix) = tab.and_then(|id| this.tab_index(id)) {
                                this.activate_tab(ix, window, cx);
                            }
                            this.split_right(&SplitRight, window, cx);
                        })),
                )
                .separator()
                .item(
                    PopupMenuItem::new("Close")
                        .icon(icons::in_menu(icons::close()))
                        .action(Box::new(CloseTab))
                        .on_click(on(|this, tab, window, cx| {
                            if let Some(ix) = tab.and_then(|id| this.tab_index(id)) {
                                this.close_tab(ix, window, cx);
                            }
                        })),
                );
        }
        menu.item(
            PopupMenuItem::new("Close others")
                .icon(icons::in_menu(icons::close_others()))
                .on_click(on(|this, tab, window, cx| {
                    this.close_other_tabs(tab, window, cx)
                })),
        )
        .item(
            PopupMenuItem::new("Close to the right")
                .icon(icons::in_menu(icons::close_right()))
                .on_click(on(|this, tab, window, cx| {
                    this.close_tabs_to_right(tab, window, cx)
                })),
        )
        .separator()
        .item(
            PopupMenuItem::new(match &last_closed {
                Some(t) => format!("Reopen \"{t}\""),
                None => "Reopen closed tab".into(),
            })
            .icon(icons::in_menu(icons::reopen()))
            .action(Box::new(ReopenClosedTab))
            .disabled(last_closed.is_none())
            .on_click(on(|this, _, window, cx| {
                this.reopen_closed_tab(&ReopenClosedTab, window, cx)
            })),
        )
    }
}

/// Linear-style tooltips: the first one waits, but once a tooltip is up the
/// next button's shows at once, because the user is clearly exploring. The
/// kit implements the switch; we give it a grace long enough to cross a gap.
pub const TIP_DELAY: std::time::Duration = std::time::Duration::from_millis(500);
pub const TIP_GRACE: std::time::Duration = std::time::Duration::from_millis(400);

pub fn install_tooltip_timing(cx: &mut App) {
    gpui_kit::base::TooltipDefaults::new()
        .with_show_delay(TIP_DELAY)
        .with_grace_period(TIP_GRACE)
        .install(cx);
}

fn summary_line(s: &Summary) -> String {
    let took = took(s.elapsed);
    match s.rows_affected {
        Some(n) if s.rows == 0 => format!("{} affected · {took}", rows_word(n)),
        _ => format!("{} · {took}", rows_word(s.rows)),
    }
}

/// One row as tab-separated text: NULL is empty; a value holding a tab, a
/// line break or a quote is quoted (spreadsheet rules), so it stays one cell.
pub(crate) fn row_tsv(row: &[Value]) -> String {
    row.iter()
        .map(|v| {
            let s = crate::value_view::copy_text(v, crate::value_view::Mode::Text);
            if s.contains(['\t', '\n', '\r', '"']) {
                format!("\"{}\"", s.replace('"', "\"\""))
            } else {
                s
            }
        })
        .collect::<Vec<_>>()
        .join("\t")
}

/// How long something took, in the unit a person reads at a glance:
/// "640 ms", "7.8 s", "1 min 48 s", "2 h 5 min".
pub(crate) fn took(d: std::time::Duration) -> String {
    let ms = d.as_millis();
    match ms {
        0..1_000 => format!("{ms} ms"),
        1_000..60_000 => format!("{:.1} s", ms as f64 / 1000.0),
        60_000..3_600_000 => format!("{} min {} s", ms / 60_000, ms % 60_000 / 1000),
        _ => format!("{} h {} min", ms / 3_600_000, ms % 3_600_000 / 60_000),
    }
}

/// The short name Postgres also accepts, for narrow type columns:
/// `character varying(100)` → `varchar(100)`, `timestamp with time zone` →
/// `timestamptz`. Tooltips keep the full name.
fn short_type(t: &str) -> String {
    let mut s = t.to_lowercase().replace("character varying", "varchar");
    s = s
        .replace("bit varying", "varbit")
        .replace("double precision", "float8");
    if s.starts_with("character") {
        s = s.replacen("character", "char", 1);
    }
    if let Some(base) = s.strip_suffix(" with time zone") {
        s = match base.strip_prefix("timestamp") {
            Some(rest) => format!("timestamptz{rest}"),
            None => format!("timetz{}", base.strip_prefix("time").unwrap_or(base)),
        };
    }
    s.replace(" without time zone", "")
}

/// "1 row", "2,500 rows".
fn rows_word(n: u64) -> String {
    format!("{} {}", fmt_count(n), if n == 1 { "row" } else { "rows" })
}

fn fmt_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Hands rows to the UI through the mailbox. Stops the statement at [`FETCH_LIMIT`].
struct MailboxSink {
    out: Mailbox<RunEvent>,
    sent: usize,
}

impl ResultSink for MailboxSink {
    fn columns(&mut self, columns: Vec<Column>) {
        self.out.push(RunEvent::Columns(columns));
    }
    fn rows(&mut self, mut rows: Vec<Vec<Value>>) -> bool {
        let room = FETCH_LIMIT - self.sent;
        let stop = rows.len() >= room;
        rows.truncate(room);
        self.sent += rows.len();
        self.out.push(RunEvent::Rows(rows));
        !stop
    }
}

// ---- rendering --------------------------------------------------------------

/// "just now", "5 min ago", "3 h ago", "2 d ago".
fn ago(secs: u64) -> String {
    match secs {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", secs / 60),
        3600..=86_399 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86_400),
    }
}

/// A table's identity in the tree: (schema, name).
type TableKey = (Option<String>, String);

fn table_key(t: &TableRef) -> TableKey {
    (t.schema.clone(), t.name.clone())
}

/// What an opened table in the tree shows.
#[derive(Debug, Clone)]
pub(crate) enum Detail {
    Loading,
    Ready(olv_drivers::TableDetail),
    Failed(String),
}

/// The connection dialog's height, the same for every kind so switching
/// kinds does not make it jump. The longest form scrolls inside.
const CONN_DIALOG_H: f32 = 740.;

/// The dim layer every dialog sits on, with the dialog centred. Clicking it
/// does nothing: a stray click must not throw away what was typed.
pub(crate) fn dialog_scrim(id: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .absolute()
        .inset_0()
        // Nothing under the dialog may take the mouse.
        .occlude()
        .flex()
        .items_center()
        .justify_center()
        .p_6()
        .bg(gpui::hsla(0., 0., 0., 0.55))
        .on_click(|_, _, cx| cx.stop_propagation())
}

/// The dialog box itself: same surface, edge and corners everywhere.
pub(crate) fn dialog_box(id: &'static str, width: f32) -> Stateful<Div> {
    v_flex()
        .id(id)
        .debug_selector(move || id.into())
        .w(px(width))
        .max_w_full()
        .max_h_full()
        .bg(colors::bg_elevated())
        .border_1()
        .border_color(colors::border())
        // Floating surfaces share the islands' 12 px corner.
        .rounded(px(12.))
        .shadow_lg()
}

/// Title row with the close button.
pub(crate) fn dialog_header(
    title: impl Into<SharedString>,
    close_id: &'static str,
    on_close: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    h_flex()
        .px_4()
        .h(px(48.))
        .flex_shrink_0()
        .border_b_1()
        .border_color(colors::border())
        .child(
            div()
                .flex_1()
                .text_size(px(ts::TITLE))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title.into()),
        )
        .child(
            button(close_id)
                .debug_selector(move || close_id.into())
                .ghost()
                .small()
                .icon(icons::close())
                .tooltip("Close (Esc)")
                .on_click(on_close),
        )
}

/// A labelled field, as every dialog lays them out.
pub(crate) fn dialog_field(label: &'static str, input: AnyElement) -> Div {
    v_flex()
        .gap_1()
        .min_w_0()
        .child(
            div()
                .text_size(px(ts::SMALL))
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors::text_soft())
                .child(label),
        )
        .child(input)
}

/// Button row along the bottom.
pub(crate) fn dialog_footer() -> Div {
    h_flex()
        .px_4()
        .py_3()
        .gap_2()
        .flex_shrink_0()
        .border_t_1()
        .border_color(colors::border())
}

/// Kit buttons keep the arrow cursor; ours show the hand like everything
/// else that can be clicked in the app.
/// Rows per page: 100 / 500 / 1,000 / 5,000. Sets the size of Fetch next
/// and of the first page of the next read; saved in settings.
fn page_rows_menu(
    menu: PopupMenu,
    ws: gpui_kit::WeakEntity<Workspace>,
    now: usize,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let mut menu = crate::menu_state::track_menu(menu, cx)
        .min_w(px(MENU_MIN_W))
        .label("Rows per fetch");
    for n in olv_core::PAGE_ROW_CHOICES {
        let ws = ws.clone();
        menu = menu.item(
            PopupMenuItem::new(format!("{} rows", fmt_count(n as u64)))
                .checked(n == now)
                .on_click(move |_, window, cx| {
                    let _ = ws.update(cx, |this, cx| this.set_page_rows(n, window, cx));
                }),
        );
    }
    menu
}

pub(crate) fn button(id: impl Into<ElementId>) -> Button {
    Button::new(id).cursor_pointer()
}

#[derive(Clone, Copy)]
enum PanelEdge {
    Left,
    Bottom,
}

/// A 16×13 window outline with one edge's panel: filled while shown, just
/// a divider line while hidden (as VS Code draws its layout buttons).
fn layout_glyph(edge: PanelEdge, on: bool, enabled: bool) -> Div {
    let ink = if !enabled {
        colors::text_muted().opacity(0.45)
    } else if on {
        colors::text()
    } else {
        colors::text_muted()
    };
    let part = div().flex_none().bg(ink.opacity(if on { 0.9 } else { 0. }));
    let line = div().flex_none().bg(ink);
    let frame = div()
        .size_full()
        .flex()
        .rounded(px(2.))
        .border(px(1.5))
        .border_color(ink)
        .overflow_hidden();
    let body = div().flex_1();
    div().flex_none().w(px(16.)).h(px(13.)).child(match edge {
        PanelEdge::Left => frame
            .flex_row()
            .child(part.w(px(4.)).h_full())
            .child(line.w(px(1.5)).h_full())
            .child(body),
        PanelEdge::Bottom => frame
            .flex_col()
            .child(body)
            .child(line.h(px(1.5)).w_full())
            .child(part.h(px(3.)).w_full()),
    })
}

/// Menus are at least this wide, so short ones do not look cramped and
/// the shortcut column has room (VISUAL.md: menus ~240).
/// Menus with more entries than this get a scroll area (and stay under
/// their max height); shorter ones just grow.
pub(crate) const MENU_SCROLL_FROM: usize = 12;

pub(crate) const MENU_MIN_W: f32 = 220.;

/// `disabled` that also puts the arrow back: a button that does nothing
/// must not look clickable.
pub(crate) trait ButtonOff {
    fn off(self, disabled: bool) -> Self;
}

impl ButtonOff for Button {
    fn off(self, disabled: bool) -> Self {
        self.disabled(disabled)
            .when(disabled, |b| b.cursor_default())
    }
}

fn small_text(s: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(ts::SMALL))
        .text_color(colors::text_muted())
        .child(s.into())
}

/// The environment as a small soft-tint tag after a name.
pub(crate) fn env_word(env: Environment) -> Div {
    // A soft-tint tag (docs/design/fresh/mockup.html, "Soft tint"): Title
    // case, never bold; Prod red, Staging amber, the rest grey.
    let (bg, fg) = match env {
        Environment::Prod => (colors::prod_tag(), colors::error_text()),
        Environment::Staging => (colors::stg_tag(), colors::warn()),
        _ => (colors::bg_selected(), colors::text_soft()),
    };
    div()
        .flex_shrink_0()
        .px(px(4.))
        .rounded(px(3.))
        .line_height(px(16.))
        .text_size(px(ts::SMALL))
        .bg(bg)
        .text_color(fg)
        .child(env.label())
}

fn env_dot(env: Environment, filled: bool) -> Div {
    let d = div().size(px(7.)).rounded_full().flex_shrink_0();
    if filled {
        d.bg(colors::env(env))
    } else {
        d.border_1().border_color(colors::env(env))
    }
}

/// What a new connection of each kind starts with.
struct EngineDefaults {
    port: &'static str,
    user: &'static str,
    database: &'static str,
    database_hint: &'static str,
    url_hint: &'static str,
}

impl EngineDefaults {
    fn of(e: Engine) -> Self {
        let (port, user, database, database_hint, url_hint) = match e {
            Engine::Mysql => (
                "3306",
                "root",
                "",
                "Optional: pick one after connecting",
                "mysql://user:password@host:3306/database",
            ),
            Engine::SqlServer => (
                "1433",
                "sa",
                "",
                "Optional: the login's default database",
                "sqlserver://user:password@host:1433/database",
            ),
            Engine::ClickHouse => (
                "8123",
                "default",
                "",
                "Optional: default if empty",
                "clickhouse://user:password@host:8123/database",
            ),
            Engine::Ssh => ("22", "root", "", "", "ssh://user@host:22"),
            _ => (
                "5432",
                "postgres",
                "postgres",
                "postgres",
                "postgres://user:password@host:5432/database",
            ),
        };
        Self {
            port,
            user,
            database,
            database_hint,
            url_hint,
        }
    }
}

/// The engine's everyday name, short enough for the end of a tree row.
fn engine_short(engine: Engine) -> &'static str {
    match engine {
        Engine::Postgres => "Postgres",
        Engine::Sqlite => "SQLite",
        Engine::Mysql => "MySQL",
        Engine::SqlServer => "SQL Server",
        Engine::ClickHouse => "ClickHouse",
        Engine::Databricks => "Databricks",
        Engine::MongoDb => "MongoDB",
        Engine::Ssh => "SSH",
    }
}

impl Workspace {
    fn render_title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let light = colors::is_light();
        let m = mod_key();
        // Flat: the kit paints a top-to-bottom gradient by default.
        TitleBar::new().bg(colors::canvas()).child(
            h_flex()
                .relative()
                .w_full()
                .h_full()
                .pr_2()
                .gap_2()
                .text_size(px(ts::BODY))
                .child(crate::brand::mark(16.))
                .child(div().font_weight(FontWeight::SEMIBOLD).child("Olvanthe"))
                // Every control here blocks the mouse: under it lies the
                // title bar's drag area, and on Windows a real click that
                // reaches the drag area moves the window instead.
                .child(div().occlude().child(self.render_workspace_button(cx)))
                .child(div().flex_1())
                .child(
                    // The command field: one place to find any command.
                    h_flex()
                        .id("command-field")
                        .debug_selector(|| "command-field".into())
                        .occlude()
                        .absolute()
                        .left(relative(0.5))
                        .ml(px(-220.))
                        .w(px(440.))
                        // 4 px clear of the window's top edge and the bar's bottom.
                        .top(px(4.))
                        .h(px(26.))
                        .px_3()
                        .gap_2()
                        .rounded(px(8.))
                        .bg(colors::bg_base())
                        .border_1()
                        .border_color(colors::border())
                        .text_color(colors::text_muted())
                        .cursor_pointer()
                        .hover(|d| d.border_color(colors::bg_selected()))
                        .child(icons::search().size(px(14.)))
                        .child(div().flex_1().child("Search commands"))
                        .child(div().text_size(px(ts::SMALL)).child(format!("{m}+Shift+P")))
                        .on_click(cx.listener(|this, _, w, cx| {
                            this.open_palette(&OpenCommandPalette, w, cx)
                        })),
                )
                .child(self.render_layout_toggles(cx))
                .child(div().occlude().child({
                    // Themes and layouts, the current ones checked; the
                    // shortcut cycles themes without opening it.
                    let ws = cx.entity().downgrade();
                    button("theme-menu")
                        .ghost()
                        .small()
                        .icon(if light { icons::sun() } else { icons::moon() })
                        .tooltip(format!("Theme ({m}+K {m}+T cycles themes)"))
                        .dropdown_menu(move |mut menu, _, cx| {
                            menu = crate::menu_state::track_menu(menu, cx).min_w(px(MENU_MIN_W));
                            menu = menu.label("Theme");
                            for t in colors::THEMES {
                                let ws = ws.clone();
                                menu = menu.item(
                                    PopupMenuItem::new(colors::name(t))
                                        .checked(colors::current() == t)
                                        .on_click(move |_, _, cx| {
                                            let _ = ws.update(cx, |this, cx| this.set_theme(t, cx));
                                        }),
                                );
                            }
                            menu
                        })
                })),
        )
    }

    /// VS Code-style layout buttons: sidebar and results panel.
    /// The part is filled in while it is shown and only outlined when
    /// hidden. They do the same as Ctrl+B / Ctrl+J and the panels'
    /// own buttons, and they also work over a terminal, where the shell
    /// owns those keys.
    fn render_layout_toggles(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let m = mod_key();
        let side_on = self.show_side && !self.focus_mode;
        let out_on = self.output_shown();
        let side_tip = if self.focus_mode {
            format!("Peek the sidebar ({m}+B) \u{b7} focus mode is on")
        } else if side_on {
            format!("Hide the sidebar ({m}+B)")
        } else {
            format!("Show the sidebar ({m}+B)")
        };
        let out_tip = match (out_on, self.front_is_terminal()) {
            (true, _) => format!("Hide results, messages and log ({m}+J)"),
            (false, false) => format!("Show results, messages and log ({m}+J)"),
            // Ctrl+J belongs to the shell there.
            (false, true) => "Show the SQL tab's results, messages and log".to_string(),
        };
        // One tight group: no gap between the two, a wider gap after.
        h_flex()
            .id("layout-group")
            .debug_selector(|| "layout-group".into())
            .occlude()
            .mr_1()
            .child(
                button("layout-left")
                    .debug_selector(|| "layout-left".into())
                    .ghost()
                    .small()
                    .h(px(24.))
                    .w(px(26.))
                    .px_0()
                    .rounded(px(5.))
                    .child(layout_glyph(PanelEdge::Left, side_on, true))
                    .tooltip(side_tip)
                    .on_click(
                        cx.listener(|this, _, w, cx| this.toggle_side(&ToggleSidePanel, w, cx)),
                    ),
            )
            .child(
                button("layout-bottom")
                    .debug_selector(|| "layout-bottom".into())
                    .ghost()
                    .small()
                    .h(px(24.))
                    .w(px(26.))
                    .px_0()
                    .rounded(px(5.))
                    .child(layout_glyph(PanelEdge::Bottom, out_on, true))
                    .tooltip(out_tip)
                    .on_click(
                        cx.listener(|this, _, w, cx| this.toggle_output(&ToggleOutputPanel, w, cx)),
                    ),
            )
    }

    fn set_theme(&mut self, theme: olv_core::ThemeChoice, cx: &mut Context<Self>) {
        colors::apply(theme, cx);
        // The gutter mark carries a colour: redraw it in the new accent.
        self.doc.target = None;
        self.refresh_target(cx);
        self.save_settings("Theme");
        cx.notify();
    }

    /// Writes every setting at once, so changing one never drops another.
    fn save_settings(&mut self, what: &str) {
        let settings = olv_core::Settings {
            theme: colors::current(),
            layout: self.layout,
            page_rows: (self.page_rows != olv_core::DEFAULT_PAGE_ROWS).then_some(self.page_rows),
        };
        if let Err(e) = settings.save(&self.settings_path) {
            self.info(Level::Warning, format!("{what} changed but not saved: {e}"));
        }
    }

    fn toggle_theme(&mut self, _: &ToggleTheme, _: &mut Window, cx: &mut Context<Self>) {
        self.set_theme(colors::next(colors::current()), cx);
    }

    fn render_side_content(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match self.side_view {
            SideView::History => self.render_history(cx).into_any_element(),
            SideView::Connections => self.render_db_page(window, cx).into_any_element(),
            SideView::Terminal => self.render_terminal_page(cx).into_any_element(),
            SideView::Tunnels => self.render_tunnels_page(window, cx).into_any_element(),
            SideView::Macros => self.render_macros_page(cx),
        }
    }

    pub(crate) fn toggle_focus(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.focus_mode {
            self.focus_mode = false;
            self.show_side = self.side_before_focus;
        } else {
            self.side_before_focus = self.show_side;
            self.focus_mode = true;
            self.show_side = false;
        }
        self.save_session(cx);
        cx.notify();
    }

    /// Pin: leave focus mode with the sidebar docked.
    fn pin_sidebar(&mut self, cx: &mut Context<Self>) {
        self.focus_mode = false;
        self.show_side = true;
        self.save_session(cx);
        cx.notify();
    }

    /// A peek that just opened takes focus, so Esc closes it.
    pub(crate) fn focus_peek(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.focus_mode && self.show_side {
            self.peek_focus.focus(window, cx);
        }
    }

    /// In focus mode a pick in the peeking sidebar closes it.
    pub(crate) fn picked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.focus_mode && self.show_side {
            self.show_side = false;
            // Focus was in the peek, which is gone: back to the work.
            self.doc.editor.update(cx, |e, cx| e.focus(window, cx));
            cx.notify();
        }
    }

    /// The sidebar floating over the work, in focus mode.
    fn render_peek(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("peek")
            .debug_selector(|| "peek".into())
            .key_context("Peek")
            .on_action(cx.listener(|this, _: &PaletteClose, _, cx| {
                this.show_side = false;
                cx.notify();
            }))
            .track_focus(&self.peek_focus)
            .absolute()
            .top(px(TITLE_H))
            .bottom(px(STATUS_H + 6.))
            .left(px(RAIL_W))
            .w(px(self.side_width))
            .occlude()
            .bg(colors::bg_elevated())
            .border_1()
            .border_color(colors::border())
            .rounded(px(10.))
            .shadow_lg()
            .overflow_hidden()
            .child(
                h_flex()
                    .h(px(30.))
                    .px_2()
                    .gap_1()
                    .flex_shrink_0()
                    .child(small_text("Focus mode"))
                    .child(div().flex_1())
                    .child(
                        button("peek-pin")
                            .debug_selector(|| "peek-pin".into())
                            .ghost()
                            .xsmall()
                            .icon(icons::pin())
                            .tooltip("Pin the sidebar (leave focus mode)")
                            .on_click(cx.listener(|this, _, _, cx| this.pin_sidebar(cx))),
                    )
                    .child(
                        button("peek-close")
                            .debug_selector(|| "peek-close".into())
                            .ghost()
                            .xsmall()
                            .icon(icons::close())
                            .tooltip("Close (Esc)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_side = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_side_content(window, cx)),
            )
    }

    fn render_activity_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // Icon over a word: nobody has to guess what a glyph means.
        let item = |id: &'static str,
                    icon: Icon,
                    label: &'static str,
                    tip: String,
                    active: bool,
                    ready: bool| {
            let tip = format!("{label} · {tip}");
            h_flex()
                .id(id)
                .debug_selector(move || id.into())
                .size(px(36.))
                .justify_center()
                .rounded(px(8.))
                .text_color(if active {
                    colors::text()
                } else {
                    colors::text_muted()
                })
                .when(active, |d| d.bg(colors::bg_selected()))
                .when(ready, |d| {
                    d.cursor_pointer()
                        .hover(|d| d.bg(colors::bg_elevated()).text_color(colors::text()))
                })
                .child(icon.size(px(18.)))
                .tooltip(move |window, cx| {
                    crate::menu_state::Tip::new(tip.clone()).build(window, cx)
                })
        };
        let m = mod_key();
        v_flex()
            .w(px(RAIL_W))
            .h_full()
            .flex_shrink_0()
            .items_center()
            .gap_1()
            .pt_1()
            .pb_2()
            .border_r_1()
            .border_color(colors::border())
            .child(
                item(
                    "act-connections",
                    icons::database(),
                    "Databases",
                    format!("Show or hide connections ({m}+B)"),
                    self.show_side && self.side_view == SideView::Connections,
                    true,
                )
                .on_click(cx.listener(|this, _, w, cx| {
                    this.show_connections(w, cx);
                    this.focus_peek(w, cx);
                })),
            )
            .child(
                item(
                    "act-terminal",
                    icons::terminal(),
                    "Terminal",
                    format!("Open sessions, SSH hosts and shells (new one: {m}+Shift+`)"),
                    self.show_side && self.side_view == SideView::Terminal,
                    true,
                )
                .on_click(cx.listener(|this, _, w, cx| {
                    this.show_page(SideView::Terminal, cx);
                    this.focus_peek(w, cx);
                })),
            )
            .child(
                item(
                    "act-tunnels",
                    icons::tunnels(),
                    "Tunnels",
                    "SSH port forwards: start, stop and copy their address".into(),
                    self.show_side && self.side_view == SideView::Tunnels,
                    true,
                )
                .on_click(cx.listener(|this, _, w, cx| {
                    this.show_page(SideView::Tunnels, cx);
                    this.focus_peek(w, cx);
                })),
            )
            .child(
                item(
                    "act-macros",
                    icons::macros(),
                    "Macros",
                    format!("Scripts that run SQL and terminal steps (run one: {m}+Shift+R)"),
                    self.show_side && self.side_view == SideView::Macros,
                    true,
                )
                .on_click(cx.listener(|this, _, w, cx| {
                    this.show_macros_action(&ShowMacros, w, cx);
                    this.focus_peek(w, cx);
                })),
            )
            .child(
                item(
                    "act-history",
                    icons::history(),
                    "History",
                    "Query history: search, open or run again".into(),
                    self.show_side && self.side_view == SideView::History,
                    true,
                )
                .on_click(cx.listener(|this, _, w, cx| this.show_history(w, cx))),
            )
            .child(div().flex_1())
            .child(
                item(
                    "act-settings",
                    icons::settings(),
                    "Settings",
                    format!(
                        "Settings ({}+,): theme, rows per fetch, shortcuts and where your data lives",
                        mod_key()
                    ),
                    self.settings_dialog.is_some(),
                    true,
                )
                .on_click(cx.listener(|this, _, w, cx| this.open_settings(&OpenSettings, w, cx))),
            )
    }

    /// "Connect through": directly, or through a saved SSH host. For an SSH
    /// host this makes a jump chain, so the host itself and any host that
    /// already goes through it are left out (a loop). Each choice names its
    /// whole chain: "SSH: bastion → app-1".
    fn render_via_row(&self, f: &ConnectionForm, cx: &mut Context<Self>) -> impl IntoElement {
        let all = self.store.all();
        let me = f.editing;
        let hosts: Vec<(Uuid, String)> = all
            .iter()
            .filter(|c| c.engine == Engine::Ssh && Some(c.id) != me)
            .filter_map(|c| {
                let route = olv_core::ssh_route(all, c).ok()?;
                // Going through `c` would come back to the host being edited.
                if me.is_some_and(|me| route.iter().any(|r| r.id == me)) {
                    return None;
                }
                let names: Vec<&str> = route
                    .iter()
                    .map(|r| r.name.as_str())
                    .chain(std::iter::once(c.name.as_str()))
                    .collect();
                Some((c.id, names.join(" → ")))
            })
            .collect();
        let no_hosts = hosts.is_empty();
        // Hosts exist, but each goes through this one.
        let all_loop = no_hosts
            && all
                .iter()
                .any(|c| c.engine == Engine::Ssh && Some(c.id) != me);
        let via_btn = |key: String, target: Option<Uuid>, text: String| {
            let sel = key.clone();
            button(SharedString::from(key))
                .debug_selector(move || sel.clone())
                .small()
                .when(f.via == target, |b| b.primary())
                .when(f.via != target, |b| b.outline())
                .label(text)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(form) = &mut this.form {
                        form.via = target;
                        form.test = ConnTest::Idle;
                    }
                    cx.notify();
                }))
        };
        let ssh = f.engine == Engine::Ssh;
        v_flex()
            .gap_1()
            .child(
                div()
                    .text_size(px(ts::SMALL))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(colors::text_soft())
                    .child("Connect through"),
            )
            // One choice is no choice: with no SSH hosts saved, say how it
            // connects and how to change that.
            .when(!no_hosts, |d| {
                d.child(
                    h_flex()
                        .flex_wrap()
                        .gap_1()
                        .child(via_btn("via-direct".into(), None, "Direct".into()))
                        .children(hosts.into_iter().map(|(id, name)| {
                            via_btn(format!("via-{id}"), Some(id), format!("SSH: {name}"))
                        })),
                )
                .when(ssh && f.via.is_some(), |d| {
                    d.child(small_text(
                        "A jump host: its host name above is as seen from that server.",
                    ))
                })
            })
            .when(no_hosts, |d| {
                d.child(small_text(if all_loop {
                    "Directly. The other SSH hosts go through this one."
                } else if ssh {
                    "Directly. To reach it through another server, add that one as an SSH host first."
                } else {
                    "Directly. To go through a server, add it as an SSH host first."
                }))
            })
    }

    /// A path field with a Browse… button that fills it from the system's
    /// file picker.
    fn file_input(
        &self,
        id: &'static str,
        e: &Entity<InputState>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let target = e.clone();
        h_flex()
            .gap_1()
            .child(div().flex_1().min_w_0().child(Input::new(e)))
            .child(
                button(id)
                    .debug_selector(move || id.into())
                    .outline()
                    .small()
                    .icon(icons::folder())
                    .label("Browse…")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.browse_into(target.clone(), window, cx)
                    })),
            )
            .into_any_element()
    }

    /// Opens the file picker; the picked file's full path goes in `target`.
    pub(crate) fn browse_into(
        &mut self,
        target: Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let picked = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let paths = match picked.await {
                Ok(Ok(Some(paths))) => paths,
                // Cancelled: nothing changes.
                Ok(Ok(None)) => return,
                Ok(Err(e)) => {
                    let _ = this.update(cx, |this, cx| {
                        if let Some(f) = &mut this.form {
                            f.error = Some(format!("Could not open the file picker: {e}"));
                        }
                        cx.notify();
                    });
                    return;
                }
                Err(_) => return,
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                let text = path.display().to_string();
                target.update(cx, |s, cx| s.set_value(text, window, cx));
                // Setting a value in code sends no change event.
                this.forget_test(cx);
                this.refresh_name_hint(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// The dialog's Security row: the TLS mode, what it does, and the
    /// files it may need.
    fn render_tls_fields(&self, f: &ConnectionForm, cx: &mut Context<Self>) -> impl IntoElement {
        let label = |t: &'static str| {
            div()
                .text_size(px(ts::SMALL))
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors::text_soft())
                .child(t)
        };
        let file = |t: &'static str, input: AnyElement| {
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(label(t))
                .child(input)
        };
        let ca = self.file_input("browse-ca", &f.ca_file, cx);
        let cert = self.file_input("browse-cert", &f.cert_file, cx);
        let key = self.file_input("browse-key", &f.key_file, cx);
        let passphrase = div()
            .debug_selector(|| "key-passphrase".into())
            .child(Input::new(&f.key_passphrase).mask_toggle())
            .into_any_element();
        let mode_btn = |m: TlsMode| {
            let id = format!("tls-{}", m.label().to_lowercase().replace(' ', "-"));
            let sel = id.clone();
            button(SharedString::from(id))
                .debug_selector(move || sel.clone())
                .small()
                .when(f.tls_mode == m, |b| b.primary())
                .when(f.tls_mode != m, |b| b.outline())
                .label(m.label())
                .tooltip(m.explain_for(f.engine))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(form) = &mut this.form {
                        form.tls_mode = m;
                        form.tls_touched = true;
                        form.test = ConnTest::Idle;
                    }
                    cx.notify();
                }))
        };
        let mode = f.tls_mode;
        v_flex()
            .gap_2()
            .child(
                v_flex()
                    .gap_1()
                    .child(label("Security (TLS)"))
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_1()
                            .children(TlsMode::ALL.map(mode_btn)),
                    )
                    .child(small_text(mode.explain_for(f.engine))),
            )
            .when(mode.checks_ca(), |d| d.child(file("CA file", ca)))
            .when(
                mode != TlsMode::Off && takes_client_certificate(f.engine),
                |d| {
                    // Stacked: certificate paths are long, and half a path
                    // tells nothing.
                    d.child(
                        v_flex()
                            .id("tls-files")
                            .debug_selector(|| "tls-files".into())
                            .gap_2()
                            .child(file("Client certificate", cert))
                            .child(file("Client key", key))
                            .child(file("Key passphrase", passphrase))
                            .child(small_text(
                                "Only when the server asks for one. The file paths are saved; the passphrase goes to the keychain.",
                            )),
                    )
                },
            )
    }

    fn render_conn_dialog(&self, f: &ConnectionForm, cx: &mut Context<Self>) -> impl IntoElement {
        let label = |t: &'static str| {
            div()
                .text_size(px(ts::SMALL))
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors::text_soft())
                .child(t)
        };
        let field = |t: &'static str, input: AnyElement| {
            v_flex().gap_1().min_w_0().child(label(t)).child(input)
        };
        let input = |e: &Entity<InputState>| Input::new(e).into_any_element();
        let chip = |id: SharedString, on: bool| {
            let sel = id.to_string();
            button(id)
                .debug_selector(move || sel.clone())
                .small()
                .when(on, |b| b.primary())
                .when(!on, |b| b.outline())
        };

        // Left: what kind of connection.
        let engine_item = |id: &'static str,
                           e: Engine,
                           icon: gpui_kit::component::Icon,
                           title: &'static str,
                           sub: &'static str| {
            let on = f.engine == e;
            // A saved connection keeps its kind.
            let locked = f.editing.is_some() && !on;
            h_flex()
                .id(id)
                .debug_selector(move || id.into())
                .gap_3()
                .px_3()
                .py_2()
                .rounded(px(6.))
                .when(on, |d| {
                    d.bg(colors::bg_selected()).text_color(colors::text())
                })
                .when(locked, |d| d.text_color(colors::text_muted()).opacity(0.6))
                .when(!on && !locked, |d| {
                    d.cursor_pointer()
                        .text_color(colors::text_soft())
                        .hover(|d| d.bg(colors::bg_panel()).text_color(colors::text()))
                })
                .child(icon.size(px(16.)))
                .child(
                    v_flex()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(ts::BODY))
                                .when(on, |d| d.font_weight(FontWeight::SEMIBOLD))
                                .child(title),
                        )
                        .child(
                            div()
                                .text_size(px(ts::SMALL))
                                .text_color(colors::text_muted())
                                .child(sub),
                        ),
                )
                .on_click(cx.listener(move |this, _, window, cx| this.pick_engine(e, window, cx)))
        };
        let rail = v_flex()
            .w(px(200.))
            .flex_shrink_0()
            .p_2()
            .gap_1()
            .border_r_1()
            .border_color(colors::border())
            .child(engine_item(
                "eng-pg",
                Engine::Postgres,
                icons::database(),
                "PostgreSQL",
                "Database server",
            ))
            .child(engine_item(
                "eng-mysql",
                Engine::Mysql,
                icons::server(),
                "MySQL",
                "Also MariaDB",
            ))
            .child(engine_item(
                "eng-mssql",
                Engine::SqlServer,
                icons::server_cog(),
                "SQL Server",
                "Also Azure SQL",
            ))
            .child(engine_item(
                "eng-ch",
                Engine::ClickHouse,
                icons::warehouse(),
                "ClickHouse",
                "Analytics server",
            ))
            .child(engine_item(
                "eng-sqlite",
                Engine::Sqlite,
                icons::sqlite_file(),
                "SQLite",
                "A file on disk",
            ))
            .child(engine_item(
                "eng-ssh",
                Engine::Ssh,
                icons::terminal(),
                "SSH host",
                "Terminal and tunnels",
            ));

        // Right: the fields for that kind.
        let ssh = f.engine == Engine::Ssh;
        let sqlite = f.engine == Engine::Sqlite;
        let server = !ssh && !sqlite;
        let host_port = || {
            h_flex()
                .gap_2()
                .items_start()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(field("Host", input(&f.host))),
                )
                .child(div().w(px(96.)).child(field("Port", input(&f.port))))
        };
        let password_input = || Input::new(&f.password).mask_toggle().into_any_element();
        let mut body = v_flex().gap_4();
        if !ssh {
            body = body
                .child(
                    v_flex()
                        .gap_1()
                        .child(field("Connection URL", input(&f.url)))
                        .child(small_text(
                            "Optional. Paste one and the fields below fill in.",
                        )),
                )
                .child(div().h(px(1.)).bg(colors::border()));
        }
        if server {
            body = body
                .child(field("Name", input(&f.name)))
                .child(host_port())
                .child(field("Database", input(&f.database)))
                .child(
                    h_flex()
                        .gap_2()
                        .items_start()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(field("User", input(&f.user))),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(field("Password", password_input())),
                        ),
                )
                .child(small_text(if f.has_password {
                    "Saved in the OS keychain. Leave it empty to keep it."
                } else {
                    "The password goes in the OS keychain, never in a file."
                }));
            body = body.child(self.render_via_row(f, cx));
        }
        if sqlite {
            body = body.child(field("Name", input(&f.name))).child(
                v_flex()
                    .gap_1()
                    .child(field("File", self.file_input("browse-path", &f.path, cx)))
                    .child(small_text("The full path to the .sqlite or .db file.")),
            );
        }
        if ssh {
            let auth_btn = |id: &'static str, a: SshAuthChoice, text: &'static str| {
                chip(id.into(), f.ssh_auth == a)
                    .label(text)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(form) = &mut this.form {
                            form.ssh_auth = a;
                        }
                        cx.notify();
                    }))
            };
            body = body
                .child(field("Name", input(&f.name)))
                .child(host_port())
                .child(field("User", input(&f.user)))
                .child(
                    v_flex().gap_1().child(label("Sign in with")).child(
                        h_flex()
                            .gap_1()
                            .child(auth_btn("auth-pw", SshAuthChoice::Password, "Password"))
                            .child(auth_btn("auth-key", SshAuthChoice::Key, "Key file"))
                            .child(auth_btn("auth-agent", SshAuthChoice::Agent, "SSH agent")),
                    ),
                )
                .when(f.ssh_auth == SshAuthChoice::Key, |d| {
                    d.child(field(
                        "Key file",
                        self.file_input("browse-key-file", &f.path, cx),
                    ))
                })
                .when(f.ssh_auth != SshAuthChoice::Agent, |d| {
                    d.child(
                        v_flex()
                            .gap_1()
                            .child(field(
                                if f.ssh_auth == SshAuthChoice::Key {
                                    "Key passphrase"
                                } else {
                                    "Password"
                                },
                                password_input(),
                            ))
                            .child(small_text(if f.has_password {
                                "Leave it empty to keep the saved one."
                            } else {
                                "Leave it empty to be asked in the terminal."
                            })),
                    )
                })
                // A jump host (ProxyJump): reach this one through another.
                .child(self.render_via_row(f, cx));
        }
        let env_btn = |e: Environment| {
            chip(format!("env-{}", e.label()).into(), f.environment == e)
                .label(e.label())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(form) = &mut this.form {
                        form.environment = e;
                        // Prod checks the server's certificate unless the
                        // user chose otherwise.
                        if !form.tls_touched {
                            form.tls_mode = if e == Environment::Prod {
                                TlsMode::VerifyFull
                            } else {
                                TlsMode::Prefer
                            };
                        }
                    }
                    cx.notify();
                }))
        };
        body = body.child(
            v_flex()
                .gap_1()
                .child(label("Environment"))
                .child(
                    h_flex()
                        .gap_1()
                        .child(env_btn(Environment::Local))
                        .child(env_btn(Environment::Dev))
                        .child(env_btn(Environment::Staging))
                        .child(env_btn(Environment::Prod)),
                )
                .when(f.environment == Environment::Prod && f.engine != Engine::Ssh, |d| {
                    d.child(small_text(
                        "Prod: the switches below can guard against a slip. Your choice.",
                    ))
                }),
        );
        if f.engine != Engine::Ssh {
            body = body.child(self.render_safety_switches(f, cx));
        }
        // Last: most connections keep the default.
        if has_tls_settings(f.engine) {
            body = body.child(self.render_tls_fields(f, cx));
        }

        // Footer: test on the left with its result, save on the right.
        let status = match (&f.error, &f.test) {
            (Some(e), _) => Some((icons::error(), colors::error_text(), e.clone())),
            (None, ConnTest::Testing) => Some((
                icons::spinner(),
                colors::text_muted(),
                "Testing…".to_owned(),
            )),
            (None, ConnTest::Ok(m)) => Some((icons::ok_mark(), colors::ok_text(), m.clone())),
            (None, ConnTest::Failed(m)) => Some((icons::error(), colors::error_text(), m.clone())),
            (None, ConnTest::Idle) => None,
        };
        let testing = matches!(f.test, ConnTest::Testing);
        let editing = f.editing.is_some();
        let footer = dialog_footer()
            .child(
                button("form-test")
                    .debug_selector(|| "form-test".into())
                    .small()
                    .outline()
                    .icon(icons::plug())
                    .label("Test connection")
                    .off(testing)
                    .on_click(cx.listener(|this, _, window, cx| this.test_connection(window, cx))),
            )
            .child(
                h_flex()
                    .id("form-status")
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .text_size(px(ts::SMALL))
                    .when_some(status, |d, (icon, color, text)| {
                        d.text_color(color)
                            .child(icon.size(px(14.)).flex_shrink_0())
                            .child(div().truncate().child(text.clone()))
                            .tooltip(move |window, cx| {
                                crate::menu_state::Tip::new(text.clone()).build(window, cx)
                            })
                    }),
            )
            .child(
                button("form-cancel")
                    .debug_selector(|| "form-cancel".into())
                    .small()
                    .ghost()
                    .label("Cancel")
                    .tooltip("Close without saving (Esc)")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_form(&ConnDialogClose, window, cx)
                    })),
            )
            .child(
                button("form-save")
                    .debug_selector(|| "form-save".into())
                    .small()
                    .primary()
                    .label(if editing { "Save" } else { "Save and connect" })
                    .tooltip(if editing {
                        "Save (Enter)"
                    } else {
                        "Save and connect (Enter)"
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.save_form(window, cx))),
            );

        let title = if f.editing.is_some() {
            "Edit connection"
        } else {
            "New connection"
        };
        dialog_scrim("conn-dialog-scrim").child(
            dialog_box("conn-dialog", 720.)
                .key_context("ConnectionDialog")
                .track_focus(&f.focus)
                .on_action(cx.listener(Self::close_form))
                .on_action(cx.listener(Self::submit_form))
                // One height for every kind: switching kinds must not make
                // the dialog jump. Longer forms scroll inside.
                .h(px(CONN_DIALOG_H))
                .child(dialog_header(
                    title,
                    "form-close",
                    cx.listener(|this, _, window, cx| {
                        this.close_form(&ConnDialogClose, window, cx)
                    }),
                ))
                .child(
                    h_flex()
                        .flex_1()
                        .min_h_0()
                        .items_stretch()
                        .child(rail)
                        .child(
                            div()
                                .id("conn-dialog-body")
                                .debug_selector(|| "conn-dialog-body".into())
                                .flex_1()
                                .min_w_0()
                                .overflow_y_scrollbar()
                                .p_4()
                                .child(body),
                        ),
                )
                .child(footer),
        )
    }

    /// The tab's connection: environment colour and name.
    /// Picking another one points this tab at it (refused while a
    /// transaction is open, like any switch).
    /// Read-only, manual commit and confirm-by-name: one switch each, off
    /// unless the user turns it on. One compact row; each switch's tooltip
    /// says what it does. The switch and its word are one click target.
    fn render_safety_switches(&self, f: &ConnectionForm, cx: &mut Context<Self>) -> Div {
        type Flip = fn(&mut ConnectionForm);
        let item = |id: &'static str, name: &'static str, about: &'static str, on: bool, flip: Flip| {
            h_flex()
                .id(id)
                .debug_selector(move || id.to_string())
                .gap_2()
                .py(px(4.))
                .px_2()
                .rounded(px(6.))
                .cursor_pointer()
                .hover(|d| d.bg(colors::bg_elevated()))
                .child(
                    gpui_kit::component::switch::Switch::new(SharedString::from(format!("{id}-switch")))
                        .checked(on)
                        .tab_stop(false),
                )
                .child(div().text_size(px(ts::BODY)).child(name))
                .tooltip(move |w, cx| crate::menu_state::Tip::new(about).build(w, cx))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(form) = &mut this.form {
                        flip(form);
                    }
                    cx.notify();
                }))
        };
        v_flex()
            .gap_1()
            .child(
                div()
                    .text_size(px(ts::SMALL))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(colors::text_soft())
                    .child("Safety"),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_1()
                    .ml(px(-8.))
                    .child(item(
                        "form-read-only",
                        "Read-only",
                        "Statements that change data or structure are not run.",
                        f.read_only,
                        |f| f.read_only = !f.read_only,
                    ))
                    .when(f.engine.has_transactions(), |d| {
                        d.child(item(
                            "form-manual-commit",
                            "Manual commit",
                            "Changes wait until you Commit. Off: each statement is saved at once.",
                            f.manual_commit,
                            |f| f.manual_commit = !f.manual_commit,
                        ))
                    })
                    .child(item(
                        "form-confirm-name",
                        "Confirm by name",
                        "DROP, TRUNCATE and DELETE without WHERE always ask first. On: you also type the connection name.",
                        f.confirm_by_name,
                        |f| f.confirm_by_name = !f.confirm_by_name,
                    )),
            )
    }

    fn render_connection_picker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let cfg = self.active_config();
        let tip = cfg
            .map(|c| {
                format!(
                    "{} · {} · {}. Where this tab runs: change it here",
                    c.name,
                    c.environment.label(),
                    c.engine.label()
                )
            })
            .unwrap_or_else(|| "Pick where this tab runs".into());
        button("conn-picker")
            .debug_selector(|| "conn-picker".into())
            .small()
            .ghost()
            .rounded(px(0.))
            .child(icons::database().size(px(14.)).text_color(colors::text_muted()))
            .when_some(cfg, |b, c| {
                b.child(
                    div()
                        .max_w(px(240.))
                        .truncate()
                        .text_color(colors::text())
                        .child(c.name.clone()),
                )
                .child(env_word(c.environment))
            })
            .when(cfg.is_none(), |b| {
                b.child(
                    div()
                        .text_color(colors::focus())
                        .child("Choose a database"),
                )
            })
            .child(
                icons::chevron_down()
                    .size(px(12.))
                    .text_color(colors::text_muted()),
            )
            .tooltip(tip)
            // A list with a find field drops under the chip (sidebar.rs).
            .on_click(cx.listener(|this, _, window, cx| this.toggle_switcher(window, cx)))
    }

    /// The tree and details panel share the tab's connection: while a query
    /// runs, columns wait for it. Say so instead of a plain "Loading".
    pub(crate) fn loading_columns_text(&self) -> &'static str {
        if matches!(self.doc.run, RunState::Running { .. }) {
            "Waiting for the running query…"
        } else {
            "Loading columns…"
        }
    }

    /// "rnacen ⌄" after the connection: the schema (PG) or database (MySQL)
    /// that names without one resolve against.
    fn render_namespace_picker(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let ns = self.doc.namespaces.clone()?;
        if !matches!(self.doc.conn, ConnState::Connected { .. }) {
            return None;
        }
        let (what, none) = match ns.kind {
            olv_drivers::NamespaceKind::Schema => ("schema", "no schema"),
            olv_drivers::NamespaceKind::Database => ("database", "no database"),
        };
        let ws = cx.entity().downgrade();
        let current = ns.current.clone();
        Some(
            button("namespace-picker")
                .debug_selector(|| "namespace-picker".into())
                .ghost()
                .small()
                .rounded(px(0.))
                .label(current.clone().unwrap_or_else(|| none.to_string()))
                .dropdown_caret(true)
                .tooltip(format!(
                    "Default {what}: names without one are looked up here"
                ))
                .dropdown_menu(move |menu, _, cx| {
                    let mut menu = crate::menu_state::track_menu(menu, cx)
                        .min_w(px(MENU_MIN_W))
                        .max_h(px(420.))
                        // A scroll area only for a long list: on a short one
                        // it scrolled to the tick and slid.
                        .scrollable(ns.all.len() > MENU_SCROLL_FROM)
                        .label(if what == "schema" {
                            "Default schema"
                        } else {
                            "Database"
                        });
                    for name in &ns.all {
                        let ws = ws.clone();
                        let pick = name.clone();
                        menu = menu.item(
                            PopupMenuItem::new(name.clone())
                                .checked(current.as_ref() == Some(name))
                                .on_click(move |_, window, cx| {
                                    let pick = pick.clone();
                                    let _ = ws.update(cx, |this, cx| {
                                        this.use_namespace(pick, window, cx)
                                    });
                                }),
                        );
                    }
                    menu
                }),
        )
    }

    /// Switches the tab's default schema (database on MySQL), then reloads
    /// the tree where that changes what it shows.
    pub(crate) fn use_namespace(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ConnState::Connected { session, .. } = &self.doc.conn else {
            return;
        };
        if matches!(self.doc.run, RunState::Running { .. }) {
            self.info(Level::Info, "Wait for the query to finish, then switch.");
            return cx.notify();
        }
        let database = self
            .doc
            .namespaces
            .as_ref()
            .is_some_and(|n| n.kind == olv_drivers::NamespaceKind::Database);
        let session = session.clone();
        let doc_id = self.doc.id();
        self.doc.namespace_gen += 1;
        // A paged read ends with the switch: its rows stay, no more come.
        self.doc.more = false;
        let target = name.clone();
        let pending = io::spawn(async move {
            let mut s = session.lock().await;
            s.use_namespace(&target).await?;
            s.namespaces().await
        });
        cx.spawn_in(window, async move |this, cx| {
            let executor = cx.background_executor().clone();
            let result = pending.wait(&executor).await;
            let _ = this.update_in(cx, |this, window, cx| {
                let _ = this.in_doc(doc_id, |this| {
                    match result {
                        Ok(Ok(ns)) => {
                            this.doc.namespaces = ns;
                            this.doc.namespace_pick = Some(name.clone());
                            let what = if database { "database" } else { "schema" };
                            this.info(
                                Level::Info,
                                format!("Names without a {what} now use {name}."),
                            );
                            if database {
                                this.refresh_tables(window, cx);
                            }
                        }
                        Ok(Err(e)) => {
                            this.info(
                                Level::Error,
                                format!("Could not switch to {name}: {}", e.message),
                            );
                            this.doc.output_tab = OutputTab::Messages;
                        }
                        Err(e) => {
                            this.info(Level::Error, format!("Could not switch to {name}: {e}"))
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// The connection failed: one banner over the editor, where the person
    /// is looking, that says what it means and offers the fix. The raw text
    /// is in Messages and on hover. (Pattern: a banner tied to the part it
    /// is about, not a toast and not the status bar.)
    fn render_conn_banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let ConnState::Failed(raw) = &self.doc.conn else {
            return None;
        };
        let cfg = self.active_config()?;
        let plain = crate::plain_errors::connect_problem(raw);
        let raw_tip = raw.clone();
        Some(
            h_flex()
                .id("conn-banner")
                .debug_selector(|| "conn-banner".into())
                .mx_2()
                .mb_2()
                .px_3()
                .py_2()
                .gap_3()
                .rounded(px(8.))
                .bg(colors::error_soft())
                .border_1()
                .border_color(colors::error().opacity(0.35))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(colors::error_text())
                        .child(icons::error().size(px(16.))),
                )
                .child(
                    v_flex()
                        .id("conn-banner-text")
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(ts::BODY))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(format!("Can't connect to {}", cfg.name)),
                        )
                        .child(
                            // Wraps in a narrow window rather than cutting
                            // off the part that says what to do.
                            div()
                                .text_size(px(ts::BODY))
                                .text_color(colors::text_soft())
                                .child(plain.map_or_else(|| raw.clone(), str::to_owned)),
                        )
                        .tooltip(move |window, cx| {
                            crate::menu_state::Tip::new(raw_tip.clone()).build(window, cx)
                        }),
                )
                .child(
                    button("conn-banner-retry")
                        .debug_selector(|| "conn-banner-retry".into())
                        .small()
                        .primary()
                        .icon(icons::reconnect())
                        .label("Retry")
                        .tooltip(format!("Connect again ({}+R)", mod_key()))
                        .on_click(cx.listener(|this, _, w, cx| this.reconnect(&Reconnect, w, cx))),
                )
                .child(
                    button("conn-banner-edit")
                        .debug_selector(|| "conn-banner-edit".into())
                        .small()
                        .outline()
                        .label("Edit connection")
                        .tooltip("Change the host, port, user or security")
                        .on_click(cx.listener(|this, _, w, cx| {
                            this.edit_active_connection(&EditConnection, w, cx)
                        })),
                )
                .into_any_element(),
        )
    }

    /// The address bar: one row under the tabs that says where this tab runs
    /// (database · env, schema) and then what to do with it. Run is the one
    /// filled control (red on Prod); the rest are icons with tooltips.
    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let cfg = self.active_config();
        let prod = cfg.is_some_and(|c| c.environment == Environment::Prod);
        let running = matches!(self.doc.run, RunState::Running { .. });
        let manual = self.doc.commit_mode == CommitMode::Manual;
        let no_transactions = self
            .active_config()
            .map(|c| c.engine)
            .filter(|e| !e.has_transactions())
            .map(|e| e.label());
        let m = mod_key();
        let namespace = self.render_namespace_picker(cx);
        let chip = h_flex()
            .id("address-chip")
            .h(px(28.))
            .flex_shrink_0()
            .rounded(px(6.))
            .border_1()
            .border_color(if prod { colors::error() } else { colors::border() })
            .bg(colors::bg_base())
            .overflow_hidden()
            .child(self.render_connection_picker(cx))
            .when_some(namespace, |d, p| {
                d.child(div().w(px(1.)).h_full().bg(colors::border()))
                    .child(p)
            });
        let icon_btn = |id: &'static str, icon: Icon, tip: String| {
            button(id)
                .debug_selector(move || id.into())
                .ghost()
                .small()
                .icon(icon)
                .tooltip(tip)
        };
        h_flex()
            .relative()
            .h(px(40.))
            .flex_shrink_0()
            .gap_1()
            .px_2()
            .border_b_1()
            .border_color(colors::border())
            .when(prod, |d| d.bg(colors::prod_tint()))
            .child(chip)
            .when(cfg.is_some_and(|c| c.is_read_only()), |d| {
                // In a narrow split pane this is the part that gives way:
                // the word shortens, the lock and the tooltip stay.
                d.child(
                    h_flex()
                        .id("read-only-tag")
                        .debug_selector(|| "read-only-tag".into())
                        .min_w(px(18.))
                        .overflow_hidden()
                        .gap_1()
                        .pl_1()
                        .text_color(colors::text_muted())
                        .child(icons::lock().size(px(12.)).flex_shrink_0())
                        .child(div().min_w_0().truncate().child(small_text("Read-only")))
                        .tooltip(|window, cx| {
                            crate::menu_state::Tip::new(
                                "Read-only: statements that change data are not run".to_string(),
                            )
                            .build(window, cx)
                        }),
                )
            })
            .child(div().w(px(1.)).h(px(18.)).mx_1().flex_shrink_0().bg(colors::border()))
            .when(!running, |d| {
                let label = match self.doc.target {
                    Some((RunTarget::Selection, _)) => {
                        format!("Run the selected text ({m}+Enter)")
                    }
                    _ => format!("Run statement ({m}+Enter)"),
                };
                // The one filled control on the bar. On Prod it is solid red,
                // drawn here: the kit's custom colour only tints at rest.
                let run: AnyElement = if prod && cfg.is_some() {
                    let tip = label.clone();
                    div()
                        .id("run")
                        .debug_selector(|| "run".into())
                        .size(px(28.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(6.))
                        .cursor_pointer()
                        .bg(colors::error())
                        .text_color(gpui::white())
                        .hover(|d| d.opacity(0.88))
                        .active(|d| d.opacity(0.75))
                        .child(icons::play().size(px(14.)))
                        .tooltip(move |window, cx| {
                            crate::menu_state::Tip::new(tip.clone()).build(window, cx)
                        })
                        .on_click(
                            cx.listener(|this, _, w, cx| this.run_statement(&RunStatement, w, cx)),
                        )
                        .into_any_element()
                } else {
                    button("run")
                        .debug_selector(|| "run".into())
                        .primary()
                        .small()
                        .icon(icons::play())
                        .off(cfg.is_none())
                        .tooltip(if cfg.is_none() {
                            "Pick a database first".to_string()
                        } else {
                            label
                        })
                        .on_click(
                            cx.listener(|this, _, w, cx| this.run_statement(&RunStatement, w, cx)),
                        )
                        .into_any_element()
                };
                d.child(run)
                .child(
                    icon_btn(
                        "run-script",
                        icons::run_script(),
                        format!("Run all, top to bottom ({m}+Shift+Enter)"),
                    )
                    .off(cfg.is_none())
                    .on_click(cx.listener(|this, _, w, cx| this.run_script(&RunScript, w, cx))),
                )
            })
            .when(running, |d| {
                let cancelling = matches!(
                    self.doc.run,
                    RunState::Running {
                        cancelling: true,
                        ..
                    }
                );
                d.child(
                    button("cancel")
                        .debug_selector(|| "cancel".into())
                        .danger()
                        .small()
                        .icon(if cancelling { icons::spinner() } else { icons::stop() })
                        .off(cancelling)
                        .tooltip(if cancelling {
                            "Waiting for the server to stop the query".to_string()
                        } else {
                            format!("Stop the query ({m}+.)")
                        })
                        .on_click(
                            cx.listener(|this, _, w, cx| this.cancel_query(&CancelQuery, w, cx)),
                        ),
                )
                .child(
                    icon_btn("run-script-off", icons::run_script(), "Running…".into()).off(true),
                )
            })
            .when(!running, |d| {
                let ready = cfg.is_some() && explain_prefix(cfg.map(|c| c.engine)).is_some();
                d.child(
                    icon_btn(
                        "explain",
                        icons::explain(),
                        if cfg.is_none() {
                            "Pick a database first".into()
                        } else if ready {
                            format!("Explain: the plan, nothing is run ({m}+E)")
                        } else {
                            "Explain is not ready for this database yet".into()
                        },
                    )
                    .off(!ready)
                    .on_click(cx.listener(|this, _, w, cx| this.explain(&ExplainQuery, w, cx))),
                )
            })
            .child(
                icon_btn(
                    "format-sql",
                    icons::format(),
                    "Format: one clause per line (Shift+Alt+F)".into(),
                )
                .on_click(cx.listener(|this, _, w, cx| this.format_sql(&FormatSql, w, cx))),
            )
            .when(self.doc.tx_open, |d| {
                d.child(div().w(px(1.)).h(px(18.)).mx_1().bg(colors::border()))
                    .child(
                        button("commit")
                            .debug_selector(|| "commit".into())
                            .success()
                            .small()
                            .icon(icons::commit())
                            .label("Commit")
                            .tooltip(format!("Commit ({m}+Alt+Enter)"))
                            .on_click(cx.listener(|this, _, w, cx| this.commit(&Commit, w, cx))),
                    )
                    .child(
                        button("rollback")
                            .debug_selector(|| "rollback".into())
                            .small()
                            .icon(icons::rollback())
                            .label("Roll back")
                            .tooltip(format!("Roll back ({m}+Alt+Backspace)"))
                            .on_click(
                                cx.listener(|this, _, w, cx| this.rollback(&Rollback, w, cx)),
                            ),
                    )
            })
            .child(div().flex_1())
            .child(
                button("commit-mode")
                    .debug_selector(|| "commit-mode".into())
                    .ghost()
                    .small()
                    .icon(icons::commit_mode())
                    // Icon only: the status bar already says "Manual commit".
                    .off(no_transactions.is_some())
                    .tooltip(if let Some(e) = no_transactions {
                        format!("{e} has no transactions: every statement is saved when it runs.")
                    } else if manual {
                        format!("Manual commit: changes wait for Commit. Switch ({m}+Alt+A)")
                    } else {
                        format!("Auto-commit: every statement is saved at once. Switch ({m}+Alt+A)")
                    })
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.toggle_commit_mode(&ToggleCommitMode, w, cx)
                    })),
            )
            .child(
                icon_btn("tab-history", icons::history(), "History".into())
                    .on_click(cx.listener(|this, _, w, cx| this.show_history(w, cx))),
            )
            .child(
                icon_btn(
                    "split-right",
                    icons::split_right(),
                    format!("Split right: a second pane ({m}+\\)"),
                )
                .on_click(cx.listener(|this, _, w, cx| this.split_right(&SplitRight, w, cx))),
            )
            .child(
                icon_btn("tab-more", icons::more(), "More".into())
                    .dropdown_menu(move |menu, _, cx| {
                        crate::menu_state::track_menu(menu, cx)
                            .min_w(px(MENU_MIN_W))
                            .menu_with_icon(
                                "Preview affected rows",
                                icons::in_menu(icons::view()),
                                Box::new(PreviewAffectedRows),
                            )
                            .separator()
                            // Icons on every row, as on the tree's
                            // connection menu, so the words line up.
                            .menu_with_icon("Reconnect", icons::in_menu(icons::reconnect()), Box::new(Reconnect))
                            .menu_with_icon("Disconnect", icons::in_menu(icons::unplug()), Box::new(Disconnect))
                            .menu_with_icon("Open in terminal", icons::in_menu(icons::terminal()), Box::new(OpenInTerminal))
                            .menu_with_icon("Copy connection URL", icons::in_menu(icons::copy()), Box::new(CopyConnectionUrl))
                            .menu_with_icon("Edit connection…", icons::in_menu(icons::edit()), Box::new(EditConnection))
                    }),
            )
            .when_some(self.switcher.as_ref(), |d, sw| d.child(self.render_switcher(sw, cx)))
    }

    fn render_tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // The bar draws its bottom line per piece, so the active tab can
        // leave it out and join the editor below it.
        // Past a handful of tabs, drop the connection name and cap titles so
        // more fit; the rest scroll, with the active one kept in view.
        // Split: this pane's tabs only (the pane of the tab in front).
        let pane_right = self
            .split
            .as_ref()
            .map(|sp| self.tab_id(self.active_tab).is_some_and(|k| sp.right.contains(&k)));
        let in_pane = |ix: usize| match (&self.split, pane_right) {
            (Some(sp), Some(right)) => {
                self.tab_id(ix).is_some_and(|k| sp.right.contains(&k) == right)
            }
            _ => true,
        };
        let compact = (0..self.tabs.len()).filter(|&i| in_pane(i)).count() > 5;
        let (scroll, scrolled_to) = if self.pane_other {
            (&self.tab_scroll_other, &self.tab_scrolled_to_other)
        } else {
            (&self.tab_scroll, &self.tab_scrolled_to)
        };
        if scrolled_to.get() != Some(self.active_tab) {
            // Item positions count this pane's tabs only.
            let pos = (0..self.active_tab).filter(|&i| in_pane(i)).count();
            scroll.scroll_to_item(pos);
            scrolled_to.set(Some(self.active_tab));
        }
        // File-tab strip (docs/design/fresh/mockup.html): flush tabs split by
        // hairlines on a grey strip; the active tab is the sheet's colour and
        // opens into the address bar below (no line under it).
        let mut bar = h_flex()
            .id("tab-bar")
            .track_scroll(scroll)
            .size_full()
            .items_stretch()
            .overflow_x_scroll();
        for (ix, tab) in self.tabs.iter().enumerate() {
            if !in_pane(ix) {
                continue;
            }
            let active = ix == self.active_tab;
            let mut running = false;
            let mut subtitle = None;
            let (label, strip, closable): (String, Option<Environment>, bool) = match tab {
                MainTab::Query(id) => {
                    let d = self.doc_ref(*id).expect("every SQL tab has a Doc");
                    running = matches!(d.run, RunState::Running { .. });
                    let conn = d.active.or(d.want).and_then(|c| self.store.get(c));
                    // Where it runs lives in the address bar; the tab only
                    // says so on hover.
                    subtitle = conn.map(|c| format!("Runs on {} · {}", c.name, c.environment.label()));
                    (d.title.clone(), conn.map(|c| c.environment), true)
                }
                MainTab::Terminal(t) => {
                    let t = t.read(cx);
                    let mut title = t.title.clone();
                    if t.exited.is_some() {
                        title.push_str(" (exited)");
                    }
                    (title, None, true)
                }
                MainTab::Details(v) => {
                    let v = v.read(cx);
                    subtitle = Some(format!("Details · {} · {}", v.place.conn_name, v.place.env.label()));
                    (v.title(), Some(v.place.env), true)
                }
                MainTab::Macro(m) => {
                    let m = m.read(cx);
                    running = m.running();
                    let mut title = m.name.clone();
                    if m.dirty(cx) {
                        title.push_str(" •");
                    }
                    (title, None, true)
                }
            };
            let icon = match tab {
                _ if running => icons::spinner(),
                MainTab::Query(_) => icons::sql_file(),
                MainTab::Terminal(_) => icons::terminal(),
                MainTab::Macro(_) => icons::macros(),
                MainTab::Details(v) => v.read(cx).icon(),
            };
            let pinned = self.is_pinned(ix);
            let tab_id = self.tab_id(ix);
            let menu = tab_menu(
                cx.entity().downgrade(),
                tab_id,
                pinned,
                self.closed_tabs.last().map(|(_, t)| t.clone()),
            );
            bar = bar.child(
                h_flex()
                    .id(("tab", ix))
                    .debug_selector(move || format!("tab-{ix}"))
                    .relative()
                    .h_full()
                    .pl(px(12.))
                    .pr(px(if closable { 6. } else { 12. }))
                    .gap(px(7.))
                    .flex_shrink_0()
                    .group("tab")
                    .cursor_pointer()
                    .text_size(px(ts::BODY))
                    .border_r_1()
                    .border_color(colors::border())
                    // The other pane's front tab: still the sheet's colour,
                    // quieter text, so the pane with the keyboard stands out.
                    .when(active, |d| {
                        d.bg(colors::bg_base()).text_color(if self.pane_other {
                            colors::text_muted()
                        } else {
                            colors::text()
                        })
                    })
                    // One hover per element (GPUI panics on a second).
                    // Tabs behind: a touch lighter (Regular, not the UI's 450),
                    // so the one in front reads first.
                    .when(!active, |d| {
                        d.border_b_1()
                            .font_weight(FontWeight::NORMAL)
                            .text_color(colors::text_soft())
                            .hover(|d| d.bg(colors::bg_selected()).text_color(colors::text()))
                    })
                    // Prod and Staging: a 2 px line across the top, so a
                    // risky tab is seen from across the strip.
                    .when_some(
                        strip.filter(|e| matches!(e, Environment::Prod | Environment::Staging)),
                        |d, e| {
                            d.child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .right_0()
                                    .h(px(2.))
                                    .bg(if e == Environment::Prod {
                                        colors::error()
                                    } else {
                                        colors::warn()
                                    }),
                            )
                        },
                    )
                    .child(div().flex_shrink_0().text_color(colors::text_muted()).child(icon.size(px(14.))))
                    .child(
                        div()
                            .max_w(px(if compact { 120. } else { 200. }))
                            .truncate()
                            .child(label),
                    )
                    .when_some(subtitle, |d, t| {
                        d.tooltip(move |window, cx| {
                            crate::menu_state::Tip::new(t.clone()).build(window, cx)
                        })
                    })
                    .when(pinned, |d| {
                        d.child(
                            button(("unpin-tab", ix))
                                .ghost()
                                .xsmall()
                                .icon(icons::pin())
                                .tooltip("Pinned: click to unpin")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    if let Some(id) = tab_id {
                                        this.toggle_pin(id, cx);
                                    }
                                })),
                        )
                    })
                    // Close shows on the active tab and on hover; its space
                    // stays reserved so titles never shift.
                    .when(closable && !pinned, |d| {
                        d.child(
                            div()
                                .when(!active, |d| {
                                    d.invisible().group_hover("tab", |s| s.visible())
                                })
                                .child(
                                    button(("close-tab", ix))
                                        .debug_selector(move || format!("close-tab-{ix}"))
                                        .ghost()
                                        .xsmall()
                                        .icon(icons::close())
                                        .tooltip(format!("Close ({}+W)", mod_key()))
                                        .on_click(cx.listener(move |this, _, w, cx| {
                                            this.close_tab(ix, w, cx)
                                        })),
                                ),
                        )
                    })
                    .on_click(cx.listener(move |this, _, w, cx| this.activate_tab(ix, w, cx)))
                    .context_menu(menu),
            );
        }
        // Every tab in one list, grouped by connection (terminals together),
        // groups in the order they first appear.
        let ws = cx.entity().downgrade();
        let mut groups: Vec<(String, Vec<TabEntry>)> = Vec::new();
        for (ix, t) in self.tabs.iter().enumerate() {
            if !in_pane(ix) {
                continue;
            }
            let (group, label) = match t {
                MainTab::Query(id) => {
                    let d = self.doc_ref(*id);
                    let conn = d
                        .and_then(|d| d.active.or(d.want))
                        .and_then(|c| self.store.get(c))
                        .map(|c| c.name.clone())
                        .unwrap_or_else(|| "No connection".into());
                    (conn, d.map(|d| d.title.clone()).unwrap_or_default())
                }
                MainTab::Terminal(t) => ("Terminals".into(), t.read(cx).title.clone()),
                MainTab::Macro(m) => ("Macros".into(), m.read(cx).name.clone()),
                MainTab::Details(v) => ("Details".into(), v.read(cx).title()),
            };
            let entry = (ix, label, ix == self.active_tab);
            match groups.iter_mut().find(|(g, _)| *g == group) {
                Some((_, list)) => list.push(entry),
                None => groups.push((group, vec![entry])),
            }
        }
        // This pane's tabs only, and this pane's strip.
        let count = (0..self.tabs.len()).filter(|&i| in_pane(i)).count();
        // Fade whichever edge has more tabs behind it.
        let edges = |scroll: &ScrollHandle| {
            let offset = scroll.offset().x;
            let max = scroll.max_offset().x;
            (max > px(1.), offset < px(-1.), max > px(1.) && offset > -max + px(1.))
        };
        let seen = edges(scroll);
        let (_, more_left, more_right) = seen;
        let max = scroll.max_offset().x;
        // The strip learns its width only when it is laid out: after a split
        // or a resize, draw again once it is known, or the list and the fades
        // stay as they were for the old width.
        let check = {
            let scroll = scroll.clone();
            let ws = cx.entity().downgrade();
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    if edges(&scroll) != seen {
                        let ws = ws.clone();
                        window.on_next_frame(move |_, cx| {
                            let _ = ws.update(cx, |_, cx| cx.notify());
                        });
                    }
                },
            )
            .absolute()
            .size_0()
        };
        let mut tools = h_flex()
            .h_full()
            .flex_shrink_0()
            .px_1()
            .gap_1()
            .border_b_1()
            .border_color(colors::border());
        // The full list only once some tabs are out of sight.
        tools = tools.when(max > px(1.), |bar| {
            bar.child(
                button("all-tabs")
                    .debug_selector(|| "all-tabs".into())
                    .ghost()
                    .small()
                    .label(format!("{count} tabs"))
                    .icon(icons::chevron_down())
                    .tooltip(format!("All {count} open tabs"))
                    .dropdown_menu(move |mut menu, _, cx| {
                        menu = crate::menu_state::track_menu(menu, cx).min_w(px(MENU_MIN_W));
                        for (group, list) in groups.clone() {
                            menu = menu.label(group);
                            for (ix, label, active) in list {
                                let ws = ws.clone();
                                menu =
                                    menu.item(PopupMenuItem::new(label).checked(active).on_click(
                                        move |_, window, cx| {
                                            let _ = ws.update(cx, |this, cx| {
                                                this.activate_tab(ix, window, cx)
                                            });
                                        },
                                    ));
                            }
                        }
                        menu
                    }),
            )
        });
        let ws = cx.entity().downgrade();
        let new_tab = div().flex().items_center().pl_1().border_b_1().border_color(colors::border()).child(
            button("new-tab")
                .debug_selector(|| "new-tab".into())
                .ghost()
                .small()
                .icon(icons::plus())
                .tooltip("New tab")
                .dropdown_menu(move |menu, _, cx| {
                    let menu = crate::menu_state::track_menu(menu, cx).min_w(px(MENU_MIN_W));
                    let (a, b) = (ws.clone(), ws.clone());
                    menu.item(
                        PopupMenuItem::new("New SQL editor")
                            .icon(icons::in_menu(icons::sql_file()))
                            .action(Box::new(NewSqlEditor))
                            .on_click(move |_, window, cx| {
                                let _ = a.update(cx, |this, cx| {
                                    this.new_sql_editor(&NewSqlEditor, window, cx)
                                });
                            }),
                    )
                    .item(
                        PopupMenuItem::new("New terminal")
                            .icon(icons::in_menu(icons::terminal()))
                            .action(Box::new(NewTerminal))
                            .on_click(move |_, window, cx| {
                                let _ = b.update(cx, |this, cx| {
                                    this.new_terminal(&NewTerminal, window, cx)
                                });
                            }),
                    )
                }),
        );
        // "+" sits right after the last tab; the rest of the strip carries
        // the bottom hairline.
        let bar = bar.child(new_tab).child(
            div()
                .flex_1()
                .min_w(px(8.))
                .border_b_1()
                .border_color(colors::border()),
        );
        let sheet = colors::canvas();
        let fade = |left: bool| {
            let (from, to) = if left {
                (
                    linear_color_stop(sheet, 0.),
                    linear_color_stop(sheet.opacity(0.), 1.),
                )
            } else {
                (
                    linear_color_stop(sheet.opacity(0.), 0.),
                    linear_color_stop(sheet, 1.),
                )
            };
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .w(px(28.))
                .when(left, |d| d.left_0())
                .when(!left, |d| d.right_0())
                .bg(linear_gradient(90., from, to))
        };
        h_flex()
            .w_full()
            .h(px(34.))
            .flex_shrink_0()
            .bg(colors::canvas())
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(bar)
                    .child(check)
                    .when(more_left, |d| d.child(fade(true)))
                    .when(more_right, |d| d.child(fade(false))),
            )
            .child(tools)
    }

    // ---- tabs ---------------------------------------------------------------

    /// Every tab closed: say what to do next, with the shortcuts.
    fn render_no_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let m = mod_key();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .child(
                div()
                    .text_size(px(ts::BODY))
                    .text_color(colors::text_soft())
                    .child("No tabs open"),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        button("empty-new-sql")
                            .debug_selector(|| "empty-new-sql".into())
                            .small()
                            .primary()
                            .icon(icons::sql_file())
                            .label(format!("New SQL editor  {m}+T"))
                            .on_click(cx.listener(|this, _, w, cx| {
                                this.new_sql_editor(&NewSqlEditor, w, cx)
                            })),
                    )
                    .child(
                        button("empty-new-term")
                            .small()
                            .outline()
                            .icon(icons::terminal())
                            .label(format!("New terminal  {m}+Shift+`"))
                            .on_click(
                                cx.listener(|this, _, w, cx| {
                                    this.new_terminal(&NewTerminal, w, cx)
                                }),
                            ),
                    ),
            )
    }

    fn new_terminal(&mut self, _: &NewTerminal, window: &mut Window, cx: &mut Context<Self>) {
        let (program, args) = olv_term::default_shell();
        let title = std::path::Path::new(&program)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| program.clone());
        let mut opts = olv_term::SpawnOptions::new(program, args);
        opts.cwd = dirs_home();
        self.open_terminal(title, opts, window, cx);
    }

    /// Opens a terminal tab running `opts` and focuses it.
    pub fn open_terminal(
        &mut self,
        title: String,
        opts: olv_term::SpawnOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.new(|cx| TerminalView::new(title, opts, window, cx));
        cx.observe(&view, |_, _, cx| cx.notify()).detach();
        self.term_info.insert(
            view.entity_id(),
            TermInfo {
                origin: TermOrigin::Shell,
                pinned: false,
                tunnel: None,
            },
        );
        self.tabs.push(MainTab::Terminal(view));
        self.activate_tab(self.tabs.len() - 1, window, cx);
    }

    fn activate_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.tabs.len() {
            return;
        }
        // A tab in the other pane: that pane gets the keyboard, and the tab
        // in front here becomes this pane's front when the user comes back.
        self.settle_split();
        let (from, to) = (self.tab_id(self.active_tab), self.tab_id(ix));
        if let (Some(sp), Some(from), Some(to)) = (self.split.as_mut(), from, to) {
            let right = sp.right.contains(&to);
            if right != sp.focus_right {
                sp.other = from;
                sp.focus_right = right;
            }
        }
        self.active_tab = ix;
        match &self.tabs[ix] {
            MainTab::Query(id) => {
                let id = *id;
                self.switch_doc(id, window, cx);
                self.doc.editor.update(cx, |e, cx| e.focus(window, cx));
            }
            MainTab::Terminal(t) => {
                let handle = t.read(cx).focus_handle(cx);
                handle.focus(window, cx);
            }
            MainTab::Macro(m) => {
                let editor = m.read(cx).editor.clone();
                editor.update(cx, |e, cx| e.focus(window, cx));
            }
            MainTab::Details(v) => {
                let handle = v.read(cx).focus_handle(cx);
                handle.focus(window, cx);
            }
        }
        cx.notify();
    }

    fn close_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let closed = match self.tabs.get(ix) {
            None => return,
            Some(MainTab::Details(v)) => {
                let n = v.read(cx).unapplied();
                if n > 0 {
                    let title = v.read(cx).title();
                    self.activate_tab(ix, window, cx);
                    let s = if n == 1 { "change" } else { "changes" };
                    self.note(format!("{title} stays open. Apply or discard its {n} structure {s} first."), window, cx);
                    return;
                }
                None
            }
            Some(MainTab::Macro(m)) => {
                let m = m.clone();
                if m.read(cx).running() {
                    let name = m.read(cx).name.clone();
                    self.activate_tab(ix, window, cx);
                    return self.say_in_messages(
                        Level::Warning,
                        format!(
                            "{name} stays open while it runs. Stop it first ({}+.).",
                            mod_key()
                        ),
                        cx,
                    );
                }
                // Edits are kept: closing saves the file.
                if m.read(cx).dirty(cx) && !m.update(cx, |m, cx| m.save(cx)) {
                    self.activate_tab(ix, window, cx);
                    return;
                }
                None
            }
            Some(MainTab::Terminal(t)) => {
                let title = t.read(cx).title.clone();
                self.term_info
                    .remove(&t.entity_id())
                    .map(|info| (info.origin, title))
            }
            Some(MainTab::Query(id)) => {
                let id = *id;
                let d = self.doc_ref(id).expect("every SQL tab has a Doc");
                // Work in flight must be finished on purpose, not by a stray click.
                let unsaved = d.table.read(cx).delegate().edit.as_ref().is_some_and(|e| !e.is_clean());
                let why = if unsaved {
                    Some("Save or discard its grid changes first.")
                } else if d.tx_open {
                    Some("Commit or roll back its transaction first.")
                } else if matches!(d.run, RunState::Running { .. }) {
                    Some("Stop its running query first.")
                } else {
                    None
                };
                if let Some(why) = why {
                    let title = d.title.clone();
                    self.activate_tab(ix, window, cx);
                    self.info(Level::Warning, format!("{title} stays open. {why}"));
                    self.doc.output_tab = OutputTab::Messages;
                    cx.notify();
                    return;
                }
                let origin = TermOrigin::Query {
                    connection: d.active.or(d.want),
                    text: d.editor.read(cx).value().to_string(),
                };
                let title = d.title.clone();
                self.doc_pinned.remove(&id);
                if self.doc.id() == id {
                    // The front Doc leaves: another SQL tab (or a blank one,
                    // kept off the tab bar) takes its place.
                    let next = match self.parked.pop() {
                        Some(d) => d,
                        None => {
                            let n = self.next_query;
                            self.next_query += 1;
                            Self::new_doc(format!("Query {n}"), "", window, cx)
                        }
                    };
                    self.doc = next;
                } else {
                    self.parked.retain(|d| d.id() != id);
                }
                Some((origin, title))
            }
        };
        if let Some(closed) = closed {
            self.closed_tabs.push(closed);
            if self.closed_tabs.len() > CLOSED_TABS {
                self.closed_tabs.remove(0);
            }
        }
        // Split: the next front tab comes from the same pane; a pane that
        // empties hands the keyboard to the other one.
        let split_front = self.split.as_ref().map(|sp| {
            if ix != self.active_tab {
                return self.tab_id(self.active_tab);
            }
            let key = self.tab_id(ix);
            let right = key.is_some_and(|k| sp.right.contains(&k));
            let same = |i: usize| {
                i != ix && self.tab_id(i).is_some_and(|k| sp.right.contains(&k) == right)
            };
            (0..ix)
                .rev()
                .find(|&i| same(i))
                .or_else(|| (ix + 1..self.tabs.len()).find(|&i| same(i)))
                .and_then(|i| self.tab_id(i))
                .or(Some(sp.other))
        });
        self.tabs.remove(ix);
        if let Some(front) = split_front.flatten().and_then(|k| self.tab_index(k)) {
            self.active_tab = front;
            self.settle_split();
            self.activate_tab(front, window, cx);
            self.save_session_soon(window, cx);
            return;
        }
        if self.tabs.is_empty() {
            self.active_tab = 0;
            self.save_session_soon(window, cx);
            cx.notify();
            return;
        }
        let next = if self.active_tab >= ix {
            self.active_tab.saturating_sub(1)
        } else {
            self.active_tab
        };
        self.activate_tab(next.min(self.tabs.len() - 1), window, cx);
        self.save_session_soon(window, cx);
    }

    /// Brings SQL tab `id` to the front. The one it replaces waits in
    /// `parked` (or goes, if it had no tab).
    fn switch_doc(&mut self, id: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        if self.doc.id() == id {
            return;
        }
        let Some(ix) = self.parked.iter().position(|d| d.id() == id) else {
            return;
        };
        let next = self.parked.remove(ix);
        let prev = std::mem::replace(&mut self.doc, next);
        if self
            .tabs
            .iter()
            .any(|t| matches!(t, MainTab::Query(i) if *i == prev.id()))
        {
            self.parked.push(prev);
        }
        if let Some(c) = self.doc.want.take() {
            if self.store.get(c).is_some() {
                self.connect(c, window, cx);
            }
        }
        self.refresh_target(cx);
        cx.notify();
    }

    /// A new SQL tab, in front, on `connection` (if any).
    fn open_query_tab(
        &mut self,
        connection: Option<Uuid>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let n = self.next_query;
        self.next_query += 1;
        let doc = Self::new_doc(format!("Query {n}"), text, window, cx);
        let id = doc.id();
        let prev = std::mem::replace(&mut self.doc, doc);
        if self
            .tabs
            .iter()
            .any(|t| matches!(t, MainTab::Query(i) if *i == prev.id()))
        {
            self.parked.push(prev);
        }
        // Next to the tab the user is on, like a browser.
        let at = (self.active_tab + 1).min(self.tabs.len());
        self.tabs.insert(at, MainTab::Query(id));
        self.active_tab = at;
        if let Some(c) = connection.filter(|c| self.store.get(*c).is_some()) {
            self.connect(c, window, cx);
        }
        self.doc.editor.update(cx, |e, cx| e.focus(window, cx));
        self.save_session_soon(window, cx);
        cx.notify();
    }

    /// Ctrl+T / "+" > New SQL editor: a blank tab on the same connection as
    /// the SQL tab in front.
    fn new_sql_editor(&mut self, _: &NewSqlEditor, window: &mut Window, cx: &mut Context<Self>) {
        let on = self
            .doc
            .active
            .or(self.doc.want)
            .filter(|id| self.is_database(*id));
        // A blank front Doc with no tab (all tabs were closed) is reused.
        let shown = self
            .tabs
            .iter()
            .any(|t| matches!(t, MainTab::Query(i) if *i == self.doc.id()));
        if !shown && self.doc.is_blank(cx) {
            let id = self.doc.id();
            let at = (self.active_tab + 1).min(self.tabs.len());
            self.tabs.insert(at, MainTab::Query(id));
            self.activate_tab(at, window, cx);
            return;
        }
        self.open_query_tab(on, "", window, cx);
    }

    /// A saved connection a SQL tab can use (not an SSH host).
    fn is_database(&self, id: Uuid) -> bool {
        self.store.get(id).is_some_and(|c| c.engine != Engine::Ssh)
    }

    fn tab_id(&self, ix: usize) -> Option<EntityId> {
        match self.tabs.get(ix)? {
            MainTab::Terminal(t) => Some(t.entity_id()),
            MainTab::Query(id) => Some(*id),
            MainTab::Macro(m) => Some(m.entity_id()),
            MainTab::Details(v) => Some(v.entity_id()),
        }
    }

    fn tab_index(&self, id: EntityId) -> Option<usize> {
        (0..self.tabs.len()).find(|&ix| self.tab_id(ix) == Some(id))
    }

    pub(crate) fn is_pinned(&self, ix: usize) -> bool {
        self.tab_id(ix).is_some_and(|id| {
            self.doc_pinned.contains(&id) || self.term_info.get(&id).is_some_and(|i| i.pinned)
        })
    }

    /// Pinned tabs sit together at the start, in pin order.
    pub(crate) fn toggle_pin(&mut self, id: EntityId, cx: &mut Context<Self>) {
        let Some(ix) = self.tab_index(id) else { return };
        let active = self.tab_id(self.active_tab);
        if let Some(info) = self.term_info.get_mut(&id) {
            info.pinned = !info.pinned;
        } else if !self.doc_pinned.remove(&id) {
            self.doc_pinned.insert(id);
        }
        // Pinning joins the end of the pinned group; unpinning makes it the
        // first unpinned tab.
        let tab = self.tabs.remove(ix);
        let others_pinned = (0..self.tabs.len()).filter(|&i| self.is_pinned(i)).count();
        self.tabs.insert(others_pinned, tab);
        self.active_tab = match active {
            Some(a) => self.tab_index(a).unwrap_or(0),
            None => 0,
        };
        cx.notify();
    }

    fn close_by_ids(&mut self, ids: Vec<EntityId>, window: &mut Window, cx: &mut Context<Self>) {
        for id in ids {
            if let Some(ix) = self.tab_index(id) {
                self.close_tab(ix, window, cx);
            }
        }
    }

    /// Closes every unpinned terminal but this one.
    pub(crate) fn close_other_tabs(
        &mut self,
        keep: Option<EntityId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ids = (0..self.tabs.len())
            .filter(|&i| !self.is_pinned(i))
            .filter_map(|i| self.tab_id(i))
            .filter(|id| Some(*id) != keep)
            .collect();
        self.close_by_ids(ids, window, cx);
        if let Some(ix) = keep.and_then(|k| self.tab_index(k)) {
            self.activate_tab(ix, window, cx);
        }
    }

    /// Closes the unpinned terminals right of this tab.
    pub(crate) fn close_tabs_to_right(
        &mut self,
        of: Option<EntityId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let from = of.and_then(|id| self.tab_index(id)).unwrap_or(0);
        let ids = (from + 1..self.tabs.len())
            .filter(|&i| !self.is_pinned(i))
            .filter_map(|i| self.tab_id(i))
            .collect();
        self.close_by_ids(ids, window, cx);
    }

    /// Opens the last closed tab again: a terminal the way it was opened, a
    /// SQL tab with its text and connection.
    pub(crate) fn reopen_closed_tab(
        &mut self,
        _: &ReopenClosedTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((origin, title)) = self.closed_tabs.pop() else {
            self.info(Level::Info, "No closed tabs to reopen.");
            cx.notify();
            return;
        };
        match origin {
            TermOrigin::Query { connection, text } => {
                self.open_query_tab(connection, &text, window, cx);
                self.doc.title = title;
            }
            TermOrigin::Shell => self.new_terminal(&NewTerminal, window, cx),
            TermOrigin::Cli(id) | TermOrigin::Ssh(id) if self.store.get(id).is_none() => {
                self.info(
                    Level::Warning,
                    format!("Cannot reopen \"{title}\": its connection was deleted."),
                );
                cx.notify();
            }
            TermOrigin::Cli(id) => self.open_cli_for(id, window, cx),
            TermOrigin::Ssh(id) => self.open_ssh_terminal(id, window, cx),
        }
    }

    // ---- connection actions (menu and shortcuts) --------------------------

    /// A click in the tree: databases connect, SSH hosts open a shell tab.
    ///
    /// For a database: go to a SQL tab already on it; else use the tab in
    /// front if it is blank; else open a new tab. Never re-points a tab that
    /// holds someone's SQL.
    fn open_connection(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        self.picked(window, cx);
        match self.store.get(id).map(|c| c.engine) {
            Some(Engine::Ssh) => self.open_ssh_terminal(id, window, cx),
            Some(_) => {
                if self.doc.active == Some(id) && self.front_is_query() {
                    if !matches!(
                        self.doc.conn,
                        ConnState::Connected { .. } | ConnState::Connecting
                    ) {
                        self.connect(id, window, cx);
                    }
                    return;
                }
                let on_it = self.tabs.iter().position(|t| {
                    matches!(t, MainTab::Query(d)
                        if self.doc_ref(*d).is_some_and(|d| d.active.or(d.want) == Some(id)))
                });
                if let Some(ix) = on_it {
                    self.activate_tab(ix, window, cx);
                } else if self.front_is_query() && self.doc.is_blank(cx) {
                    self.connect(id, window, cx);
                } else {
                    self.open_query_tab(Some(id), "", window, cx);
                }
            }
            None => {}
        }
    }

    /// The tab in front is a SQL tab (not a terminal, not "no tabs").
    fn front_is_query(&self) -> bool {
        matches!(self.tabs.get(self.active_tab), Some(MainTab::Query(_)))
    }

    fn front_is_terminal(&self) -> bool {
        matches!(self.tabs.get(self.active_tab), Some(MainTab::Terminal(_)))
    }

    /// The results panel's height for this window: the saved height, but
    /// never so tall that the editor is crushed or the panel's footer
    /// falls off the bottom. The saved height is kept for a taller window.
    fn output_fit(&self, window: &Window) -> f32 {
        // Title bar, tab bar, toolbar, the editor's least and its status
        // line, the window's status bar.
        const ABOVE_AND_BELOW: f32 = 36. + 40. + 40. + 120. + 26. + 36.;
        let room = f32::from(window.viewport_size().height) - ABOVE_AND_BELOW;
        self.output_height.min(room.max(120.))
    }

    /// Whether the results panel is drawn for the tab in front.
    pub(crate) fn output_shown(&self) -> bool {
        // A macro tab's run log uses the same panel as Results.
        if matches!(self.tabs.get(self.active_tab), Some(MainTab::Macro(_))) {
            return self.show_output;
        }
        // A Details tab is the whole pane.
        if matches!(self.tabs.get(self.active_tab), Some(MainTab::Details(_))) {
            return false;
        }
        if self.front_is_terminal() {
            self.term_output
        } else {
            self.show_output
        }
    }

    /// Opens a shell on a saved SSH host in a new terminal tab. Prompts
    /// (host key, password) happen inside the tab.
    pub fn open_ssh_terminal(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let Some(config) = self.store.get(id).cloned() else {
            return;
        };
        // The hosts it is reached through, signed in to in the same tab.
        let jumps = match olv_core::ssh_route(self.store.all(), &config) {
            Ok(r) => r,
            Err(why) => return self.say_in_messages(Level::Error, why, cx),
        };
        let (cols, rows) = (120, 32);
        let (terminal, feed, input) = olv_term::Terminal::remote(cols, rows);
        let title = format!("{} · ssh", config.name);
        let view = cx.new(|cx| TerminalView::from_terminal(title, Ok(terminal), window, cx));
        cx.observe(&view, |_, _, cx| cx.notify()).detach();
        self.term_info.insert(
            view.entity_id(),
            TermInfo {
                origin: TermOrigin::Ssh(id),
                pinned: false,
                tunnel: None,
            },
        );
        self.tabs.push(MainTab::Terminal(view));
        let n = self.tabs.len() - 1;
        self.activate_tab(n, window, cx);
        let _ = io::spawn(crate::ssh::run_terminal(
            config,
            jumps,
            self.secrets.clone(),
            self.ssh_pool.clone(),
            self.known_hosts.clone(),
            feed,
            input,
            cols,
            rows,
        ));
    }

    /// Opens the connection's own CLI (psql, sqlite3, or a shell for SSH
    /// hosts) in a terminal tab.
    fn open_cli_for(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let Some(config) = self.store.get(id).cloned() else {
            return;
        };
        if config.engine == Engine::Ssh {
            return self.open_ssh_terminal(id, window, cx);
        }
        let password = self.secrets.get(id).ok().flatten();
        // Checked first, so a missing psql is said at once, not after the
        // tunnel is up.
        let find = self.find_cli;
        let direct = match cli::command_for(&config, password.as_deref(), find) {
            Ok(cmd) => cmd,
            Err(e) => return self.say_in_messages(Level::Warning, e.to_string(), cx),
        };
        // A file database has no host to tunnel to.
        let route = match config.engine {
            Engine::Sqlite => Ok(Vec::new()),
            _ => olv_core::ssh_route(self.store.all(), &config),
        };
        let route = match route {
            Ok(r) if r.is_empty() => return self.open_cli_tab(id, direct, None, window, cx),
            Ok(r) => r,
            Err(why) => return self.say_in_messages(Level::Error, why, cx),
        };
        let host = route.last().cloned().expect("not empty");
        self.info(
            Level::Info,
            format!("{}: opening the SSH tunnel via {}…", config.name, host.name),
        );
        cx.notify();
        let (secrets, pool, known_hosts) = (
            self.secrets.clone(),
            self.ssh_pool.clone(),
            self.known_hosts.clone(),
        );
        let pending = io::spawn(async move {
            let (target, tunnel) =
                open_target(&config, &route, &*secrets, &pool, &known_hosts).await?;
            let cmd = cli::command_for(&target, password.as_deref(), find)
                .map_err(|e| DriverError::connect(e.to_string()))?;
            let route = format!(
                "{}: {} runs through SSH host {} (local port {}).",
                config.name,
                cli::client_name(config.engine).unwrap_or("the shell"),
                host.name,
                target.port.unwrap_or_default()
            );
            Ok::<_, DriverError>((cmd, tunnel.map(|t| t.forward), route))
        });
        cx.spawn_in(window, async move |this, cx| {
            let executor = cx.background_executor().clone();
            let result = pending.wait(&executor).await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(Ok((cmd, tunnel, route))) => {
                    this.info(Level::Info, route);
                    this.open_cli_tab(id, cmd, tunnel, window, cx);
                }
                Ok(Err(e)) => this.say_in_messages(Level::Error, e.to_string(), cx),
                Err(e) => this.say_in_messages(Level::Error, e.to_string(), cx),
            });
        })
        .detach();
    }

    fn open_cli_tab(
        &mut self,
        id: Uuid,
        (title, opts): (String, olv_term::SpawnOptions),
        tunnel: Option<Arc<olv_ssh::LocalForward>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_terminal(title, opts, window, cx);
        if let Some(MainTab::Terminal(t)) = self.tabs.last() {
            t.clone().update(cx, |t, _| t.keep_title = true);
            if let Some(info) = self.term_info.get_mut(&t.entity_id()) {
                info.origin = TermOrigin::Cli(id);
                info.tunnel = tunnel;
            }
        }
    }

    fn say_in_messages(&mut self, level: Level, text: String, cx: &mut Context<Self>) {
        self.info(level, text);
        self.doc.output_tab = OutputTab::Messages;
        self.show_output = true;
        // Said from over a terminal, it must still be seen.
        self.term_output |= self.front_is_terminal();
        cx.notify();
    }

    /// "Open SQL editor" on a connection: always a new tab, on it.
    fn open_sql_for(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        self.open_query_tab(Some(id), "", window, cx);
    }

    fn reconnect_id(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        if self.disconnect_id(id, cx) {
            self.connect(id, window, cx);
        }
    }

    /// Closes the session. Refuses while a transaction is open.
    /// Closes every SQL tab's session on this connection. Refuses (and says
    /// which tab) while any of them has a transaction open.
    fn disconnect_id(&mut self, id: Uuid, cx: &mut Context<Self>) -> bool {
        let docs: Vec<EntityId> = std::iter::once(&self.doc)
            .chain(&self.parked)
            .filter(|d| d.active == Some(id))
            .map(|d| d.id())
            .collect();
        if let Some(busy) = docs
            .iter()
            .filter_map(|d| self.doc_ref(*d))
            .find(|d| d.tx_open)
        {
            let title = busy.title.clone();
            self.info(
                Level::Warning,
                format!(
                    "Commit or roll back the open transaction in {title} before disconnecting."
                ),
            );
            self.doc.output_tab = OutputTab::Messages;
            cx.notify();
            return false;
        }
        for d in docs {
            self.in_doc(d, |this| {
                this.doc.conn = ConnState::Disconnected;
                this.doc.tables.clear();
                this.doc.expanded.clear();
                this.doc.open_tables.clear();
                this.doc.selected_table = None;
                *this.doc.schema.borrow_mut() = Default::default();
            });
        }
        cx.notify();
        true
    }

    fn copy_url_for(&mut self, id: Uuid, cx: &mut Context<Self>) {
        let Some(config) = self.store.get(id) else {
            return;
        };
        let url = cli::connection_url(config);
        cx.write_to_clipboard(ClipboardItem::new_string(url.clone()));
        self.info(Level::Info, format!("Copied {url}"));
        cx.notify();
    }

    fn open_in_terminal(
        &mut self,
        _: &OpenInTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = self.doc.active {
            self.open_cli_for(id, window, cx);
        }
    }

    fn reconnect(&mut self, _: &Reconnect, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.doc.active {
            self.reconnect_id(id, window, cx);
        }
    }

    fn disconnect(&mut self, _: &Disconnect, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.doc.active {
            self.disconnect_id(id, cx);
        }
    }

    fn copy_connection_url(
        &mut self,
        _: &CopyConnectionUrl,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = self.doc.active {
            self.copy_url_for(id, cx);
        }
    }

    /// The palette's "Edit connection": the active one.
    fn edit_active_connection(
        &mut self,
        _: &EditConnection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = self.doc.active {
            self.edit_connection(id, window, cx);
        }
    }

    fn close_active_tab(&mut self, _: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        self.close_tab(self.active_tab, window, cx);
    }

    fn next_tab(&mut self, _: &NextTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.is_empty() {
            return;
        }
        let next = (self.active_tab + 1) % self.tabs.len();
        self.activate_tab(next, window, cx);
    }

    fn render_danger(&self, p: &PendingDanger, cx: &mut Context<Self>) -> impl IntoElement {
        let name = self
            .active_config()
            .map(|c| c.name.clone())
            .unwrap_or_default();
        let typed_ok = match &p.confirm {
            Some(input) => input.read(cx).value().trim() == name,
            None => true,
        };
        let m = mod_key();
        let can_preview = p
            .statements
            .iter()
            .any(|s| olv_sql::preview_select(s).is_ok());
        v_flex()
            .key_context("DangerGuard")
            .track_focus(&p.focus)
            .on_action(cx.listener(Self::confirm_danger))
            .on_action(cx.listener(Self::cancel_danger))
            .on_action(cx.listener(Self::preview_affected_rows))
            .on_action(cx.listener(Self::format_sql))
            .on_action(cx.listener(Self::explain))
            .on_action(cx.listener(Self::split_right))
            .on_action(cx.listener(|this, _: &SaveGridEdits, w, cx| {
                if this.pending_edits(cx) > 0 {
                    this.save_edits(w, cx)
                }
            }))
            .on_action(cx.listener(Self::focus_side_find))
            .m_2()
            .p_3()
            .gap_2()
            .rounded(px(8.))
            .bg(colors::error_soft())
            .border_1()
            .border_color(colors::error())
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_color(colors::error_text())
                            .child(icons::warning()),
                    )
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(p.message.clone()),
                    ),
            )
            .child(
                div()
                    .font_family(crate::fonts::mono())
                    .text_size(px(ts::MONO))
                    .text_color(colors::text_soft())
                    .children(
                        p.statements
                            .iter()
                            .take(3)
                            .map(|s| div().truncate().child(s.clone())),
                    )
                    // A long script: say how much more would run.
                    .when(p.statements.len() > 3, |d| {
                        let more = p.statements.len() - 3;
                        d.child(
                            div()
                                .debug_selector(|| "danger-more".into())
                                .font_family(crate::fonts::UI)
                                .text_color(colors::text_muted())
                                .child(format!(
                                    "and {} more statement{}",
                                    fmt_count(more as u64),
                                    if more == 1 { "" } else { "s" }
                                )),
                        )
                    }),
            )
            .when_some(p.confirm.as_ref(), |d, input| {
                d.child(div().w(px(320.)).child(Input::new(input).small()))
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        button("danger-cancel")
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.doc.pending = None;
                                cx.notify();
                            })),
                    )
                    .when(can_preview, |d| {
                        d.child(
                            button("danger-preview")
                                .debug_selector(|| "danger-preview".into())
                                .small()
                                .outline()
                                .icon(icons::view())
                                .label("Preview rows")
                                .tooltip("Show the rows it would touch, without changing them (Alt+Enter)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.preview_affected_rows(&PreviewAffectedRows, window, cx)
                                })),
                        )
                    })
                    .child(
                        button("danger-run")
                            .danger()
                            .small()
                            .label("Run anyway")
                            .off(!typed_ok)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm_danger(&ConfirmDanger, window, cx)
                            })),
                    )
                    .child(small_text(match (p.confirm.is_some(), can_preview) {
                        (true, true) => "Nothing has run yet. Alt+Enter shows the rows. Type the \
                                         name, then Enter runs it. Esc cancels."
                            .to_string(),
                        (true, false) => {
                            "Nothing has run yet. Type the name, then Enter runs it. Esc cancels."
                                .to_string()
                        }
                        (false, true) => format!(
                            "Nothing has run yet. Alt+Enter shows the rows, Enter runs it, \
                             Esc cancels ({m}+. too)."
                        ),
                        (false, false) => {
                            format!("Nothing has run yet. Enter runs it, Esc cancels ({m}+. too).")
                        }
                    })),
            )
    }

    /// Where the caret is and what Run will do, for the status bar.
    fn editor_position(&self, cx: &App) -> (String, String) {
        let (line, col, selected) = self.doc.caret;
        let text = self.doc.editor.read(cx).value().to_string();
        let total = olv_sql::split(&text).len();
        let target = match self.doc.target {
            Some((RunTarget::Selection, _)) => format!(
                "{} selected · Run runs the selection",
                fmt_count(selected as u64)
            ),
            Some((RunTarget::Statement, ref r)) => {
                let n = olv_sql::split(&text)
                    .iter()
                    .position(|s| s.range == *r)
                    .map_or(1, |i| i + 1);
                format!("Statement {n} of {total}")
            }
            None => "Nothing to run here".into(),
        };
        (format!("Ln {line}, Col {col}"), target)
    }

    fn render_output(&self, cx: &mut Context<Self>) -> AnyElement {
        // A macro tab: its run log, in this same panel.
        if let Some(MainTab::Macro(m)) = self.tabs.get(self.active_tab) {
            let m = m.clone();
            let log = m.update(cx, |m, cx| m.render_log(cx));
            return v_flex()
                .size_full()
                .bg(colors::bg_base())
                .child(log)
                .into_any_element();
        }
        // Built first: the tab closures below hold `cx`.
        let result_tabs = self.render_result_tabs(cx);
        let value_panel = self
            .doc
            .value_panel
            .as_ref()
            .map(|p| self.render_value_panel(p, cx).into_any_element());
        let has_rows = !self.doc.table.read(cx).delegate().result.rows.is_empty();
        let ws = cx.entity().downgrade();
        // Export saves what is loaded. Only when that is part of the result
        // does a second group offer every row, by running the query again.
        let loaded = self.doc.table.read(cx).delegate().result.rows.len() as u64;
        let partial = self.result_is_partial();
        let export_btn = (has_rows && self.doc.output_tab == OutputTab::Results).then(|| {
            button("export-menu")
                .debug_selector(|| "export-menu".into())
                .ghost()
                .small()
                .icon(icons::export())
                .label("Export")
                .tooltip(format!("Save the {} loaded to a file", rows_word(loaded)))
                .dropdown_menu(move |mut menu, window, cx| {
                    menu = crate::menu_state::track_menu(menu, cx).min_w(px(MENU_MIN_W + 40.));
                    let group = |menu: PopupMenu, scope: ExportScope, ws: WeakEntity<Workspace>| {
                        let mut menu = menu;
                        for (label, kind) in ExportKind::ALL {
                            let ws = ws.clone();
                            menu = menu.item(PopupMenuItem::new(label).on_click(
                                move |_, window, cx| {
                                    let _ = ws.update(cx, |this, cx| {
                                        this.export_results(kind, scope, window, cx)
                                    });
                                },
                            ));
                        }
                        menu
                    };
                    menu = menu.label(format!("The {} loaded", rows_word(loaded)));
                    menu = group(menu, ExportScope::Loaded, ws.clone());
                    if partial {
                        // Six more formats would make a menu taller than the
                        // results: every row is one step further in.
                        let ws = ws.clone();
                        menu = menu.separator().submenu(
                            "All rows: runs the query again",
                            window,
                            cx,
                            move |sub, _, _| group(sub, ExportScope::Rerun, ws.clone()),
                        );
                    }
                    menu
                })
        });
        let value_btn = (has_rows && self.doc.output_tab == OutputTab::Results).then(|| {
            button("show-value")
                .debug_selector(|| "show-value".into())
                .small()
                .icon(icons::value())
                .label("Value")
                .when(self.doc.value_panel.is_some(), |b| b.primary())
                .when(self.doc.value_panel.is_none(), |b| b.ghost())
                .tooltip(
                    "Show the selected cell in full: text, JSON or hex (or double-click a cell)",
                )
                .on_click(cx.listener(|this, _, w, cx| this.show_value(&ShowValue, w, cx)))
        });
        let filter_btn = (has_rows && self.doc.output_tab == OutputTab::Results).then(|| {
            button("filter-results")
                .debug_selector(|| "filter-results".into())
                .small()
                .icon(icons::filter())
                .label("Filter")
                .when(self.doc.filter_bar.is_some(), |b| b.primary())
                .when(self.doc.filter_bar.is_none(), |b| b.ghost())
                .tooltip(format!(
                    "Show only the loaded rows that match ({}+F in the grid)",
                    mod_key()
                ))
                .on_click(cx.listener(|this, _, w, cx| {
                    if this.doc.filter_bar.is_some() {
                        this.close_filter(w, cx)
                    } else {
                        this.filter_results(&FilterResults, w, cx)
                    }
                }))
        });
        let filter_bar = self
            .doc
            .filter_bar
            .as_ref()
            .map(|b| self.render_filter_bar(b, cx));
        // A preview reads rows; it changed nothing. Say so beside the count.
        let preview_chip = (self.doc.output_tab == OutputTab::Results
            && self.doc.preview_sql.is_some()
            && self.doc.preview_sql == self.doc.result_sql)
            .then(|| {
                h_flex()
                    .id("preview-chip")
                    .debug_selector(|| "preview-chip".into())
                    .ml_2()
                    .px_2()
                    .h(px(22.))
                    .gap_1()
                    .rounded(px(4.))
                    .bg(colors::accent_soft())
                    .text_color(colors::text())
                    .text_size(px(ts::SMALL))
                    .child(div().text_color(colors::accent()).child(icons::view()))
                    .child("Preview: nothing changed")
                    .tooltip(|w, cx| {
                        crate::menu_state::Tip::new(
                            "These are the rows the UPDATE or DELETE would touch. It has not run.",
                        )
                        .build(w, cx)
                    })
            });
        let rows = self.doc.table.read(cx).delegate().result.rows.len();
        let results_count = match &self.doc.run {
            RunState::Done(_) | RunState::Running { .. } | RunState::Failed(_) if rows > 0 => {
                Some(fmt_count(rows as u64))
            }
            _ => None,
        };
        let tab = |id: &'static str, label: &'static str, count: Option<String>, t: OutputTab| {
            let active = self.doc.output_tab == t;
            // Words, not boxes: the active one is bright with a short accent line.
            h_flex()
                .id(id)
                .relative()
                .h_full()
                .px_2()
                .gap_2()
                .cursor_pointer()
                .text_size(px(ts::BODY))
                .when(active, |d| {
                    d.font_weight(FontWeight::MEDIUM).child(
                        div()
                            .absolute()
                            .bottom_0()
                            .left_2()
                            .right_2()
                            .h(px(2.))
                            .rounded_full()
                            .bg(colors::accent()),
                    )
                })
                .when(!active, |d| {
                    d.text_color(colors::text_muted())
                        .hover(|d| d.text_color(colors::text_soft()))
                })
                .child(label)
                .children(count.map(|n| {
                    div()
                        .text_size(px(ts::SMALL))
                        .font_weight(FontWeight(crate::fonts::UI_WEIGHT))
                        .text_color(if t == OutputTab::Messages {
                            colors::error_text()
                        } else {
                            colors::text_muted()
                        })
                        .child(n)
                }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.doc.output_tab = t;
                    cx.notify();
                }))
        };
        let errors = self
            .doc
            .messages
            .iter()
            .filter(|m| m.level == Level::Error)
            .count();
        let msg_count = (errors > 0).then(|| errors.to_string());

        let body: AnyElement = match self.doc.output_tab {
            OutputTab::Results => match &self.doc.run {
                RunState::Failed(e)
                    if self.doc.table.read(cx).delegate().result.columns.is_empty() =>
                {
                    let stopped = e.kind == ErrorKind::Cancelled;
                    v_flex()
                        .p_3()
                        .gap_1()
                        .child(if stopped {
                            // Stopped on purpose (Cancel, or the server's time
                            // limit): amber, like the footer, not a red failure.
                            h_flex()
                                .gap_2()
                                .text_color(colors::warn())
                                .child(icons::stopped())
                                .child("Stopped")
                                .debug_selector(|| "run-stopped".into())
                        } else {
                            h_flex()
                                .gap_2()
                                .text_color(colors::error_text())
                                .child(icons::error())
                                .debug_selector(|| "run-failed".into())
                                .child(match &e.code {
                                    // The words say what happened; the code is for searching.
                                    Some(code) => format!("Query failed · {code}"),
                                    None => "Query failed".into(),
                                })
                        })
                        .child(div().text_size(px(ts::BODY)).child(e.message.clone()))
                        .when_some(e.detail.clone(), |d, x| d.child(small_text(x)))
                        .when_some(e.hint.clone(), |d, x| {
                            d.child(small_text(format!("Hint: {x}")))
                        })
                        // The connection dropped: say so plainly and offer the rerun.
                        .when_some(self.doc.lost_run.as_ref(), |d, lost| {
                            let ready = matches!(self.doc.conn, ConnState::Connected { .. });
                            let n = lost.len();
                            d.child(
                                h_flex()
                                    .pt_1()
                                    .gap_2()
                                    .child(small_text(if ready {
                                        "Reconnected. Nothing was run again yet."
                                    } else {
                                        "Reconnecting…"
                                    }))
                                    .child(
                                        button("run-again")
                                            .debug_selector(|| "run-again".into())
                                            .small()
                                            .primary()
                                            .icon(icons::reconnect())
                                            .label(if n == 1 {
                                                "Run again".to_string()
                                            } else {
                                                format!("Run the {n} statements again")
                                            })
                                            .off(!ready)
                                            .on_click(
                                                cx.listener(|this, _, w, cx| this.run_again(w, cx)),
                                            ),
                                    ),
                            )
                        })
                        // The transaction is broken: say why and offer the way out.
                        .when(e.code.as_deref() == Some(plain_errors::BROKEN_TX), |d| {
                            d.child(
                                h_flex()
                                    .pt_1()
                                    .gap_2()
                                    .child(small_text(plain_errors::BROKEN_TX_PLAIN))
                                    .child(
                                        button("broken-tx-rollback")
                                            .debug_selector(|| "broken-tx-rollback".into())
                                            .small()
                                            .primary()
                                            .label("Roll back")
                                            .tooltip(format!(
                                                "Undo the open transaction ({}+Alt+Backspace)",
                                                mod_key()
                                            ))
                                            .on_click(cx.listener(|this, _, w, cx| {
                                                this.finish_transaction(false, w, cx)
                                            })),
                                    ),
                            )
                        })
                        // A failure inside an open transaction undid only itself.
                        .when(
                            !stopped
                                && self.doc.tx_open
                                && e.code.as_deref() != Some(plain_errors::BROKEN_TX),
                            |d| {
                                let n = self.doc.tx_statements;
                                d.child(div().debug_selector(|| "tx-kept".into()).child(small_text(format!(
                                    "This statement changed nothing. Your {n} earlier change{} still wait{} for Commit.",
                                    if n == 1 { "" } else { "s" },
                                    if n == 1 { "s" } else { "" }
                                ))))
                            },
                        )
                        // The user wants to fix it: take them to the spot.
                        .when_some(self.doc.error_at, |d, at| {
                            let text = self.doc.editor.read(cx).value().to_string();
                            let before = &text[..at.min(text.len())];
                            let line = before.matches('\n').count() + 1;
                            let col = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
                            d.child(
                                h_flex().pt_1().child(
                                    button("go-to-error")
                                        .small()
                                        .icon(icons::locate())
                                        .label(format!("Go to error (line {line}, column {col})"))
                                        .on_click(cx.listener(move |this, _, w, cx| {
                                            this.jump_to(at, w, cx)
                                        })),
                                ),
                            )
                        })
                        .into_any_element()
                }
                RunState::Done(s)
                    if s.rows == 0
                        && self.doc.table.read(cx).delegate().result.columns.is_empty() =>
                {
                    div()
                        .p_3()
                        .text_size(px(ts::BODY))
                        .text_color(colors::ok_text())
                        .child(format!("Query OK · {}", summary_line(s)))
                        .into_any_element()
                }
                RunState::Idle if self.doc.table.read(cx).delegate().result.columns.is_empty() => {
                    div()
                        .p_3()
                        .child(small_text(format!(
                            "Run a query with {}+Enter. Results show up here as they stream in.",
                            mod_key()
                        )))
                        .into_any_element()
                }
                _ => v_flex()
                    .size_full()
                    .children(result_tabs)
                    .children(filter_bar)
                    .child(
                        h_flex()
                            .flex_1()
                            .min_h_0()
                            .child(
                                div().flex_1().min_w_0().h_full().child(
                                    // 26 px rows: about a third more rows
                                    // on screen than the kit's default.
                                    DataTable::new(&self.doc.table)
                                        .xsmall()
                                        .stripe(true)
                                        .bordered(false),
                                ),
                            )
                            .children(value_panel),
                    )
                    .into_any_element(),
            },
            OutputTab::Messages => v_flex()
                .id("messages")
                .p_2()
                .gap_1()
                .overflow_y_scrollbar()
                .text_size(px(ts::SMALL))
                .when(self.doc.messages.is_empty(), |d| {
                    d.child(
                        div()
                            .debug_selector(|| "messages-empty".into())
                            .text_color(colors::text_muted())
                            .child("No messages yet. Notices and warnings from the server show here."),
                    )
                })
                .children(self.doc.messages.iter().rev().map(|m| {
                    let color = match m.level {
                        Level::Info => colors::text_soft(),
                        Level::Warning => colors::warn(),
                        Level::Error => colors::error_text(),
                    };
                    div().text_color(color).child(m.text.clone())
                }))
                .into_any_element(),
            OutputTab::Log => v_flex()
                .id("log")
                .p_2()
                .gap_1()
                .overflow_y_scrollbar()
                .text_size(px(ts::SMALL))
                .when(self.doc.log.is_empty(), |d| {
                    d.child(
                        div()
                            .text_color(colors::text_muted())
                            .child("Nothing run in this tab yet. Each statement you run is listed here."),
                    )
                })
                .children(self.doc.log.iter().rev().map(|l| {
                    h_flex()
                        .gap_3()
                        .child(
                            div()
                                .w(px(14.))
                                .text_color(if l.ok {
                                    colors::ok_text()
                                } else {
                                    colors::error_text()
                                })
                                .child(if l.ok { "✓" } else { "✕" }),
                        )
                        .child(
                            div()
                                .w(px(120.))
                                .truncate()
                                .text_color(colors::text_muted())
                                .child(l.connection.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .truncate()
                                .font_family(crate::fonts::mono())
                                .child(l.sql.lines().next().unwrap_or_default().to_owned()),
                        )
                        .child(
                            div()
                                .text_color(colors::text_muted())
                                .child(l.detail.clone()),
                        )
                }))
                .into_any_element(),
        };

        let rows_shown = self.doc.table.read(cx).delegate().result.rows.len() as u64;
        let fetch_buttons = self.can_fetch_more(cx);
        // Icon + value pairs (design rules), not a dot-separated string.
        let footer: Vec<(Icon, String)> = match &self.doc.run {
            RunState::Running {
                started,
                cancelling,
            } => vec![
                (
                    icons::spinner(),
                    if *cancelling {
                        "Cancelling…"
                    } else {
                        "Running"
                    }
                    .into(),
                ),
                (icons::history(), took(started.elapsed())),
                (
                    icons::results(),
                    format!("{} so far", rows_word(rows_shown)),
                ),
            ],
            RunState::Done(s) => {
                let ms = took(s.elapsed);
                let mut pairs = match s.rows_affected {
                    Some(n) if s.rows == 0 => {
                        vec![(icons::commit(), format!("{} affected", rows_word(n)))]
                    }
                    _ => vec![(icons::results(), rows_word(s.rows))],
                };
                pairs.push((icons::history(), ms));
                let at_limit = rows_shown >= FETCH_LIMIT as u64;
                if s.stopped_early || (self.doc.more && at_limit) {
                    pairs.push((
                        icons::warning().text_color(colors::warn()),
                        format!("Stopped at {} rows", fmt_count(FETCH_LIMIT as u64)),
                    ));
                } else if self.doc.more && !fetch_buttons {
                    // Older result tab, or no connection: say so, nothing to click.
                    pairs.push((icons::more_rows(), "More rows to load".into()));
                }
                pairs
            }
            RunState::Failed(e) => {
                let mut pairs = if e.kind == ErrorKind::Cancelled {
                    // Stopped on purpose (by you or the server's time
                    // limit): amber stop sign, not the red of a failure.
                    vec![(
                        icons::stopped().text_color(colors::warn()),
                        e.message.clone(),
                    )]
                } else if rows_shown == 0 {
                    // The error is already right above, in the results area:
                    // the footer does not say it a second time.
                    Vec::new()
                } else {
                    vec![(
                        icons::error().text_color(colors::error()),
                        "Failed part way: see Messages".into(),
                    )]
                };
                // Rows that came before the stop stay; say how many.
                if rows_shown > 0 {
                    pairs.push((icons::results(), format!("{} kept", rows_word(rows_shown))));
                }
                pairs
            }
            RunState::Idle => Vec::new(),
        };
        let mut footer = footer;
        footer.extend(self.view_footer(cx));
        // Whether these rows can be edited here, and if not, why.
        if matches!(self.doc.run, RunState::Done(_)) {
            let pending = self.pending_edits(cx) > 0;
            if pending {
                // The footer's right side says it.
            } else if self.doc.table.read(cx).delegate().edit.is_some() {
                footer.push((
                    icons::edit(),
                    "Editable: double-click a cell, right-click for rows".into(),
                ));
            } else if let Some(why) = &self.doc.edit_note {
                footer.push((icons::lock(), format!("Read-only: {why}")));
            }
        }

        v_flex()
            .size_full()
            .flex_shrink_0()
            .border_t_1()
            .border_color(colors::border())
            .child(
                h_flex()
                    .h(px(36.))
                    .px_1()
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(colors::border())
                    .child(tab(
                        "tab-results",
                        "Results",
                        results_count,
                        OutputTab::Results,
                    ))
                    .child(tab(
                        "tab-messages",
                        "Messages",
                        msg_count,
                        OutputTab::Messages,
                    ))
                    .child(tab("tab-log", "Execution log", None, OutputTab::Log))
                    .children(preview_chip)
                    .child(div().flex_1())
                    .child(
                        h_flex()
                            .gap_1()
                            .pr_2()
                            .children(filter_btn)
                            .children(export_btn)
                            .children(value_btn)
                            .child(
                                button("hide-output")
                                    .debug_selector(|| "hide-output".into())
                                    .ghost()
                                    .small()
                                    .icon(icons::chevron_down())
                                    .tooltip(format!("Hide this panel ({}+J)", mod_key()))
                                    .on_click(cx.listener(|this, _, w, cx| {
                                        this.toggle_output(&ToggleOutputPanel, w, cx)
                                    })),
                            ),
                    ),
            )
            .when_some(self.doc.pending.as_ref(), |d, p| {
                d.child(self.render_danger(p, cx))
            })
            .child(div().flex_1().min_h_0().child(body))
            // Nothing run yet: no empty strip.
            .when(!footer.is_empty(), |d| {
                d.child(
                    h_flex()
                        .debug_selector(|| "result-footer".into())
                        .h(px(26.))
                        .flex_shrink_0()
                        .px_3()
                        .border_t_1()
                        .border_color(colors::border())
                        .gap_4()
                        .children(footer.into_iter().map(|(icon, value)| {
                            h_flex()
                                .gap_1()
                                .text_color(colors::text_muted())
                                .child(icon.size(px(13.)))
                                .child(small_text(value))
                        }))
                        // The rows that wait sit beside what acts on them.
                        .when(fetch_buttons, |d| d.child(self.render_fetch_more(cx)))
                        // Unsaved grid edits: in the fixed footer, so the grid
                        // never moves under the mouse when the first edit lands.
                        .children(self.render_changes_bar(cx)),
                )
            })
            .into_any_element()
    }

    /// "More rows to load" with what loads them: Fetch next N (its caret
    /// picks N) and Fetch all. Lives in the results footer, next to the
    /// row count, because that is where you notice there is more.
    fn render_fetch_more(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ws = cx.entity().downgrade();
        let now = self.page_rows;
        h_flex()
            .debug_selector(|| "fetch-more".into())
            .gap_2()
            .child(
                h_flex()
                    .gap_1()
                    .text_color(colors::text_muted())
                    .child(icons::more_rows().size(px(13.)))
                    .child(small_text("More rows to load")),
            )
            .child(
                h_flex()
                    .child(
                        button("fetch-next")
                            .debug_selector(|| "fetch-next".into())
                            .outline()
                            .xsmall()
                            .label(format!("Fetch next {}", fmt_count(now as u64)))
                            .tooltip("Load the next rows of this query (scrolling to the end does it too)")
                            .on_click(cx.listener(|this, _, w, cx| this.fetch_next(w, cx))),
                    )
                    .child(
                        button("fetch-size")
                            .debug_selector(|| "fetch-size".into())
                            .outline()
                            .xsmall()
                            .icon(icons::chevron_down())
                            .tooltip("Rows per fetch")
                            // Opens upward: below is the window edge, and a menu over
                            // its own button puts the pointer on a choice.
                            .dropdown_menu_with_anchor(gpui_kit::Anchor::BottomLeft, move |menu, _, cx| {
                                page_rows_menu(menu, ws.clone(), now, cx)
                            }),
                    ),
            )
            .child(
                button("fetch-all")
                    .debug_selector(|| "fetch-all".into())
                    .ghost()
                    .xsmall()
                    .label("Fetch all")
                    .tooltip(format!(
                        "Load the rest of the rows, up to {} in the grid",
                        fmt_count(FETCH_LIMIT as u64)
                    ))
                    .on_click(cx.listener(|this, _, w, cx| this.fetch_all(w, cx))),
            )
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // The connection's facts (user, address, version, TLS) belong to a
        // SQL tab, or a Details tab of that same connection. A terminal, a
        // macro, or another database's Details would show the wrong ones.
        let facts_apply = match self.tabs.get(self.active_tab) {
            Some(MainTab::Query(_)) => true,
            Some(MainTab::Details(v)) => Some(v.read(cx).place.connection) == self.doc.active,
            _ => false,
        };
        let cfg = self.active_config().filter(|_| facts_apply);
        // Right side: where the tab is connected, short; the full target on
        // hover. A file path shows as its file name.
        let target = match (&self.doc.conn, cfg) {
            (
                ConnState::Connected {
                    version, tunnel, ..
                },
                Some(c),
            ) => {
                let full = c.display_target();
                let short = match &c.path {
                    Some(p) => std::path::Path::new(p)
                        .file_name()
                        .map(|f| f.to_string_lossy().into_owned())
                        .unwrap_or_else(|| p.clone()),
                    None => full.clone(),
                };
                let (short, full) = match tunnel {
                    Some(t) => (
                        format!("{short} via {}", t.host),
                        format!(
                            "{full} through SSH host {} (local port {})",
                            t.host,
                            t.forward.local.port()
                        ),
                    ),
                    None => (short, full),
                };
                // The name is already on the left: a file named like its
                // connection (demo.sqlite) is not said twice.
                let short = (short != c.name).then_some(short);
                Some((short, full, version.clone()))
            }
            _ => None,
        };
        // 24 px with a hairline across the whole window (mockup).
        h_flex()
            .h(px(STATUS_H))
            .flex_shrink_0()
            .gap_4()
            .px_3()
            .border_t_1()
            .border_color(colors::border())
            .text_size(px(ts::SMALL))
            .text_color(colors::text_muted())
            .child(self.render_connected_summary(cx))
            .children(self.render_export_status(cx))
            // Auto-commit is the norm and the toolbar shows it; manual commit
            // changes what Run means, so it stays in sight here too.
            .when(
                facts_apply && self.doc.commit_mode == CommitMode::Manual && !self.doc.tx_open,
                |d| {
                    d.child(
                        h_flex()
                            .id("status-commit-mode")
                            .debug_selector(|| "status-commit-mode".into())
                            .gap_1()
                            .px_1()
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(|d| d.bg(colors::bg_selected()))
                            .child(icons::commit_mode().size(px(13.)))
                            .child("Manual commit")
                            .tooltip(|window, cx| {
                                crate::menu_state::Tip::new(format!(
                                    "Switch to auto-commit ({}+Alt+A)",
                                    mod_key()
                                ))
                                .build(window, cx)
                            })
                            .on_click(cx.listener(|this, _, w, cx| {
                                this.toggle_commit_mode(&ToggleCommitMode, w, cx)
                            })),
                    )
                },
            )
            .when(self.doc.tx_open, |d| {
                let mins = self
                    .doc
                    .tx_since
                    .map(|t| t.elapsed().as_secs() / 60)
                    .unwrap_or(0);
                d.child(
                    h_flex()
                        .gap_2()
                        .px_2()
                        .h(px(18.))
                        .rounded_full()
                        .bg(colors::warn_soft())
                        .text_color(colors::warn())
                        .child(icons::commit_mode().size(px(13.)))
                        .child(format!(
                            "Transaction open: {} statement{}, {mins} min",
                            self.doc.tx_statements,
                            if self.doc.tx_statements == 1 { "" } else { "s" }
                        )),
                )
            })
            .child(div().flex_1())
            .when_some(self.status_note.clone(), |d, note| {
                d.child(
                    h_flex()
                        .id("status-note")
                        .debug_selector(|| "status-note".into())
                        .gap_1()
                        .text_color(colors::ok_text())
                        .child(icons::ok_mark().size(px(12.)))
                        .child(note),
                )
            })
            // The SQL editor's caret and what Run will do: here, not on a
            // line of its own under the editor.
            .when(self.front_is_query(), |d| {
                let (at, target) = self.editor_position(cx);
                d.child(
                    div()
                        .id("status-caret")
                        .debug_selector(|| "status-caret".into())
                        .flex_shrink_0()
                        .child(at),
                )
                .child(div().flex_shrink_0().child(target))
                // Hidden results must have a way back that does not need
                // the shortcut.
                .when(!self.show_output, |d| {
                    d.child(
                        button("show-output")
                            .debug_selector(|| "show-output".into())
                            .ghost()
                            .xsmall()
                            .icon(icons::chevron_up())
                            .label("Show results")
                            .tooltip(format!("Show results, messages and log ({}+J)", mod_key()))
                            .on_click(cx.listener(|this, _, w, cx| {
                                this.toggle_output(&ToggleOutputPanel, w, cx)
                            })),
                    )
                })
            })
            .children(cfg.map(|c| {
                h_flex()
                    .gap_2()
                    .flex_shrink_0()
                    // Encrypted or not: a warning only for plain text over
                    // the network.
                    .when_some(
                        match &self.doc.conn {
                            ConnState::Connected {
                                transport, tunnel, ..
                            } => transport_words(
                                *transport,
                                c.host.as_deref().unwrap_or("localhost"),
                                tunnel.is_some(),
                            ),
                            _ => None,
                        },
                        |d, (warn, words)| {
                            d.child(
                                h_flex()
                                    .id("status-tls")
                                    .debug_selector(|| "status-tls".into())
                                    .gap_1()
                                    .text_color(if warn {
                                        colors::warn()
                                    } else {
                                        colors::text_muted()
                                    })
                                    .child(
                                        if warn {
                                            icons::lock_open()
                                        } else {
                                            icons::lock()
                                        }
                                        .size(px(12.)),
                                    )
                                    .child(words)
                                    .tooltip(move |window, cx| {
                                        crate::menu_state::Tip::new(match (warn, words) {
                                            (true, _) => "Passwords and data cross the network in plain text. Set Security to Require or Verify full in Edit connection",
                                            (false, "TLS") => "Encrypted, and the server's certificate was checked",
                                            _ => "Encrypted, but the server's certificate was not checked (Security: Prefer or Require)",
                                        })
                                        .build(window, cx)
                                    }),
                            )
                        },
                    )
                    // Which role: a superuser can do anything, so say so.
                    .when_some(
                        match &self.doc.conn {
                            ConnState::Connected { role, .. } => role.clone(),
                            _ => None,
                        },
                        |d, role| {
                            d.child(
                                div()
                                    .text_color(colors::text_muted())
                                    .child(format!("as {}", role.name)),
                            )
                            .when(role.superuser, |d| {
                                d.child(
                                    h_flex()
                                        .gap_1()
                                        .text_color(colors::warn())
                                        .child(icons::superuser().size(px(12.)))
                                        .child("superuser"),
                                )
                            })
                        },
                    )
            }))
            .when_some(target, |d, (short, full, version)| {
                let full_tip = full.clone();
                d.when_some(short, |d, short| {
                    d.child(
                        div()
                            .id("status-target")
                            .min_w_0()
                            .truncate()
                            .text_color(colors::text_soft())
                            .child(short)
                            .tooltip(move |window, cx| {
                                crate::menu_state::Tip::new(full.clone()).build(window, cx)
                            }),
                    )
                })
                .child(
                    div()
                        .id("status-version")
                        .flex_shrink_0()
                        .text_color(colors::text_muted())
                        .child(version)
                        .tooltip(move |window, cx| {
                            crate::menu_state::Tip::new(full_tip.clone()).build(window, cx)
                        }),
                )
            })
            .when_some(self.memory, |d, bytes| {
                d.child(
                    div()
                        .id("status-memory")
                        .text_color(colors::text_muted())
                        .child(crate::memory::human(bytes))
                        .tooltip(|window, cx| {
                            crate::menu_state::Tip::new("Memory used by Olvanthe").build(window, cx)
                        }),
                )
            })
    }

    /// Bottom left of the status bar: how many databases are connected across
    /// all tabs (names on hover, click opens Databases), and a red count of
    /// the ones that failed. A quick check without opening anything.
    fn render_connected_summary(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut on: Vec<(Uuid, String, Environment)> = Vec::new();
        let mut bad: Vec<(Uuid, String, Environment)> = Vec::new();
        for doc in std::iter::once(&self.doc).chain(self.parked.iter()) {
            let Some(id) = doc.active else { continue };
            let Some(c) = self.store.get(id) else { continue };
            let item = (id, c.name.clone(), c.environment);
            match doc.conn {
                ConnState::Connected { .. } if !on.iter().any(|x| x.0 == id) => on.push(item),
                ConnState::Failed(_) if !bad.iter().any(|x| x.0 == id) => bad.push(item),
                _ => {}
            }
        }
        bad.retain(|b| !on.iter().any(|o| o.0 == b.0));
        let n = on.len();
        let list = |v: &[(Uuid, String, Environment)]| {
            v.iter()
                .map(|(_, name, env)| format!("{name} · {}", env.label()))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let on_tip = if n == 0 {
            "No database connected. Click to open Databases.".to_string()
        } else {
            format!("Connected:\n{}", list(&on))
        };
        let bad_tip = format!("Can't connect:\n{}", list(&bad));
        h_flex()
            .gap_1()
            .flex_shrink_0()
            .child(
                h_flex()
                    .id("status-connected")
                    .debug_selector(|| "status-connected".into())
                    .gap_2()
                    .px_2()
                    .h(px(22.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .hover(|d| d.bg(colors::bg_selected()).text_color(colors::text()))
                    .child(
                        div()
                            .size(px(8.))
                            .rounded_full()
                            .flex_shrink_0()
                            .when(n > 0, |d| d.bg(colors::ok_text()))
                            .when(n == 0, |d| d.border_1().border_color(colors::text_muted())),
                    )
                    .child(match n {
                        0 => "No database connected".to_string(),
                        1 => "1 database connected".to_string(),
                        n => format!("{n} databases connected"),
                    })
                    .tooltip(move |window, cx| {
                        crate::menu_state::Tip::new(on_tip.clone()).build(window, cx)
                    })
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.show_connections(w, cx);
                        this.focus_peek(w, cx);
                    })),
            )
            .when(!bad.is_empty(), |d| {
                let k = bad.len();
                d.child(
                    h_flex()
                        .id("status-cant-connect")
                        .debug_selector(|| "status-cant-connect".into())
                        .gap_1()
                        .px_2()
                        .h(px(22.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .text_color(colors::error_text())
                        .hover(|d| d.bg(colors::bg_selected()))
                        .child(icons::warning().size(px(13.)))
                        .child(format!("{k} can't connect"))
                        .tooltip(move |window, cx| {
                            crate::menu_state::Tip::new(bad_tip.clone()).build(window, cx)
                        })
                        .on_click(cx.listener(|this, _, w, cx| {
                            this.show_connections(w, cx);
                            this.focus_peek(w, cx);
                        })),
                )
            })
            .into_any_element()
    }

    fn toggle_side(&mut self, _: &ToggleSidePanel, window: &mut Window, cx: &mut Context<Self>) {
        self.show_side = !self.show_side;
        self.save_session(cx);
        self.focus_peek(window, cx);
        cx.notify();
    }

    fn toggle_output(&mut self, _: &ToggleOutputPanel, _: &mut Window, cx: &mut Context<Self>) {
        if self.front_is_terminal() {
            self.term_output = !self.term_output;
        } else {
            self.show_output = !self.show_output;
            self.save_session(cx);
        }
        cx.notify();
    }

    fn focus_editor(&mut self, _: &FocusEditor, window: &mut Window, cx: &mut Context<Self>) {
        self.doc.editor.update(cx, |e, cx| e.focus(window, cx));
    }
}

/// The sidebar/sheet divider draws nothing at rest: the sheet's own edge is
/// the border. Hovering shows where to grab; dragging shows it in the accent.
fn quiet_divider() -> gpui_base::ResizeHandleRenderer {
    std::rc::Rc::new(|handle, _, _| {
        let color = match handle.state() {
            gpui_base::ResizeHandleState::Idle => None,
            gpui_base::ResizeHandleState::Hovered => Some(colors::text_muted()),
            _ => Some(colors::accent()),
        };
        Some(
            div()
                .flex_none()
                .w(px(1.))
                .h_full()
                .when_some(color, |d, c| d.bg(c))
                .into_any_element(),
        )
    })
}


impl Workspace {
    /// The sidebar sits on the window itself: no box, no line. The work
    /// sheet's edge is the only divider.
    fn frame_side(&self, content: AnyElement) -> impl IntoElement {
        div()
            .debug_selector(|| "side-frame".into())
            .size_full()
            .overflow_hidden()
            .child(content)
    }

    /// The work sheet: tabs, editor and results, flat against the side and
    /// the title bar (docs/design/fresh/mockup.html): one hairline on the
    /// left and on top, no gap, no rounding.
    /// Keeps the split true to the tabs: new tabs join the pane the user is
    /// in, closed ones leave, and a pane with no tabs ends the split.
    pub(crate) fn settle_split(&mut self) {
        if self.split.is_none() {
            return;
        }
        let keys: Vec<EntityId> = (0..self.tabs.len()).filter_map(|i| self.tab_id(i)).collect();
        let active = self.tab_id(self.active_tab);
        let Some(sp) = self.split.as_mut() else { return };
        for k in &keys {
            if sp.known.insert(*k) && sp.focus_right {
                sp.right.insert(*k);
            }
        }
        sp.known.retain(|k| keys.contains(k));
        sp.right.retain(|k| keys.contains(k));
        if let Some(a) = active {
            sp.focus_right = sp.right.contains(&a);
        }
        let other_right = !sp.focus_right;
        let others: Vec<EntityId> = keys
            .iter()
            .copied()
            .filter(|k| sp.right.contains(k) == other_right)
            .collect();
        if others.is_empty() || others.len() == keys.len() {
            self.split = None;
            return;
        }
        if !others.contains(&sp.other) {
            sp.other = others[0];
        }
    }

    /// Puts the keyboard in the left or right pane (a click there does it).
    fn focus_pane(&mut self, right: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.settle_split();
        let Some(sp) = &self.split else { return };
        if sp.focus_right == right {
            return;
        }
        if let Some(ix) = self.tab_index(sp.other) {
            self.activate_tab(ix, window, cx);
        }
    }

    /// Ctrl+\: a second pane. It opens with a new tab like the one in front:
    /// a query on the same database, or a shell on the same host. Already
    /// split: the new tab opens in the other pane.
    fn split_right(&mut self, _: &SplitRight, window: &mut Window, cx: &mut Context<Self>) {
        self.settle_split();
        let Some(from) = self.tab_id(self.active_tab) else {
            return self.new_sql_editor(&NewSqlEditor, window, cx);
        };
        let go_right = self.split.as_ref().is_none_or(|sp| !sp.focus_right);
        let before: HashSet<EntityId> =
            (0..self.tabs.len()).filter_map(|i| self.tab_id(i)).collect();
        let origin = self.term_info.get(&from).map(|i| i.origin.clone());
        match origin {
            Some(TermOrigin::Ssh(id)) if self.store.get(id).is_some() => {
                self.open_ssh_terminal(id, window, cx)
            }
            Some(TermOrigin::Cli(id)) if self.store.get(id).is_some() => {
                self.open_cli_for(id, window, cx)
            }
            Some(_) => self.new_terminal(&NewTerminal, window, cx),
            None => {
                let on = if self.front_is_query() {
                    self.doc.active.or(self.doc.want).filter(|id| self.is_database(*id))
                } else {
                    None
                };
                self.open_query_tab(on, "", window, cx);
            }
        }
        let Some(new) = (0..self.tabs.len())
            .filter_map(|i| self.tab_id(i))
            .find(|k| !before.contains(k))
        else {
            return;
        };
        let sp = self.split.get_or_insert_with(|| Split {
            right: HashSet::new(),
            known: before.clone(),
            focus_right: false,
            other: from,
        });
        sp.known.insert(new);
        if go_right {
            sp.right.insert(new);
        } else {
            sp.right.remove(&new);
        }
        sp.focus_right = go_right;
        sp.other = from;
        if let Some(ix) = self.tab_index(new) {
            self.active_tab = ix;
        }
        self.settle_split();
        cx.notify();
    }

    /// Both panes when split, else the one. The other pane is drawn with its
    /// own front tab in front for a moment; a press anywhere in it first
    /// gives it the keyboard, so its buttons act on its own tab.
    fn render_panes(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(sp) = self.split.clone() else {
            return self.render_pane_body(window, cx);
        };
        let focused = self.render_pane_body(window, cx);
        let other = match self.tab_index(sp.other) {
            Some(ix) => {
                let keep = self.active_tab;
                self.active_tab = ix;
                self.pane_other = true;
                let el = match self.tabs[ix] {
                    MainTab::Query(id) => {
                        self.in_doc(id, |this| this.render_pane_body(window, cx))
                    }
                    _ => Some(self.render_pane_body(window, cx)),
                };
                self.pane_other = false;
                self.active_tab = keep;
                el.unwrap_or_else(|| div().into_any_element())
            }
            None => div().into_any_element(),
        };
        let (left, right) = if sp.focus_right {
            (other, focused)
        } else {
            (focused, other)
        };
        let pane = |id: &'static str, is_right: bool, el: AnyElement, cx: &mut Context<Self>| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .size_full()
                .min_w_0()
                .when(is_right, |d| d.border_l_1().border_color(colors::border()))
                .when(is_right != sp.focus_right, |d| {
                    d.capture_any_mouse_down(cx.listener(move |this, _, window, cx| {
                        this.focus_pane(is_right, window, cx)
                    }))
                })
                .child(el)
        };
        let left = pane("pane-left", false, left, cx);
        let right = pane("pane-right", true, right, cx);
        h_resizable("panes")
            .with_handle_appearance(quiet_divider())
            .child(resizable_panel().size_range(px(360.)..Pixels::MAX).child(left))
            .child(resizable_panel().size_range(px(360.)..Pixels::MAX).child(right))
            .into_any_element()
    }

    /// One pane: its tab strip, address bar, editor (or terminal / macro)
    /// and results, for the tab in front (`self.active_tab`, `self.doc`).
    fn render_pane_body(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if let Some(MainTab::Details(v)) = self.tabs.get(self.active_tab) {
            return v_flex()
                .size_full()
                .min_w_0()
                .child(self.render_tab_bar(cx))
                .child(div().flex_1().min_h_0().child(v.clone()))
                .into_any_element();
        }
        let active_terminal: Option<AnyView> = match self.tabs.get(self.active_tab) {
            Some(MainTab::Terminal(t)) => Some(t.clone().into()),
            Some(MainTab::Macro(m)) => Some(m.clone().into()),
            _ => None,
        };
        let query_active = self.front_is_query();
        v_flex()
            .size_full()
            .min_w_0()
            .child(self.render_tab_bar(cx))
            .when(query_active, |d| {
                d.child(self.render_toolbar(cx))
                    .children(self.render_conn_banner(cx))
            })
            .child(
                // Drag the divider; Ctrl+J hides the output panel.
                // Its own id while the panel is hidden:
                // the split's remembered sizes go, and
                // showing the panel lays it out afresh.
                // Kept, they pushed the panel past the
                // window's bottom edge.
                v_resizable(if self.output_shown() {
                    "editor-split"
                } else {
                    "editor-solo"
                })
                .on_resize({
                    let ws = cx.entity().downgrade();
                    move |state, _, cx| {
                        let last = state
                            .read(cx)
                            .sizes()
                            .last()
                            .copied();
                        if let Some(h) = last
                            .map(f32::from)
                            .filter(|h| *h > 0.)
                        {
                            let _ = ws.update(
                                cx,
                                |this, cx| {
                                    this.panel_resized(
                                        None,
                                        Some(h),
                                        cx,
                                    )
                                },
                            );
                        }
                    }
                })
                .child(
                    resizable_panel()
                        .child(match &active_terminal {
                        Some(t) => {
                            t.clone().into_any_element()
                        }
                        None if !query_active => self
                            .render_no_tabs(cx)
                            .into_any_element(),
                        None => v_flex()
                            .size_full()
                            .child(
                                div()
                                    .debug_selector(|| {
                                        "editor".into()
                                    })
                                    .flex_1()
                                    .min_h_0()
                                    .child(
                                        Editor::new(
                                            &self
                                                .doc
                                                .editor,
                                        )
                                        .h_full()
                                        .bordered(false).on_paste(self.paste_guard(cx)),
                                    ),
                            )
                            .into_any_element(),
                    }),
                )
                .child(
                    resizable_panel()
                        .visible(self.output_shown())
                        .size(px(self.output_fit(window)))
                        .size_range(px(120.)..px(900.))
                        .fixed()
                        .child(self.render_output(cx)),
                ),
            )
        .into_any_element()
    }

    fn frame_sheet(&self, content: impl IntoElement) -> impl IntoElement {
        // min_w_0 at every level: a wide child (many tabs) scrolls inside
        // instead of pushing the sheet past the window.
        div()
            .debug_selector(|| "work-sheet".into())
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .bg(colors::bg_base())
            // The rail draws its own edge; the side's edge is this line.
            .when(self.show_side && !self.focus_mode, |d| d.border_l_1())
            .border_t_1()
            .border_color(colors::border())
            .child(content)
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::startup::first_frame();
        self.settle_split();
        let panes = self.render_panes(window, cx);
        v_flex()
            .size_full()
            .key_context("Workspace")
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::run_statement))
            .on_action(cx.listener(Self::preview_affected_rows))
            .on_action(cx.listener(Self::format_sql))
            .on_action(cx.listener(Self::explain))
            .on_action(cx.listener(Self::split_right))
            .on_action(cx.listener(|this, _: &SaveGridEdits, w, cx| {
                if this.pending_edits(cx) > 0 {
                    this.save_edits(w, cx)
                }
            }))
            .on_action(cx.listener(Self::focus_side_find))
            .on_action(cx.listener(Self::run_script))
            .on_action(cx.listener(Self::cancel_query))
            .on_action(cx.listener(Self::commit))
            .on_action(cx.listener(Self::rollback))
            .on_action(cx.listener(Self::toggle_commit_mode))
            .on_action(cx.listener(Self::toggle_side))
            .on_action(cx.listener(Self::toggle_output))
            .on_action(cx.listener(|this, _: &ToggleDetails, w, cx| this.details_of_selected(w, cx)))
            .on_action(cx.listener(|this, _: &ToggleFocus, w, cx| this.toggle_focus(w, cx)))
            .on_action(cx.listener(Self::open_form))
            .on_action(cx.listener(Self::focus_editor))
            .on_action(cx.listener(Self::toggle_theme))
            .on_action(cx.listener(|this, _: &ThemeDusk, _, cx| this.set_theme(olv_core::ThemeChoice::Dark, cx)))
            .on_action(cx.listener(|this, _: &ThemeLight, _, cx| this.set_theme(olv_core::ThemeChoice::Light, cx)))
            .on_action(cx.listener(|this, _: &ThemeBathory, _, cx| this.set_theme(olv_core::ThemeChoice::Bathory, cx)))
            .on_action(cx.listener(Self::new_terminal))
            .on_action(cx.listener(Self::new_sql_editor))
            .on_action(cx.listener(Self::close_active_tab))
            .on_action(cx.listener(Self::reopen_closed_tab))
            .on_action(cx.listener(Self::next_tab))
            .on_action(cx.listener(Self::open_in_terminal))
            .on_action(cx.listener(Self::reconnect))
            .on_action(cx.listener(Self::disconnect))
            .on_action(cx.listener(Self::copy_connection_url))
            .on_action(cx.listener(Self::edit_active_connection))
            .on_action(cx.listener(Self::open_palette))
            .on_action(cx.listener(Self::show_history_action))
            .on_action(cx.listener(Self::show_value))
            .on_action(cx.listener(Self::filter_results))
            .on_action(cx.listener(Self::copy_cell))
            .on_action(cx.listener(Self::copy_row))
            .on_action(cx.listener(Self::export_csv))
            .on_action(cx.listener(Self::export_tsv))
            .on_action(cx.listener(Self::export_ndjson))
            .on_action(cx.listener(Self::export_markdown))
            .on_action(cx.listener(Self::run_macro_action))
            .on_action(cx.listener(Self::dry_run_macro_action))
            .on_action(cx.listener(Self::pick_macro_action))
            .on_action(cx.listener(Self::new_macro_action))
            .on_action(cx.listener(Self::show_macros_action))
            .on_action(cx.listener(Self::export_json))
            .on_action(cx.listener(Self::export_sql_action))
            .on_action(cx.listener(Self::open_settings))
            .relative()
            // One flat window colour; the work area is the only panel on it.
            .bg(colors::canvas())
            .text_color(colors::text())
            .font_family(crate::fonts::UI)
            .font_weight(FontWeight(crate::fonts::UI_WEIGHT))
            .child(self.render_title_bar(cx))
            .when_some(self.diagram.clone(), |d, v| d.child(div().flex_1().min_h_0().child(v)))
            .when(self.diagram.is_none(), |d| d.child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(self.render_activity_bar(cx))
                    .child(
                        // min_w_0: whatever the sheet holds (many tabs, a wide
                        // toolbar) scrolls or wraps inside; the window never grows.
                        div().flex_1().min_w_0().h_full().child(
                            // Drag the edge to resize; Ctrl+B hides the side panel.
                            h_resizable("main-split")
                                .with_handle_appearance(quiet_divider())
                                .on_resize({
                                    let ws = cx.entity().downgrade();
                                    move |state, _, cx| {
                                        let first = state.read(cx).sizes().first().copied();
                                        if let Some(w) = first.map(f32::from).filter(|w| *w > 0.) {
                                            let _ = ws.update(cx, |this, cx| {
                                                this.panel_resized(Some(w), None, cx)
                                            });
                                        }
                                    }
                                })
                                .child(
                                    resizable_panel()
                                        // Focus mode: the sidebar only peeks, floating.
                                        .visible(self.show_side && !self.focus_mode)
                                        .size(px(self.side_width))
                                        .size_range(px(SIDE_MIN)..px(520.))
                                        .fixed()
                                        .child(
                                            self.frame_side(self.render_side_content(window, cx)),
                                        ),
                                )
                                .child(
                                    resizable_panel().child(
                                        self.frame_sheet(div().size_full().min_w_0().child(panes)),
                                    ),
                                ),
                        ),
                    ),
            ))
            .when(self.diagram.is_none(), |d| d.child(self.render_status_bar(cx)))
            .when(self.focus_mode && self.show_side && self.diagram.is_none(), |d| {
                d.child(self.render_peek(window, cx))
            })
            .when_some(self.form.as_ref(), |d, f| {
                d.child(self.render_conn_dialog(f, cx))
            })
            .when_some(self.ws_form.as_ref(), |d, f| {
                d.child(self.render_workspace_dialog(f, cx))
            })
            .when_some(self.tunnel_form.as_ref(), |d, f| {
                d.child(self.render_tunnel_dialog(f, cx))
            })
            .when_some(self.settings_dialog.as_ref(), |d, s| {
                d.child(self.render_settings_dialog(s, window, cx))
            })
            .when_some(self.confirm.as_ref(), |d, c| {
                d.child(self.render_confirm(c, cx))
            })
            .children(self.render_toast())
            .when_some(self.palette.as_ref(), |d, p| {
                d.child(self.render_palette(p, window, cx))
            })
            .when_some(self.cell_editor.as_ref(), |d, ed| {
                d.child(self.render_cell_editor(ed, cx))
            })
            .when_some(self.cell_menu.as_ref(), |d, (at, menu, _)| {
                d.child(
                    deferred(
                        anchored()
                            .position(*at)
                            .snap_to_window_with_margin(px(8.))
                            .child(
                                div()
                                    .debug_selector(|| "cell-menu".into())
                                    .child(menu.clone()),
                            ),
                    )
                    .with_priority(1),
                )
            })
    }
}

#[path = "side_pages.rs"]
mod pages;

#[path = "sidebar.rs"]
mod sidebar;

#[path = "workspaces_ui.rs"]
mod workspaces_ui;

#[path = "macros.rs"]
mod macros;

#[path = "grid_edit_ui.rs"]
mod grid_edit_ui;

#[path = "details_tab.rs"]
mod details_tab;

#[path = "diagram_view.rs"]
mod diagram_view;
use macros::MacroView;

#[cfg(test)]
#[path = "workspace_tests.rs"]
mod tests;
