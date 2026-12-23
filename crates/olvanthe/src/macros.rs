//! Macros in the app (PRD 5.8): a macro tab (editor, dry run, run log) and
//! the host that lets a script use saved connections and SSH hosts by name.
//!
//! A child of `workspace`. The script runs on its own thread through
//! `olv_macro`; database steps run on Tokio from there, and the few steps
//! that need the window (a terminal tab, a results tab, a notice) come to
//! the UI through a mailbox, as query results do. Questions and the Prod
//! write check are asked in the run log itself, next to the steps.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Mutex;
use std::time::Duration;

use olv_macro::{ConnId, DryStep, Event, Outcome, Rows, RowsData, Status, StepKind, Stop, TermId};

use super::*;

/// Height of the run log under the macro editor.

// ---- the host -----------------------------------------------------------------------

/// A step the window must do.
pub(crate) enum UiCall {
    OpenTerminal {
        name: String,
        reply: mpsc::Sender<Result<(TermId, olv_term::Tap), String>>,
    },
    OpenTab {
        rows: Rows,
        title: String,
        reply: mpsc::Sender<Result<(), String>>,
    },
    Notify(String),
    Prompt {
        question: String,
        default: String,
        reply: mpsc::Sender<Option<String>>,
    },
    /// Asked before a risky statement and before the first write on Prod.
    Confirm {
        message: String,
        sql: String,
        /// On Prod the connection's name must be typed.
        expect: Option<String>,
        reply: mpsc::Sender<bool>,
    },
}

/// What the host needs from the workspace, copied when a run starts.
pub(crate) struct HostParts {
    pub(crate) configs: Vec<ConnectionConfig>,
    pub(crate) secrets: Arc<dyn SecretStore>,
    pub(crate) pool: crate::ssh::SshPool,
    pub(crate) known_hosts: std::path::PathBuf,
}

/// A macro connection's config, session, cancel handle and whether a Prod
/// write was already allowed.
type ConnParts = (
    ConnectionConfig,
    Arc<AsyncMutex<Box<dyn Session>>>,
    CancelHandle,
    bool,
);

struct HostConn {
    config: ConnectionConfig,
    session: Arc<AsyncMutex<Box<dyn Session>>>,
    cancel: CancelHandle,
    /// Kept open while the macro runs.
    _tunnel: Option<Tunnel>,
    /// The user said yes to writing on this (Prod) connection.
    write_ok: bool,
}

pub(crate) struct AppHost {
    parts: HostParts,
    conns: Mutex<HashMap<u64, HostConn>>,
    taps: Mutex<HashMap<u64, olv_term::Tap>>,
    next: AtomicU64,
    ui: io::Mailbox<UiCall>,
    stop: Stop,
}

impl AppHost {
    pub(crate) fn new(parts: HostParts, ui: io::Mailbox<UiCall>, stop: Stop) -> Self {
        Self {
            parts,
            conns: Mutex::new(HashMap::new()),
            taps: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            ui,
            stop,
        }
    }

    /// Sends a call to the window and waits for its answer, or for Stop.
    fn ask<T>(&self, make: impl FnOnce(mpsc::Sender<T>) -> UiCall) -> Result<T, String> {
        let (tx, rx) = mpsc::channel();
        self.ui.push(make(tx));
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(v) => return Ok(v),
                Err(mpsc::RecvTimeoutError::Timeout) if self.stop.stopped() => {
                    return Err("stopped".into())
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("the macro tab was closed".into())
                }
            }
        }
    }

    fn config_named(&self, name: &str) -> Result<&ConnectionConfig, String> {
        let all = &self.parts.configs;
        all.iter()
            .find(|c| c.name == name)
            .or_else(|| all.iter().find(|c| c.name.eq_ignore_ascii_case(name)))
            .ok_or_else(|| format!("no saved connection or SSH host is named \"{name}\""))
    }

    fn conn(&self, c: &ConnId) -> Result<ConnParts, String> {
        let conns = self.conns.lock().unwrap();
        let h = conns
            .get(&c.id)
            .ok_or_else(|| format!("{} is not connected in this macro", c.name))?;
        Ok((
            h.config.clone(),
            h.session.clone(),
            h.cancel.clone(),
            h.write_ok,
        ))
    }

    /// Runs `fut` on Tokio; Stop cancels the statement on the server.
    fn block<T>(
        &self,
        cancel: &CancelHandle,
        fut: impl std::future::Future<Output = T> + Send,
    ) -> T {
        let stop = self.stop.clone();
        let cancel = cancel.clone();
        crate::runtime::rt().block_on(async move {
            let watch = async {
                while !stop.stopped() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                cancel.cancel();
                std::future::pending::<()>().await;
            };
            tokio::select! {
                v = fut => v,
                _ = watch => unreachable!(),
            }
        })
    }

    /// The checks the SQL tab makes, asked in the run log: risky statements
    /// always, and the first write on a Prod connection.
    fn guard(
        &self,
        c: &ConnId,
        config: &ConnectionConfig,
        sql: &str,
        write_ok: bool,
    ) -> Result<(), String> {
        let write = !olv_sql::is_read_only(sql);
        if config.is_read_only() && write {
            let first = sql.lines().next().unwrap_or_default();
            return Err(format!(
                "{} is read-only, so this was not run: {first}",
                config.name
            ));
        }
        let danger = olv_sql::classify(sql);
        let prod = config.environment == Environment::Prod;
        if danger.is_none() && !(write && prod && !write_ok) {
            return Ok(());
        }
        let message = match &danger {
            Some(d) => {
                let target = d
                    .target
                    .as_ref()
                    .map(|t| format!(" ({t})"))
                    .unwrap_or_default();
                format!("{}{target} on {}", d.kind.message(), config.name)
            }
            None => format!(
                "The macro wants to write on {} ({}). Later writes on it run without asking.",
                config.name,
                config.environment.label()
            ),
        };
        let expect = config
            .environment
            .requires_typed_confirmation()
            .then(|| config.name.clone());
        let yes = self.ask(|reply| UiCall::Confirm {
            message,
            sql: sql.to_owned(),
            expect,
            reply,
        })?;
        if !yes {
            self.stop.stop();
            return Err("stopped before this statement: nothing was run".into());
        }
        if write {
            if let Some(h) = self.conns.lock().unwrap().get_mut(&c.id) {
                h.write_ok = true;
            }
        }
        Ok(())
    }
}

impl Drop for AppHost {
    fn drop(&mut self) {
        // Sessions and tunnels close on Tokio.
        let conns = std::mem::take(&mut *self.conns.lock().unwrap());
        let _rt = crate::runtime::rt().enter();
        drop(conns);
    }
}

impl olv_macro::Host for AppHost {
    fn connect(&self, name: &str) -> Result<ConnId, String> {
        let config = self.config_named(name)?.clone();
        if config.engine == Engine::Ssh {
            return Err(format!(
                "{} is an SSH host: open_terminal(\"{}\") opens a shell on it",
                config.name, config.name
            ));
        }
        // One session per connection for the whole macro.
        if let Some((id, h)) = self
            .conns
            .lock()
            .unwrap()
            .iter()
            .find(|(_, h)| h.config.id == config.id)
        {
            return Ok(ConnId {
                id: *id,
                name: h.config.name.clone(),
                summary: "already connected".into(),
            });
        }
        let route = olv_core::ssh_route(&self.parts.configs, &config)?;
        let (secrets, pool, known) = (
            self.parts.secrets.clone(),
            self.parts.pool.clone(),
            self.parts.known_hosts.clone(),
        );
        let cfg = config.clone();
        let never = CancelHandle::new(|| {});
        let (session, version, tunnel) = self
            .block(&never, async move {
                let (target, tunnel) = open_target(&cfg, &route, &*secrets, &pool, &known).await?;
                let mut s = olv_drivers::connect(&target, &*secrets).await?;
                let version = s.server_version().await.unwrap_or_default();
                Ok::<_, DriverError>((s, version, tunnel))
            })
            .map_err(|e| format!("could not connect to {}: {}", config.name, e.message))?;
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let what = if version.is_empty() {
            config.engine.label().to_owned()
        } else {
            version
        };
        let summary = format!("{what} · {}", config.environment.label());
        let cancel = session.cancel_handle();
        self.conns.lock().unwrap().insert(
            id,
            HostConn {
                config: config.clone(),
                session: Arc::new(AsyncMutex::new(session)),
                cancel,
                _tunnel: tunnel,
                write_ok: false,
            },
        );
        Ok(ConnId {
            id,
            name: config.name,
            summary,
        })
    }

    fn run_sql(&self, c: &ConnId, sql: &str) -> Result<RowsData, String> {
        let (config, session, cancel, write_ok) = self.conn(c)?;
        self.guard(c, &config, sql, write_ok)?;
        let sql = sql.trim().trim_end_matches(';').to_owned();
        let result = self.block(&cancel, async move {
            let mut sink = olv_drivers::CollectSink {
                limit: Some(olv_macro::ROW_CAP + 1),
                ..Default::default()
            };
            let mut s = session.lock().await;
            let summary = s.execute(&sql, &mut sink).await?;
            Ok::<_, DriverError>((sink, summary))
        });
        if self.stop.stopped() {
            return Err("stopped".into());
        }
        let (mut sink, summary) = result.map_err(|e| e.message)?;
        let truncated = sink.rows.len() > olv_macro::ROW_CAP;
        sink.rows.truncate(olv_macro::ROW_CAP);
        Ok(RowsData {
            columns: sink.columns,
            rows: sink.rows,
            affected: summary.rows_affected,
            truncated,
        })
    }

    fn export_query(
        &self,
        c: &ConnId,
        sql: &str,
        format: olv_macro::Format,
        path: &std::path::Path,
    ) -> Result<u64, String> {
        let (config, session, cancel, _) = self.conn(c)?;
        if !olv_sql::is_read_only(sql) {
            return Err(format!("{}: save_query only runs reads", config.name));
        }
        let sql = sql.trim().trim_end_matches(';').to_owned();
        let dest = path.to_path_buf();
        let progress = olv_grid::export::Progress::default();
        let p = progress.clone();
        let stop = self.stop.clone();
        let written = self.block(&cancel, async move {
            let mut part = dest.clone().into_os_string();
            part.push(".part");
            let part = std::path::PathBuf::from(part);
            let file = std::fs::File::create(&part)
                .map_err(|e| format!("cannot write {}: {e}", part.display()))?;
            let mut sink = olv_grid::export::ExportSink::new(
                std::io::BufWriter::with_capacity(1 << 20, file),
                format,
                p.clone(),
            );
            let ran = session.lock().await.execute(&sql, &mut sink).await;
            let written = sink.finish();
            let out = match (ran, written) {
                (Err(e), _) => Err(e.message),
                (Ok(_), Err(e)) => Err(format!("writing the file failed: {e}")),
                (Ok(_), Ok(_)) if stop.stopped() => Err("stopped".into()),
                (Ok(_), Ok(n)) => std::fs::rename(&part, &dest)
                    .map(|_| n)
                    .map_err(|e| format!("cannot save {}: {e}", dest.display())),
            };
            if out.is_err() {
                let _ = std::fs::remove_file(&part);
            }
            out
        });
        drop(progress);
        written
    }

    fn open_terminal(&self, name: &str) -> Result<TermId, String> {
        let shown = if name.eq_ignore_ascii_case("local") {
            "local".to_owned()
        } else {
            let c = self.config_named(name)?;
            if c.engine != Engine::Ssh {
                return Err(format!(
                    "{} is a database: connect(\"{}\") runs SQL on it",
                    c.name, c.name
                ));
            }
            c.name.clone()
        };
        let (term, tap) = self.ask(|reply| UiCall::OpenTerminal { name: shown, reply })??;
        self.taps.lock().unwrap().insert(term.id, tap);
        Ok(term)
    }

    fn term_write(&self, t: &TermId, text: &str) -> Result<(), String> {
        let taps = self.taps.lock().unwrap();
        let tap = taps
            .get(&t.id)
            .ok_or("that terminal was not opened by this macro")?;
        tap.write(text);
        Ok(())
    }

    fn term_mark(&self, t: &TermId) -> Result<u64, String> {
        let taps = self.taps.lock().unwrap();
        Ok(taps
            .get(&t.id)
            .ok_or("that terminal was not opened by this macro")?
            .mark())
    }

    fn term_text_since(&self, t: &TermId, mark: u64) -> Result<String, String> {
        let taps = self.taps.lock().unwrap();
        Ok(taps
            .get(&t.id)
            .ok_or("that terminal was not opened by this macro")?
            .text_since(mark))
    }

    fn prompt(&self, question: &str, default: &str) -> Result<Option<String>, String> {
        self.ask(|reply| UiCall::Prompt {
            question: question.to_owned(),
            default: default.to_owned(),
            reply,
        })
    }

    fn notify(&self, text: &str) {
        self.ui.push(UiCall::Notify(text.to_owned()));
    }

    fn open_tab(&self, rows: &Rows, title: &str) -> Result<(), String> {
        self.ask(|reply| UiCall::OpenTab {
            rows: rows.clone(),
            title: title.to_owned(),
            reply,
        })?
    }
}

// ---- the macro tab ------------------------------------------------------------------

/// One line of the run log.
pub(crate) struct LogRow {
    pub(crate) name: &'static str,
    pub(crate) detail: String,
    pub(crate) line: Option<usize>,
    pub(crate) status: Status,
    pub(crate) ms: u64,
    pub(crate) output: String,
}

/// Waiting for the user, shown at the bottom of the log.
pub(crate) enum Waiting {
    Prompt {
        question: String,
        input: Entity<InputState>,
        reply: mpsc::Sender<Option<String>>,
    },
    Confirm {
        message: String,
        sql: String,
        name: Option<(String, Entity<InputState>)>,
        reply: mpsc::Sender<bool>,
    },
}

pub(crate) struct Run {
    pub(crate) stop: Stop,
    pub(crate) rows: Vec<LogRow>,
    pub(crate) outcome: Option<Outcome>,
    pub(crate) waiting: Option<Waiting>,
    started: Instant,
}

pub(crate) struct MacroView {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) editor: Entity<EditorState>,
    saved: String,
    ws: WeakEntity<Workspace>,
    pub(crate) run: Option<Run>,
    pub(crate) dry: Option<Result<Vec<DryStep>, String>>,
    /// Saving failed: said in the toolbar until the next save.
    save_error: Option<String>,
    /// The run log follows the newest step.
    log_scroll: ScrollHandle,
    focus: FocusHandle,
    _poll: Option<Task<()>>,
    _changes: Subscription,
}

impl MacroView {
    pub(crate) fn open(
        path: PathBuf,
        ws: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let name = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .line_number(true)
                .soft_wrap(false)
                .default_value(text.clone())
        });
        let changes = cx.observe(&editor, |_, _, cx| cx.notify());
        Self {
            name,
            path,
            editor,
            saved: text,
            ws,
            run: None,
            dry: None,
            save_error: None,
            log_scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            _poll: None,
            _changes: changes,
        }
    }

    pub(crate) fn running(&self) -> bool {
        self.run.as_ref().is_some_and(|r| r.outcome.is_none())
    }

    pub(crate) fn dirty(&self, cx: &App) -> bool {
        self.editor.read(cx).value().as_ref() != self.saved
    }

    pub(crate) fn focus_editor(&self, window: &mut Window, cx: &mut App) {
        self.editor.update(cx, |e, cx| e.focus(window, cx));
    }

    /// Writes the editor to the file. Returns false (and says why) when it
    /// could not.
    pub(crate) fn save(&mut self, cx: &mut Context<Self>) -> bool {
        let text = self.editor.read(cx).value().to_string();
        let written = self
            .path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|_| std::fs::write(&self.path, &text));
        match written {
            Ok(()) => {
                self.saved = text;
                self.save_error = None;
                // The workspace may be the caller: read the folder after.
                let ws = self.ws.clone();
                cx.defer(move |cx| {
                    let _ = ws.update(cx, |w, cx| w.refresh_macros(cx));
                });
            }
            Err(e) => self.save_error = Some(format!("Not saved: {e}")),
        }
        cx.notify();
        self.save_error.is_none()
    }

    fn save_action(&mut self, _: &SaveMacro, _: &mut Window, cx: &mut Context<Self>) {
        self.save(cx);
    }

    pub(crate) fn dry_run(&mut self, cx: &mut Context<Self>) {
        if self.running() {
            return;
        }
        let text = self.editor.read(cx).value().to_string();
        self.dry = Some(olv_macro::dry_run(&text));
        self.run = None;
        cx.notify();
    }

    pub(crate) fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(run) = &mut self.run {
            run.stop.stop();
            // A question being shown is answered "no".
            match run.waiting.take() {
                Some(Waiting::Prompt { reply, .. }) => {
                    let _ = reply.send(None);
                }
                Some(Waiting::Confirm { reply, .. }) => {
                    let _ = reply.send(false);
                }
                None => {}
            }
        }
        cx.notify();
    }

    /// Run from the tab itself (button, Ctrl+Enter).
    pub(crate) fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ws) = self.ws.upgrade() else { return };
        let parts = ws.read(cx).macro_host_parts();
        self.start_with(parts, window, cx);
    }

    /// Saves, then runs the script on its own thread.
    pub(crate) fn start_with(
        &mut self,
        parts: HostParts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running() {
            return;
        }
        if !self.save(cx) {
            return;
        }
        let script = self.saved.clone();
        let stop = Stop::default();
        let ui = io::Mailbox::new();
        let events: io::Mailbox<Event> = io::Mailbox::new();
        let done: Arc<Mutex<Option<Outcome>>> = Arc::new(Mutex::new(None));
        let host: Arc<dyn olv_macro::Host> =
            Arc::new(AppHost::new(parts, ui.clone(), stop.clone()));
        {
            let (events, slot, stop) = (events.clone(), done.clone(), stop.clone());
            let home = dirs_home();
            let spawned = std::thread::Builder::new()
                .name(format!("macro {}", self.name))
                .spawn(move || {
                    let emit = Arc::new(move |e| events.push(e));
                    let out = olv_macro::run(&script, host, emit, stop, home);
                    *slot.lock().unwrap() = Some(out);
                });
            if let Err(e) = spawned {
                *done.lock().unwrap() = Some(Outcome::Failed {
                    error: format!("could not start: {e}"),
                    line: None,
                    ms: 0,
                });
            }
        }
        self.dry = None;
        self.run = Some(Run {
            stop,
            rows: Vec::new(),
            outcome: None,
            waiting: None,
            started: Instant::now(),
        });
        let ws = self.ws.clone();
        let name = self.name.clone();
        self._poll = Some(cx.spawn_in(window, async move |this, cx| loop {
            cx.background_executor().timer(io::TICK).await;
            let finished = done.lock().unwrap().take();
            let evs = events.drain();
            let last = finished.is_some();
            // Questions go to this tab; tabs and notices to the workspace,
            // which may focus this tab, so not from inside its update.
            let (ask, work): (Vec<_>, Vec<_>) = ui
                .drain()
                .into_iter()
                .partition(|c| matches!(c, UiCall::Prompt { .. } | UiCall::Confirm { .. }));
            for call in work {
                let _ = ws.update_in(cx, |w, window, cx| w.macro_ui_call(&name, call, window, cx));
            }
            let alive = this
                .update_in(cx, |this, window, cx| {
                    let grew = !evs.is_empty() || !ask.is_empty() || finished.is_some();
                    for e in evs {
                        this.apply(e);
                    }
                    if grew {
                        this.log_scroll.scroll_to_bottom();
                    }
                    for c in ask {
                        this.handle(c, window, cx);
                    }
                    if let Some(o) = finished {
                        this.finish(o, cx);
                    }
                    cx.notify();
                })
                .is_ok();
            if last || !alive {
                break;
            }
        }));
        cx.notify();
    }

    fn apply(&mut self, e: Event) {
        let Some(run) = &mut self.run else { return };
        match e {
            Event::Step {
                index: _,
                name,
                detail,
                line,
            } => run.rows.push(LogRow {
                name,
                detail,
                line,
                status: Status::Running,
                ms: 0,
                output: String::new(),
            }),
            Event::StepDone {
                status, ms, output, ..
            } => {
                if let Some(row) = run
                    .rows
                    .iter_mut()
                    .rev()
                    .find(|r| r.status == Status::Running)
                {
                    row.status = status;
                    row.ms = ms;
                    row.output = output;
                }
            }
            Event::Print(text) => run.rows.push(LogRow {
                name: "print",
                detail: text,
                line: None,
                status: Status::Ok,
                ms: 0,
                output: String::new(),
            }),
        }
    }

    fn handle(&mut self, call: UiCall, window: &mut Window, cx: &mut Context<Self>) {
        let me = cx.entity();
        match call {
            UiCall::Prompt {
                question,
                default,
                reply,
            } => {
                let input = cx.new(|cx| InputState::new(window, cx).default_value(default));
                input.update(cx, |s, cx| s.focus(window, cx));
                if let Some(run) = &mut self.run {
                    run.waiting = Some(Waiting::Prompt {
                        question,
                        input,
                        reply,
                    });
                }
                self.bring_to_front(&me, window, cx);
            }
            UiCall::Confirm {
                message,
                sql,
                expect,
                reply,
            } => {
                let name = expect.map(|n| {
                    let input = cx.new(|cx| {
                        InputState::new(window, cx).placeholder(format!("Type {n} to confirm"))
                    });
                    input.update(cx, |s, cx| s.focus(window, cx));
                    (n, input)
                });
                if name.is_none() {
                    self.focus.focus(window, cx);
                }
                if let Some(run) = &mut self.run {
                    run.waiting = Some(Waiting::Confirm {
                        message,
                        sql,
                        name,
                        reply,
                    });
                }
                self.bring_to_front(&me, window, cx);
            }
            // The workspace handles these (see the poll loop).
            UiCall::OpenTerminal { .. } | UiCall::OpenTab { .. } | UiCall::Notify(_) => {}
        }
    }

    /// The user's answer is needed: show this tab.
    fn bring_to_front(&self, me: &Entity<Self>, window: &mut Window, cx: &mut Context<Self>) {
        let id = me.entity_id();
        let _ = self.ws.update(cx, |w, cx| {
            if let Some(ix) = w.tab_index(id) {
                if ix != w.active_tab {
                    w.active_tab = ix;
                    cx.notify();
                }
            }
        });
        let _ = window;
    }

    fn finish(&mut self, outcome: Outcome, cx: &mut Context<Self>) {
        let name = self.name.clone();
        let Some(run) = &mut self.run else { return };
        run.waiting = None;
        // A step still "running" ended with the macro.
        let end = match &outcome {
            Outcome::Stopped { .. } => Status::Stopped,
            Outcome::Failed { .. } => Status::Failed,
            Outcome::Finished { .. } => Status::Ok,
        };
        for row in run.rows.iter_mut().filter(|r| r.status == Status::Running) {
            row.status = end;
        }
        let text = match &outcome {
            Outcome::Finished { ms } => format!("{name} finished in {}", secs(*ms)),
            Outcome::Stopped { ms } => format!("{name} stopped after {}", secs(*ms)),
            Outcome::Failed { error, line, .. } => match line {
                Some(l) => format!("{name} failed at line {l}: {error}"),
                None => format!("{name} failed: {error}"),
            },
        };
        run.outcome = Some(outcome.clone());
        if let Some(ws) = self.ws.upgrade() {
            ws.update(cx, |w, cx| w.macro_finished(&name, &outcome, text, cx));
        }
    }

    fn answer_prompt(&mut self, ok: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(run) = &mut self.run else { return };
        if let Some(Waiting::Prompt { input, reply, .. }) = run.waiting.take() {
            let answer = ok.then(|| input.read(cx).value().to_string());
            let _ = reply.send(answer);
        }
        // The question goes away: keys go back to the macro.
        self.focus_editor(window, cx);
        cx.notify();
    }

    fn answer_confirm(&mut self, ok: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(run) = &mut self.run else { return };
        if let Some(Waiting::Confirm { name, .. }) = &run.waiting {
            if ok {
                if let Some((n, input)) = name {
                    if input.read(cx).value().trim() != n {
                        return;
                    }
                }
            }
        }
        if let Some(Waiting::Confirm { reply, .. }) = run.waiting.take() {
            let _ = reply.send(ok);
        }
        self.focus_editor(window, cx);
        cx.notify();
    }

    fn confirm_action(&mut self, _: &ConfirmDanger, window: &mut Window, cx: &mut Context<Self>) {
        match self.run.as_ref().and_then(|r| r.waiting.as_ref()) {
            Some(Waiting::Prompt { .. }) => self.answer_prompt(true, window, cx),
            Some(Waiting::Confirm { .. }) => self.answer_confirm(true, window, cx),
            None => {}
        }
    }

    fn cancel_action(&mut self, _: &CancelDanger, window: &mut Window, cx: &mut Context<Self>) {
        match self.run.as_ref().and_then(|r| r.waiting.as_ref()) {
            Some(Waiting::Prompt { .. }) => self.answer_prompt(false, window, cx),
            Some(Waiting::Confirm { .. }) => self.answer_confirm(false, window, cx),
            None => {}
        }
    }

    fn run_action(&mut self, _: &RunStatement, window: &mut Window, cx: &mut Context<Self>) {
        self.start(window, cx);
    }

    fn run_all_action(&mut self, _: &RunScript, window: &mut Window, cx: &mut Context<Self>) {
        self.start(window, cx);
    }

    fn stop_action(&mut self, _: &CancelQuery, _: &mut Window, cx: &mut Context<Self>) {
        self.stop(cx);
    }

    /// Puts the editor's cursor on a (1-based) line.
    fn go_to_line(&mut self, line: usize, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).value().to_string();
        let offset = text
            .split_inclusive('\n')
            .take(line.saturating_sub(1))
            .map(str::len)
            .sum::<usize>();
        let at = position_of(&text, offset);
        self.editor.update(cx, |e, cx| {
            e.set_cursor_position(at, window, cx);
            e.focus(window, cx);
        });
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.running();
        let dirty = self.dirty(cx);
        let m = mod_key();
        h_flex()
            .h(px(40.))
            .px_3()
            .gap_2()
            .flex_shrink_0()
            .border_b_1()
            .border_color(colors::border())
            // The tab already names the macro: the file name stays quiet.
            .child(
                div()
                    .text_size(px(ts::SMALL))
                    .text_color(colors::text_muted())
                    .child(format!("{}.rhai", self.name)),
            )
            .when(dirty, |d| d.child(small_text("unsaved")))
            .when_some(self.save_error.clone(), |d, e| {
                d.child(div().text_color(colors::error_text()).child(e))
            })
            .child(div().flex_1())
            .child(
                button("macro-save")
                    .debug_selector(|| "macro-save".into())
                    .small()
                    .ghost()
                    .label("Save")
                    .tooltip(format!("Save the file ({m}+S)"))
                    .off(!dirty)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.save(cx);
                    })),
            )
            .child(
                button("macro-dry")
                    .debug_selector(|| "macro-dry".into())
                    .small()
                    .ghost()
                    .icon(icons::view())
                    .tooltip("List every step without running anything")
                    .off(running)
                    .on_click(cx.listener(|this, _, _, cx| this.dry_run(cx))),
            )
            .child(if running {
                button("macro-stop")
                    .debug_selector(|| "macro-stop".into())
                    .small()
                    .danger()
                    .icon(icons::stop())
                    .tooltip(format!("Stop the macro ({m}+.)"))
                    .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
            } else {
                button("macro-run")
                    .debug_selector(|| "macro-run".into())
                    .small()
                    .primary()
                    .icon(icons::play())
                    .tooltip(format!("Save and run ({m}+Enter)"))
                    .on_click(cx.listener(|this, _, window, cx| this.start(window, cx)))
            })
    }

    /// The run log, drawn by the workspace in the common bottom panel, with
    /// the same header height and hide button as Results.
    pub(crate) fn render_log(&self, cx: &mut Context<Self>) -> AnyElement {
        let header = |title: String, status: Option<AnyElement>| {
            h_flex()
                .h(px(34.))
                .pl_3()
                .pr_2()
                .gap_2()
                .flex_shrink_0()
                .border_b_1()
                .border_color(colors::border())
                .child(div().font_weight(FontWeight::MEDIUM).child(title))
                .children(status)
                .child(div().flex_1())
                .child(
                    button("macro-log-hide")
                        .debug_selector(|| "macro-log-hide".into())
                        .ghost()
                        .small()
                        .icon(icons::chevron_down())
                        .tooltip(format!("Hide panel ({}+J)", mod_key()))
                        .on_click(|_, window, cx| {
                            window.dispatch_action(Box::new(crate::actions::ToggleOutputPanel), cx)
                        }),
                )
        };
        if let Some(dry) = &self.dry {
            let body = match dry {
                Err(e) => v_flex().p_3().child(
                    h_flex()
                        .gap_2()
                        .text_color(colors::error_text())
                        .child(icons::error())
                        .child(format!("The script has an error, {e}")),
                ),
                Ok(steps) if steps.is_empty() => v_flex()
                    .p_3()
                    .child(small_text("No steps: the macro would do nothing.")),
                Ok(steps) => {
                    let mut list = v_flex().py_1();
                    for (i, s) in steps.iter().enumerate() {
                        let risky = matches!(s.kind, StepKind::Write | StepKind::MayWrite);
                        let line = s.line;
                        list = list.child(
                            h_flex()
                                .id(("dry", i))
                                .debug_selector(move || format!("dry-step-{i}"))
                                .h(px(28.))
                                .px_3()
                                .gap_3()
                                .cursor_pointer()
                                .hover(|d| d.bg(colors::bg_elevated()))
                                .child(line_no(line))
                                .child(step_name(&s.name))
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .w(px(72.))
                                        .text_size(px(ts::SMALL))
                                        .text_color(if risky {
                                            colors::warn()
                                        } else {
                                            colors::text_muted()
                                        })
                                        .child(s.kind.word()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(crate::fonts::mono())
                                        .text_size(px(ts::MONO))
                                        .text_color(colors::text_soft())
                                        .child(s.detail.clone()),
                                )
                                .on_click(
                                    cx.listener(move |this, _, w, cx| this.go_to_line(line, w, cx)),
                                ),
                        );
                    }
                    list
                }
            };
            let n = dry.as_ref().map(|s| s.len()).unwrap_or(0);
            let writes = dry
                .as_ref()
                .map(|s| {
                    s.iter()
                        .filter(|s| matches!(s.kind, StepKind::Write | StepKind::MayWrite))
                        .count()
                })
                .unwrap_or(0);
            let title = match (dry.is_ok(), writes) {
                (false, _) => "Dry run".to_string(),
                (true, 0) => format!("Dry run: {n} step{}, nothing ran", plural(n)),
                (true, w) => format!("Dry run: {n} step{}, {w} may write, nothing ran", plural(n)),
            };
            return v_flex()
                .size_full()
                .child(header(title, None))
                .child(
                    div()
                        .id("macro-log")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scrollbar()
                        .child(body),
                )
                .into_any_element();
        }
        let Some(run) = &self.run else {
            let m = mod_key();
            return v_flex()
                .size_full()
                .child(header("Run log".into(), None))
                .child(v_flex().p_3().gap_1().child(small_text(format!(
                    "Run ({m}+Enter) shows each step here with its time and output. \
                     Dry run lists the steps without running them."
                ))))
                .into_any_element();
        };
        let status = match &run.outcome {
            None => status_chip(
                Status::Running,
                format!(
                    "running · {}",
                    secs(run.started.elapsed().as_millis() as u64)
                ),
            ),
            Some(Outcome::Finished { ms }) => {
                status_chip(Status::Ok, format!("finished in {}", secs(*ms)))
            }
            Some(Outcome::Stopped { ms }) => {
                status_chip(Status::Stopped, format!("stopped after {}", secs(*ms)))
            }
            Some(Outcome::Failed { line, .. }) => status_chip(
                Status::Failed,
                match line {
                    Some(l) => format!("failed at line {l}"),
                    None => "failed".into(),
                },
            ),
        };
        let mut list = v_flex().py_1();
        for (i, r) in run.rows.iter().enumerate() {
            let line = r.line;
            list = list.child(
                h_flex()
                    .id(("step", i))
                    .debug_selector(move || format!("macro-step-{i}"))
                    .min_h(px(28.))
                    .px_3()
                    .gap_3()
                    .when_some(line, |d, l| {
                        d.cursor_pointer()
                            .hover(|d| d.bg(colors::bg_elevated()))
                            .on_click(cx.listener(move |this, _, w, cx| this.go_to_line(l, w, cx)))
                    })
                    .child(status_word(r.status))
                    .child(line_no(r.line.unwrap_or(0)))
                    .child(step_name(r.name))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(crate::fonts::mono())
                            .text_size(px(ts::MONO))
                            .text_color(colors::text_soft())
                            .child(r.detail.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_1()
                            .max_w(px(320.))
                            .truncate()
                            .text_size(px(ts::SMALL))
                            .text_color(if r.status == Status::Failed {
                                colors::error_text()
                            } else {
                                colors::text_muted()
                            })
                            .child(r.output.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(px(56.))
                            .text_right()
                            .text_size(px(ts::SMALL))
                            .text_color(colors::text_muted())
                            .when(r.name != "print" && r.status != Status::Running, |d| {
                                d.child(secs(r.ms))
                            }),
                    ),
            );
        }
        if let Some(Outcome::Failed { error, .. }) = &run.outcome {
            list = list.child(
                h_flex()
                    .debug_selector(|| "macro-error".into())
                    .px_3()
                    .py_1()
                    .gap_2()
                    .text_color(colors::error_text())
                    .child(icons::error())
                    .child(error.clone()),
            );
        }
        let waiting = run.waiting.as_ref().map(|w| self.render_waiting(w, cx));
        v_flex()
            .size_full()
            .child(header("Run log".into(), Some(status)))
            .child(
                div()
                    .id("macro-log")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.log_scroll)
                    .child(list),
            )
            .children(waiting)
            .into_any_element()
    }

    fn render_waiting(&self, w: &Waiting, cx: &mut Context<Self>) -> AnyElement {
        match w {
            Waiting::Prompt {
                question, input, ..
            } => h_flex()
                .debug_selector(|| "macro-prompt".into())
                .key_context("DangerGuard")
                .on_action(cx.listener(Self::confirm_action))
                .on_action(cx.listener(Self::cancel_action))
                .flex_shrink_0()
                .m_2()
                .p_3()
                .gap_2()
                .rounded(px(8.))
                .bg(colors::accent_soft())
                .border_1()
                .border_color(colors::accent())
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .child(question.clone()),
                )
                .child(div().w(px(260.)).child(Input::new(input).small()))
                .child(
                    button("prompt-ok")
                        .small()
                        .primary()
                        .label("OK")
                        .on_click(cx.listener(|this, _, w, cx| this.answer_prompt(true, w, cx))),
                )
                .child(
                    button("prompt-cancel")
                        .small()
                        .label("Stop macro")
                        .on_click(cx.listener(|this, _, w, cx| this.answer_prompt(false, w, cx))),
                )
                .child(small_text("Enter answers, Esc stops the macro."))
                .into_any_element(),
            Waiting::Confirm {
                message, sql, name, ..
            } => {
                let typed_ok = name
                    .as_ref()
                    .is_none_or(|(n, input)| input.read(cx).value().trim() == n);
                v_flex()
                    .debug_selector(|| "macro-confirm".into())
                    .key_context("DangerGuard")
                    .track_focus(&self.focus)
                    .on_action(cx.listener(Self::confirm_action))
                    .on_action(cx.listener(Self::cancel_action))
                    .flex_shrink_0()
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
                            .child(div().text_color(colors::error_text()).child(icons::warning()))
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(message.clone())),
                    )
                    .child(
                        div()
                            .font_family(crate::fonts::mono())
                            .text_size(px(ts::MONO))
                            .text_color(colors::text_soft())
                            .truncate()
                            .child(sql.clone()),
                    )
                    .when_some(name.as_ref(), |d, (_, input)| {
                        d.child(div().w(px(320.)).child(Input::new(input).small()))
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                button("confirm-stop")
                                    .small()
                                    .label("Stop macro")
                                    .on_click(cx.listener(|this, _, w, cx| this.answer_confirm(false, w, cx))),
                            )
                            .child(
                                button("confirm-run")
                                    .debug_selector(|| "macro-confirm-run".into())
                                    .small()
                                    .danger()
                                    .label("Run it")
                                    .off(!typed_ok)
                                    .on_click(cx.listener(|this, _, w, cx| this.answer_confirm(true, w, cx))),
                            )
                            .child(small_text(if name.is_some() {
                                "Nothing has run yet. Type the name, then Enter runs it. Esc stops the macro."
                            } else {
                                "Nothing has run yet. Enter runs it, Esc stops the macro."
                            })),
                    )
                    .into_any_element()
            }
        }
    }
}

/// "ctrl-alt-1" as the app writes shortcuts: "Ctrl+Alt+1".
pub(crate) fn key_label(keys: &str) -> String {
    keys.split_whitespace()
        .map(|stroke| {
            let mut parts: Vec<&str> = stroke.split('-').collect();
            // "ctrl--" is Ctrl and the minus key.
            if stroke.ends_with("--") {
                parts.truncate(parts.len() - 2);
                parts.push("-");
            }
            parts
                .iter()
                .map(|p| match *p {
                    "ctrl" => "Ctrl".to_owned(),
                    "alt" => "Alt".to_owned(),
                    "shift" => "Shift".to_owned(),
                    "cmd" | "super" | "win" => "Win".to_owned(),
                    k => {
                        let mut c = k.chars();
                        match c.next() {
                            Some(f) => f.to_uppercase().chain(c).collect(),
                            None => String::new(),
                        }
                    }
                })
                .collect::<Vec<_>>()
                .join("+")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

fn secs(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{:.1} s", ms as f64 / 1000.)
    }
}

fn line_no(line: usize) -> Div {
    div()
        .flex_shrink_0()
        .w(px(28.))
        .text_right()
        .text_size(px(ts::SMALL))
        .text_color(colors::text_muted())
        .when(line > 0, |d| d.child(line.to_string()))
}

fn step_name(name: &str) -> Div {
    div()
        .flex_shrink_0()
        .w(px(104.))
        .font_family(crate::fonts::mono())
        .text_size(px(ts::MONO))
        .child(name.to_owned())
}

/// Status as icon, word and colour (design rules).
fn status_parts(s: Status) -> (Icon, &'static str, Rgba) {
    match s {
        Status::Running => (icons::spinner(), "running", colors::text_muted()),
        Status::Ok => (icons::ok_mark(), "ok", colors::ok_text()),
        Status::Failed => (icons::error(), "failed", colors::error_text()),
        Status::Stopped => (icons::stopped(), "stopped", colors::warn()),
    }
}

fn status_word(s: Status) -> Div {
    let (icon, word, color) = status_parts(s);
    h_flex()
        .flex_shrink_0()
        .w(px(84.))
        .gap_1()
        .text_size(px(ts::SMALL))
        .text_color(color)
        .child(icon.size(px(14.)))
        .child(word)
}

/// Status for a list row: icon and word, no fixed width.
fn status_compact(s: Status) -> Div {
    let (icon, word, color) = status_parts(s);
    h_flex()
        .flex_shrink_0()
        .gap_1()
        .text_size(px(ts::SMALL))
        .text_color(color)
        .child(icon.size(px(14.)))
        .child(word)
}

fn status_chip(s: Status, text: String) -> AnyElement {
    let (icon, _, color) = status_parts(s);
    h_flex()
        .debug_selector(|| "macro-status".into())
        .gap_1()
        .text_size(px(ts::SMALL))
        .text_color(color)
        .child(icon.size(px(14.)))
        .child(text)
        .into_any_element()
}

impl Drop for MacroView {
    /// A closed tab (or a workspace switch) stops its macro.
    fn drop(&mut self) {
        if let Some(run) = &self.run {
            run.stop.stop();
        }
    }
}

impl Render for MacroView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .key_context("MacroView")
            .on_action(cx.listener(Self::run_action))
            .on_action(cx.listener(Self::run_all_action))
            .on_action(cx.listener(Self::stop_action))
            .on_action(cx.listener(Self::save_action))
            .on_action(cx.listener(Self::confirm_action))
            .on_action(cx.listener(Self::cancel_action))
            .child(self.render_toolbar(cx))
            // The run log lives in the common bottom panel (Workspace::render_output).
            .child(
                div()
                    .debug_selector(|| "macro-editor".into())
                    .flex_1()
                    .min_h_0()
                    .child(Editor::new(&self.editor).h_full().bordered(false)),
            )
    }
}

// ---- the workspace side ---------------------------------------------------------------

impl Workspace {
    pub(crate) fn macro_host_parts(&self) -> HostParts {
        HostParts {
            configs: self.store.all().to_vec(),
            secrets: self.secrets.clone(),
            pool: self.ssh_pool.clone(),
            known_hosts: self.known_hosts.clone(),
        }
    }

    /// Reads the macros folder again (after a save, a new macro, opening
    /// the page) and binds each macro's shortcut.
    pub(crate) fn refresh_macros(&mut self, cx: &mut Context<Self>) {
        self.macro_list = olv_macro::list(&self.macros_dir);
        let mut bindings = Vec::new();
        let mut bad = Vec::new();
        for m in &self.macro_list {
            let Some(key) = &m.meta.key else { continue };
            let pair = (key.clone(), m.name.clone());
            if self.macro_keys.contains(&pair) {
                continue;
            }
            let action = Box::new(RunMacro {
                name: m.name.clone(),
            });
            match KeyBinding::load(key, action, None, false, None, cx) {
                Ok(b) => {
                    bindings.push(b);
                    self.macro_keys.push(pair);
                }
                Err(_) => bad.push(format!(
                    "Macro {}: \"{key}\" is not a shortcut (try ctrl-alt-1).",
                    m.name
                )),
            }
        }
        for b in bad {
            self.info(Level::Warning, b);
        }
        if !bindings.is_empty() {
            cx.bind_keys(bindings);
        }
        cx.notify();
    }

    fn macro_path(&self, name: &str) -> Option<PathBuf> {
        self.macro_list
            .iter()
            .find(|m| m.name == name)
            .or_else(|| {
                self.macro_list
                    .iter()
                    .find(|m| m.name.eq_ignore_ascii_case(name))
            })
            .map(|m| m.path.clone())
    }

    /// The open tab for a macro file, or a new one (in front when `front`).
    pub(crate) fn macro_tab(
        &mut self,
        path: PathBuf,
        front: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<MacroView> {
        let found = self
            .tabs
            .iter()
            .position(|t| matches!(t, MainTab::Macro(m) if m.read(cx).path == path));
        let ix = match found {
            Some(ix) => ix,
            None => {
                let ws = cx.entity().downgrade();
                let view = cx.new(|cx| MacroView::open(path, ws, window, cx));
                cx.observe(&view, |_, _, cx| cx.notify()).detach();
                let at = (self.active_tab + 1).min(self.tabs.len());
                self.tabs.insert(at, MainTab::Macro(view));
                if !front && at <= self.active_tab {
                    self.active_tab += 1;
                }
                at
            }
        };
        if front {
            self.activate_tab(ix, window, cx);
        }
        match &self.tabs[ix] {
            MainTab::Macro(m) => m.clone(),
            _ => unreachable!("just found or made"),
        }
    }

    pub(crate) fn open_macro(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_macros(cx);
        match self.macro_path(name) {
            Some(p) => {
                self.macro_tab(p, true, window, cx);
            }
            None => self.say_in_messages(Level::Warning, format!("No macro named {name}."), cx),
        }
    }

    /// Runs a macro by name: its tab opens (in front unless `quiet`) and
    /// shows the run log.
    pub(crate) fn run_macro_named(
        &mut self,
        name: &str,
        dry: bool,
        quiet: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_macros(cx);
        let Some(path) = self.macro_path(name) else {
            return self.say_in_messages(Level::Warning, format!("No macro named {name}."), cx);
        };
        let view = self.macro_tab(path, !quiet, window, cx);
        let parts = self.macro_host_parts();
        view.update(cx, |v, cx| {
            if dry {
                v.dry_run(cx)
            } else if v.running() {
                // Already running: show it, do not start a second.
            } else {
                v.start_with(parts, window, cx)
            }
        });
    }

    pub(crate) fn run_macro_action(
        &mut self,
        a: &RunMacro,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_macro_named(&a.name.clone(), false, false, window, cx);
    }

    pub(crate) fn dry_run_macro_action(
        &mut self,
        a: &DryRunMacro,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_macro_named(&a.name.clone(), true, false, window, cx);
    }

    /// Ctrl+Shift+R: the palette, narrowed to macros.
    pub(crate) fn pick_macro_action(
        &mut self,
        _: &PickMacro,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.palette.is_none() {
            self.open_palette(&OpenCommandPalette, window, cx);
        }
        if let Some(p) = &self.palette {
            p.input
                .update(cx, |s, cx| s.set_value("run macro ", window, cx));
        }
    }

    /// A new macro file from the template, opened in a tab.
    pub(crate) fn new_macro_action(
        &mut self,
        _: &NewMacro,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_macros(cx);
        let taken = |n: &str| {
            self.macro_list
                .iter()
                .any(|m| m.name.eq_ignore_ascii_case(n))
        };
        let mut n = 1;
        let name = loop {
            let name = if n == 1 {
                "new-macro".to_string()
            } else {
                format!("new-macro-{n}")
            };
            if !taken(&name) {
                break name;
            }
            n += 1;
        };
        let connection = self
            .doc
            .active
            .and_then(|id| self.store.get(id))
            .map(|c| c.name.clone());
        let path = self.macros_dir.join(format!("{name}.rhai"));
        let written = std::fs::create_dir_all(&self.macros_dir)
            .and_then(|_| std::fs::write(&path, olv_macro::template_for(connection.as_deref())));
        if let Err(e) = written {
            return self.say_in_messages(
                Level::Error,
                format!("Could not create {}: {e}", path.display()),
                cx,
            );
        }
        self.refresh_macros(cx);
        let view = self.macro_tab(path, true, window, cx);
        view.update(cx, |v, cx| v.focus_editor(window, cx));
    }

    pub(crate) fn show_macros_action(
        &mut self,
        _: &ShowMacros,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_macros(cx);
        self.show_page(SideView::Macros, cx);
    }

    /// A macro step that needs the window: a terminal, a results tab, a
    /// notice. Called by the macro tab's poll loop, never from inside the
    /// macro tab's own update (the workspace may focus that tab).
    pub(crate) fn macro_ui_call(
        &mut self,
        macro_name: &str,
        call: UiCall,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match call {
            UiCall::OpenTerminal { name, reply } => {
                let _ = reply.send(self.macro_open_terminal(&name, window, cx));
            }
            UiCall::OpenTab { rows, title, reply } => {
                let title = if title.is_empty() {
                    format!("{macro_name} result")
                } else {
                    title
                };
                self.macro_open_tab(&rows, title, window, cx);
                let _ = reply.send(Ok(()));
            }
            UiCall::Notify(text) => self.show_toast(format!("{macro_name}: {text}"), window, cx),
            UiCall::Prompt { .. } | UiCall::Confirm { .. } => {}
        }
    }

    /// `open_terminal` in a macro: a tab like the user's own.
    pub(crate) fn macro_open_terminal(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(TermId, olv_term::Tap), String> {
        let front = self.tab_id(self.active_tab);
        let before: HashSet<EntityId> = (0..self.tabs.len())
            .filter_map(|i| self.tab_id(i))
            .collect();
        if name == "local" {
            self.new_terminal(&NewTerminal, window, cx);
        } else {
            let id = self
                .store
                .all()
                .iter()
                .find(|c| c.name == name && c.engine == Engine::Ssh)
                .map(|c| c.id)
                .ok_or_else(|| format!("no SSH host is named \"{name}\""))?;
            self.open_ssh_terminal(id, window, cx);
        }
        // The tab that was in front stays there; the terminal opens beside it.
        let view = self
            .tabs
            .iter()
            .find_map(|t| match t {
                MainTab::Terminal(v) if !before.contains(&v.entity_id()) => Some(v.clone()),
                _ => None,
            })
            .ok_or("the terminal did not open")?;
        self.refront(front, window, cx);
        let tap = view
            .read(cx)
            .tap()
            .ok_or_else(|| format!("the terminal for {name} could not start"))?;
        let id = view.entity_id().as_u64();
        Ok((
            TermId {
                id,
                name: name.to_owned(),
            },
            tap,
        ))
    }

    /// `open_tab` in a macro: the rows in a new SQL tab's grid, not run.
    pub(crate) fn macro_open_tab(
        &mut self,
        rows: &Rows,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let front = self.tab_id(self.active_tab);
        let text = format!("-- {title}: {} rows from a macro\n", rows.0.rows.len());
        self.open_query_tab(None, &text, window, cx);
        self.doc.title = title;
        let set = olv_grid::ResultSet {
            columns: rows.0.columns.clone(),
            rows: std::sync::Arc::new(rows.0.rows.clone()),
        };
        let n = set.rows.len() as u64;
        self.doc.table.update(cx, |t, cx| {
            t.delegate_mut().load(set);
            t.refresh(cx);
        });
        self.doc.run = RunState::Done(Summary {
            rows: n,
            ..Default::default()
        });
        self.doc.output_tab = OutputTab::Results;
        self.show_output = true;
        // Back to the macro and its run log; the new tab waits beside it.
        self.refront(front, window, cx);
        cx.notify();
    }

    /// Puts the tab that was in front back in front.
    fn refront(&mut self, front: Option<EntityId>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = front.and_then(|id| self.tab_index(id)) {
            if ix != self.active_tab {
                self.activate_tab(ix, window, cx);
            }
        }
    }

    /// `notify` in a macro, and a macro's end: a notice that goes by itself.
    pub(crate) fn show_toast(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.info(Level::Info, text.clone());
        self.toast_gen += 1;
        let gen = self.toast_gen;
        self.toast = Some(text);
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(TOAST_FOR).await;
            let _ = this.update(cx, |this, cx| {
                if this.toast_gen == gen {
                    this.toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn macro_finished(
        &mut self,
        name: &str,
        outcome: &Outcome,
        text: String,
        cx: &mut Context<Self>,
    ) {
        let level = match outcome {
            Outcome::Finished { .. } => Level::Info,
            Outcome::Stopped { .. } => Level::Warning,
            Outcome::Failed { .. } => Level::Error,
        };
        self.macro_status.insert(
            name.to_owned(),
            match outcome {
                Outcome::Finished { .. } => Status::Ok,
                Outcome::Stopped { .. } => Status::Stopped,
                Outcome::Failed { .. } => Status::Failed,
            },
        );
        self.info(level, text.clone());
        self.toast_gen += 1;
        let gen = self.toast_gen;
        self.toast = Some(text);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TOAST_FOR).await;
            let _ = this.update(cx, |this, cx| {
                if this.toast_gen == gen {
                    this.toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// After a connection connects: macros with `on_connect: <its name>`.
    pub(crate) fn macros_on_connect(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.macro_list.is_empty() {
            return;
        }
        let due: Vec<String> = self
            .macro_list
            .iter()
            .filter(|m| {
                m.meta
                    .on_connect
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(name))
            })
            .map(|m| m.name.clone())
            .collect();
        for m in due {
            self.run_macro_named(&m, false, true, window, cx);
        }
    }

    /// The toast in the bottom right corner.
    pub(crate) fn render_toast(&self) -> Option<AnyElement> {
        let text = self.toast.clone()?;
        Some(
            div()
                .absolute()
                .right(px(16.))
                .bottom(px(40.))
                .child(
                    h_flex()
                        .debug_selector(|| "toast".into())
                        .max_w(px(420.))
                        .px_3()
                        .py_2()
                        .gap_2()
                        .rounded(px(8.))
                        .bg(colors::bg_elevated())
                        .border_1()
                        .border_color(colors::border())
                        .shadow_lg()
                        .items_start()
                        .child(
                            div()
                                .flex_shrink_0()
                                .pt(px(2.))
                                .text_color(colors::accent())
                                .child(icons::macros()),
                        )
                        // Wraps inside the 420 px card; a long error never
                        // runs past the window's edge.
                        .child(div().flex_1().min_w_0().child(text)),
                )
                .into_any_element(),
        )
    }

    /// The Macros page: every macro file, with Run, Dry run and Edit.
    pub(crate) fn render_macros_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let m = mod_key();
        let mut list = v_flex().gap_px();
        for (i, mac) in self.macro_list.iter().enumerate() {
            let name = mac.name.clone();
            let status = self.macro_status.get(&mac.name).copied();
            let running = self.tabs.iter().any(|t| {
                matches!(t, MainTab::Macro(v) if v.read(cx).name == mac.name && v.read(cx).running())
            });
            let (n1, n2, n3) = (name.clone(), name.clone(), name.clone());
            list = list.child(
                h_flex()
                    .id(("macro", i))
                    .debug_selector(move || format!("macro-row-{i}"))
                    .group("macro-row")
                    .min_h(px(44.))
                    .px_2()
                    .gap_2()
                    .rounded(px(6.))
                    .cursor_pointer()
                    .hover(|d| d.bg(colors::bg_elevated()))
                    .on_click(cx.listener(move |this, _, w, cx| this.open_macro(&n1, w, cx)))
                    .child(
                        div()
                            .text_color(colors::text_muted())
                            .child(icons::macros()),
                    )
                    .relative()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        div().flex_1().min_w_0().truncate().child(mac.name.clone()),
                                    )
                                    .children(match (running, status) {
                                        (true, _) => Some(status_compact(Status::Running)),
                                        (false, Some(s)) => Some(status_compact(s)),
                                        _ => None,
                                    }),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .text_size(px(ts::SMALL))
                                    .text_color(colors::text_muted())
                                    .child(
                                        div().flex_1().min_w_0().truncate().child(
                                            mac.meta.description.clone().unwrap_or_default(),
                                        ),
                                    )
                                    .when_some(mac.meta.key.as_deref().map(key_label), |d, k| {
                                        d.child(div().flex_shrink_0().child(k))
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .absolute()
                            .right(px(4.))
                            .top_0()
                            .bottom_0()
                            .px_1()
                            .gap_1()
                            .bg(colors::bg_elevated())
                            .invisible()
                            .group_hover("macro-row", |d| d.visible())
                            .child(
                                button(("macro-run-row", i))
                                    .xsmall()
                                    .ghost()
                                    .icon(icons::play())
                                    .tooltip("Run")
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        cx.stop_propagation();
                                        this.run_macro_named(&n2, false, false, w, cx)
                                    })),
                            )
                            .child(
                                button(("macro-dry-row", i))
                                    .xsmall()
                                    .ghost()
                                    .icon(icons::view())
                                    .tooltip("Dry run: list the steps, run nothing")
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        cx.stop_propagation();
                                        this.run_macro_named(&n3, true, false, w, cx)
                                    })),
                            ),
                    ),
            );
        }
        let empty = self.macro_list.is_empty();
        v_flex()
            .size_full()
            .child(pages::page_header(
                "Macros",
                Some(
                    button("macro-new")
                        .debug_selector(|| "macro-new".into())
                        .xsmall()
                        .ghost()
                        .icon(icons::plus())
                        .tooltip("New macro")
                        .on_click(
                            cx.listener(|this, _, w, cx| this.new_macro_action(&NewMacro, w, cx)),
                        )
                        .into_any_element(),
                ),
            ))
            .child(
                div()
                    .id("macros-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .px_2()
                    .child(list)
                    .when(empty, |d| {
                        d.child(v_flex().px_2().py_2().gap_2().child(small_text(format!(
                            "A macro is a short script that runs SQL and terminal commands \
                             step by step. Make one with the + button above, run any with {m}+Shift+R."
                        ))))
                    }),
            )
            .child({
                let dir = self.macros_dir.clone();
                h_flex()
                    .px_2()
                    .py_1()
                    .border_t_1()
                    .border_color(colors::border())
                    .child(
                        button("macro-folder")
                            .debug_selector(|| "macro-folder".into())
                            .xsmall()
                            .ghost()
                            .icon(icons::folder())
                            .label("Show the macros folder")
                            .tooltip(dir.display().to_string())
                            .on_click(move |_, _, cx| {
                                let _ = std::fs::create_dir_all(&dir);
                                cx.reveal_path(&dir)
                            }),
                    )
            })
            .into_any_element()
    }
}

/// How long a notice stays.
pub(crate) const TOAST_FOR: Duration = Duration::from_secs(6);
