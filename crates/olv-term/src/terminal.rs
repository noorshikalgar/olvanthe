use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::tty;
use alacritty_terminal::vte::ansi::Processor;

use crate::{Palette, Snapshot};

/// Lines kept above the screen.
pub const SCROLLBACK: usize = 10_000;

#[derive(Debug, thiserror::Error)]
pub enum TermError {
    #[error("could not start {program}: {source}")]
    Spawn {
        program: String,
        source: std::io::Error,
    },
}

/// Things the terminal reports to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TermEvent {
    Title(String),
    /// The program ended, with its exit code when known.
    Exited(Option<i32>),
    Bell,
}

pub struct SpawnOptions {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Extra environment, e.g. `PGPASSWORD` for `psql`.
    pub env: HashMap<String, String>,
    pub cols: u16,
    pub rows: u16,
}

/// Shows the variable names but never their values: `env` can hold
/// passwords (e.g. `PGPASSWORD`).
impl std::fmt::Debug for SpawnOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut keys: Vec<&String> = self.env.keys().collect();
        keys.sort();
        f.debug_struct("SpawnOptions")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env", &keys)
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .finish()
    }
}

impl SpawnOptions {
    pub fn new(program: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
            cwd: None,
            env: HashMap::new(),
            cols: 120,
            rows: 32,
        }
    }
}

/// The user's shell: PowerShell 7 if installed, else Windows PowerShell; on
/// macOS and Linux, `$SHELL` as a login shell.
pub fn default_shell() -> (String, Vec<String>) {
    if cfg!(windows) {
        let pwsh = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).any(|d| d.join("pwsh.exe").is_file()))
            .unwrap_or(false);
        let program = if pwsh { "pwsh.exe" } else { "powershell.exe" };
        (program.into(), vec!["-NoLogo".into()])
    } else {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into());
        (shell, vec!["-l".into()])
    }
}

#[derive(Clone, Copy)]
struct Size {
    cols: usize,
    rows: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// Input for a remote program (an SSH shell): what the user typed, or a new size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteInput {
    Bytes(Vec<u8>),
    Resize { cols: u16, rows: u16 },
}

/// Where keys and resizes go.
#[derive(Clone)]
enum Sink {
    /// A local PTY, driven by alacritty's event loop thread.
    Local(EventLoopSender),
    /// A remote program; the app's SSH task reads these.
    Remote(tokio::sync::mpsc::UnboundedSender<RemoteInput>),
}

impl Sink {
    fn send_bytes(&self, bytes: Cow<'static, [u8]>) {
        match self {
            Sink::Local(s) => {
                let _ = s.send(Msg::Input(bytes));
            }
            Sink::Remote(s) => {
                let _ = s.send(RemoteInput::Bytes(bytes.into_owned()));
            }
        }
    }
}

/// Receives events from the parser.
#[derive(Clone)]
struct Listener {
    events: Arc<Mutex<Vec<TermEvent>>>,
    dirty: Arc<AtomicBool>,
    /// Set right after the terminal is wired up, so replies (e.g. to a
    /// cursor-position query) can be written back to the program.
    sender: Arc<OnceLock<Sink>>,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        match event {
            Event::Wakeup => self.dirty.store(true, Ordering::Release),
            Event::Title(t) => self.events.lock().unwrap().push(TermEvent::Title(t)),
            Event::Bell => self.events.lock().unwrap().push(TermEvent::Bell),
            Event::ChildExit(status) => {
                self.events
                    .lock()
                    .unwrap()
                    .push(TermEvent::Exited(status.code()));
                self.dirty.store(true, Ordering::Release);
            }
            Event::PtyWrite(text) => {
                if let Some(s) = self.sender.get() {
                    s.send_bytes(Cow::Owned(text.into_bytes()));
                }
            }
            _ => {}
        }
    }
}

/// A program running on a PTY (or over SSH), with its screen state.
pub struct Terminal {
    term: Arc<FairMutex<Term<Listener>>>,
    sink: Sink,
    listener: Listener,
    size: Size,
    exited: bool,
}

/// The output side of a remote terminal: the SSH task feeds received bytes
/// here, and they go through the same parser a local PTY uses.
#[derive(Clone)]
pub struct RemoteFeed {
    term: Arc<FairMutex<Term<Listener>>>,
    parser: Arc<Mutex<Processor>>,
    listener: Listener,
}

impl RemoteFeed {
    pub fn feed(&self, bytes: &[u8]) {
        let mut parser = self.parser.lock().unwrap();
        let mut term = self.term.lock();
        parser.advance(&mut *term, bytes);
        self.listener.dirty.store(true, Ordering::Release);
    }

    /// The remote program ended (or the connection dropped).
    pub fn exited(&self, code: Option<i32>) {
        self.listener
            .events
            .lock()
            .unwrap()
            .push(TermEvent::Exited(code));
        self.listener.dirty.store(true, Ordering::Release);
    }
}

fn new_term(size: Size) -> (Arc<FairMutex<Term<Listener>>>, Listener) {
    let listener = Listener {
        events: Arc::new(Mutex::new(Vec::new())),
        dirty: Arc::new(AtomicBool::new(true)),
        sender: Arc::new(OnceLock::new()),
    };
    let config = Config {
        scrolling_history: SCROLLBACK,
        ..Config::default()
    };
    (
        Arc::new(FairMutex::new(Term::new(config, &size, listener.clone()))),
        listener,
    )
}

impl Terminal {
    /// A terminal for a remote program. Feed its output to the returned
    /// [`RemoteFeed`]; send what arrives on the receiver to the program.
    pub fn remote(
        cols: u16,
        rows: u16,
    ) -> (
        Self,
        RemoteFeed,
        tokio::sync::mpsc::UnboundedReceiver<RemoteInput>,
    ) {
        let size = Size {
            cols: cols.max(2) as usize,
            rows: rows.max(2) as usize,
        };
        let (term, listener) = new_term(size);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = Sink::Remote(tx);
        let _ = listener.sender.set(sink.clone());
        let feed = RemoteFeed {
            term: term.clone(),
            parser: Arc::new(Mutex::new(Processor::new())),
            listener: listener.clone(),
        };
        let t = Self {
            term,
            sink,
            listener,
            size,
            exited: false,
        };
        (t, feed, rx)
    }

    pub fn spawn(opts: SpawnOptions) -> Result<Self, TermError> {
        let size = Size {
            cols: opts.cols.max(2) as usize,
            rows: opts.rows.max(2) as usize,
        };
        let (term, listener) = new_term(size);

        let mut env = opts.env.clone();
        env.insert("TERM".into(), "xterm-256color".into());
        env.insert("COLORTERM".into(), "truecolor".into());
        env.insert("TERM_PROGRAM".into(), "Olvanthe".into());
        let pty_opts = tty::Options {
            shell: Some(tty::Shell::new(opts.program.clone(), opts.args.clone())),
            working_directory: opts.cwd.clone(),
            drain_on_exit: true,
            env,
            #[cfg(windows)]
            escape_args: true,
        };
        let spawn_err = |source| TermError::Spawn {
            program: opts.program.clone(),
            source,
        };
        let pty = tty::new(&pty_opts, window_size(size), 0).map_err(spawn_err)?;
        let event_loop =
            EventLoop::new(term.clone(), listener.clone(), pty, true, false).map_err(spawn_err)?;
        let sink = Sink::Local(event_loop.channel());
        let _ = listener.sender.set(sink.clone());
        event_loop.spawn();

        Ok(Self {
            term,
            sink,
            listener,
            size,
            exited: false,
        })
    }

    pub fn cols(&self) -> usize {
        self.size.cols
    }

    pub fn rows(&self) -> usize {
        self.size.rows
    }

    /// Sends bytes to the program (keys, pasted text).
    pub fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        // Typing snaps the view back to the live screen and ends a
        // selection, as in other terminals.
        {
            let mut term = self.term.lock();
            term.scroll_display(Scroll::Bottom);
            if term.selection.take().is_some() {
                self.listener.dirty.store(true, Ordering::Release);
            }
        }
        self.sink.send_bytes(bytes.into());
    }

    /// Pastes text, wrapped in bracketed-paste markers when the program asked
    /// for them, so a shell does not run each pasted line on its own.
    pub fn paste(&self, text: &str) {
        let bracketed = self.term.lock().mode().contains(TermMode::BRACKETED_PASTE);
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        let bytes = if bracketed {
            format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', ""))
        } else {
            text
        };
        self.write(bytes.into_bytes());
    }

    /// True when the program asked for pasted text to be marked, so a
    /// pasted line break does not run anything by itself.
    pub fn bracketed_paste(&self) -> bool {
        self.term.lock().mode().contains(TermMode::BRACKETED_PASTE)
    }

    /// True when the program wants cursor keys in "application" form.
    pub fn app_cursor(&self) -> bool {
        self.term.lock().mode().contains(TermMode::APP_CURSOR)
    }

    pub fn resize(&mut self, cols: u16, rows: u16, cell_width: u16, cell_height: u16) {
        let size = Size {
            cols: cols.max(2) as usize,
            rows: rows.max(2) as usize,
        };
        if size.cols == self.size.cols && size.rows == self.size.rows {
            return;
        }
        self.size = size;
        self.term.lock().resize(size);
        match &self.sink {
            Sink::Local(s) => {
                let mut ws = window_size(size);
                ws.cell_width = cell_width;
                ws.cell_height = cell_height;
                let _ = s.send(Msg::Resize(ws));
            }
            Sink::Remote(s) => {
                let _ = s.send(RemoteInput::Resize {
                    cols: size.cols as u16,
                    rows: size.rows as u16,
                });
            }
        }
        self.listener.dirty.store(true, Ordering::Release);
    }

    /// Starts a selection at a screen cell (row 0 = top of what is shown).
    /// `right` = the pointer is on the cell's right half.
    pub fn select_start(&self, kind: SelectKind, col: usize, row: usize, right: bool) {
        let mut term = self.term.lock();
        let point = screen_point(&term, col, row);
        let ty = match kind {
            SelectKind::Chars => SelectionType::Simple,
            SelectKind::Word => SelectionType::Semantic,
            SelectKind::Line => SelectionType::Lines,
        };
        term.selection = Some(Selection::new(ty, point, side(right)));
        self.listener.dirty.store(true, Ordering::Release);
    }

    /// Moves the selection's free end (while dragging).
    pub fn select_to(&self, col: usize, row: usize, right: bool) {
        let mut term = self.term.lock();
        let point = screen_point(&term, col, row);
        if let Some(sel) = term.selection.as_mut() {
            sel.update(point, side(right));
            self.listener.dirty.store(true, Ordering::Release);
        }
    }

    pub fn select_clear(&self) {
        if self.term.lock().selection.take().is_some() {
            self.listener.dirty.store(true, Ordering::Release);
        }
    }

    /// The selected text, `None` when nothing (or only an empty span) is
    /// selected. Wrapped lines join; real line ends stay, except the last:
    /// pasted into a shell it would run the line at once.
    pub fn selection_text(&self) -> Option<String> {
        self.term
            .lock()
            .selection_to_string()
            .map(|s| s.trim_end_matches(['\n', '\r']).to_owned())
            .filter(|s| !s.is_empty())
    }

    /// Scrolls the view by `lines` (positive = back into history).
    pub fn scroll(&self, lines: i32) {
        self.term.lock().scroll_display(Scroll::Delta(lines));
        self.listener.dirty.store(true, Ordering::Release);
    }

    /// True once since the screen last changed. The UI repaints when it is.
    pub fn take_dirty(&self) -> bool {
        self.listener.dirty.swap(false, Ordering::AcqRel)
    }

    pub fn take_events(&mut self) -> Vec<TermEvent> {
        let events = std::mem::take(&mut *self.listener.events.lock().unwrap());
        if events.iter().any(|e| matches!(e, TermEvent::Exited(_))) {
            self.exited = true;
        }
        events
    }

    pub fn has_exited(&self) -> bool {
        self.exited
    }

    pub fn snapshot(&self, palette: &Palette) -> Snapshot {
        let term = self.term.lock();
        Snapshot::build(
            term.renderable_content(),
            self.size.cols,
            self.size.rows,
            palette,
        )
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // A remote terminal's channel closes when its sender is dropped.
        if let Sink::Local(s) = &self.sink {
            let _ = s.send(Msg::Shutdown);
        }
    }
}

/// How a selection grows: by character (drag), word (double-click) or
/// line (triple-click).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectKind {
    Chars,
    Word,
    Line,
}

fn side(right: bool) -> Side {
    if right {
        Side::Right
    } else {
        Side::Left
    }
}

/// A cell on screen as a grid point (history lines have negative numbers).
fn screen_point<T>(term: &Term<T>, col: usize, row: usize) -> Point {
    let offset = term.grid().display_offset() as i32;
    let last_col = term.columns().saturating_sub(1);
    let last_row = term.screen_lines().saturating_sub(1);
    Point::new(
        Line(row.min(last_row) as i32 - offset),
        Column(col.min(last_col)),
    )
}

fn window_size(size: Size) -> WindowSize {
    WindowSize {
        num_lines: size.rows as u16,
        num_cols: size.cols as u16,
        cell_width: 8,
        cell_height: 16,
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    /// Polls the screen until `pred` holds or 15 s pass.
    fn wait_for(t: &mut Terminal, what: &str, pred: impl Fn(&Snapshot) -> bool) -> Snapshot {
        let start = Instant::now();
        loop {
            let snap = t.snapshot(&Palette::dark());
            if pred(&snap) {
                return snap;
            }
            if start.elapsed() > Duration::from_secs(15) {
                panic!("timed out waiting for {what}; screen was:\n{}", snap.text());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn one_shot(text: &str) -> SpawnOptions {
        if cfg!(windows) {
            SpawnOptions::new("cmd.exe", vec!["/C".into(), format!("echo {text}")])
        } else {
            SpawnOptions::new("/bin/sh", vec!["-c".into(), format!("echo {text}")])
        }
    }

    #[test]
    fn runs_a_program_and_shows_its_output() {
        let mut t = Terminal::spawn(one_shot("olvanthe-hello")).unwrap();
        wait_for(&mut t, "echo output", |s| {
            s.text().contains("olvanthe-hello")
        });
        let start = Instant::now();
        while !t.has_exited() && start.elapsed() < Duration::from_secs(15) {
            t.take_events();
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(t.has_exited(), "program end should be reported");
    }

    #[test]
    fn interactive_shell_reads_input() {
        let opts = if cfg!(windows) {
            SpawnOptions::new("cmd.exe", vec!["/Q".into(), "/K".into()])
        } else {
            SpawnOptions::new("/bin/sh", vec![])
        };
        let mut t = Terminal::spawn(opts).unwrap();
        t.write(b"echo typed-%OS%-ok\r".to_vec());
        let expected = if cfg!(windows) {
            "typed-Windows_NT-ok"
        } else {
            "typed-%OS%-ok"
        };
        wait_for(&mut t, "typed command output", |s| {
            s.text().contains(expected)
        });
        t.write(b"exit\r".to_vec());
    }

    #[test]
    fn resize_changes_the_grid() {
        let mut t = Terminal::spawn(one_shot("x")).unwrap();
        t.resize(100, 30, 8, 16);
        let snap = t.snapshot(&Palette::dark());
        assert_eq!((snap.cols, snap.rows, snap.lines.len()), (100, 30, 30));
    }

    #[test]
    fn colours_come_through_as_runs() {
        // An ANSI-coloured word: red "ERR" then default text.
        let opts = if cfg!(windows) {
            SpawnOptions::new(
                "powershell.exe",
                vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    "Write-Host -NoNewline ([char]27 + '[31mERR' + [char]27 + '[0m done')".into(),
                ],
            )
        } else {
            SpawnOptions::new(
                "/bin/sh",
                vec!["-c".into(), "printf '\\033[31mERR\\033[0m done'".into()],
            )
        };
        let mut t = Terminal::spawn(opts).unwrap();
        let snap = wait_for(&mut t, "coloured output", |s| s.text().contains("ERR done"));
        let row = (0..snap.rows)
            .find(|&r| snap.line_text(r).contains("ERR"))
            .unwrap();
        let red = snap.lines[row]
            .iter()
            .find(|r| r.text.contains("ERR"))
            .unwrap();
        assert_eq!(red.fg, Palette::dark().ansi[1]);
    }
}

#[cfg(test)]
mod debug_tests {
    use super::SpawnOptions;

    #[test]
    fn debug_hides_env_values() {
        let mut o = SpawnOptions::new("psql", vec![]);
        o.env.insert("PGPASSWORD".into(), "s3cret".into());
        let shown = format!("{o:?}");
        assert!(shown.contains("PGPASSWORD"));
        assert!(!shown.contains("s3cret"));
    }
}

#[cfg(test)]
mod remote_tests {
    use super::*;

    #[test]
    fn remote_output_is_parsed_and_input_is_forwarded() {
        let (mut t, feed, mut rx) = Terminal::remote(80, 24);
        feed.feed(b"login ok\r\n\x1b[31mred\x1b[0m done");
        assert!(t.take_dirty());
        let snap = t.snapshot(&Palette::dark());
        assert_eq!(snap.line_text(0), "login ok");
        assert_eq!(snap.line_text(1), "red done");
        assert_eq!(snap.lines[1][0].fg, Palette::dark().ansi[1]);

        t.write(b"ls\r".to_vec());
        assert_eq!(rx.try_recv().unwrap(), RemoteInput::Bytes(b"ls\r".to_vec()));

        t.resize(100, 30, 8, 16);
        assert_eq!(
            rx.try_recv().unwrap(),
            RemoteInput::Resize {
                cols: 100,
                rows: 30
            }
        );

        // A cursor-position query from the program is answered back to it.
        feed.feed(b"\x1b[6n");
        match rx.try_recv().unwrap() {
            RemoteInput::Bytes(b) => assert!(String::from_utf8_lossy(&b).ends_with('R')),
            other => panic!("expected a reply, got {other:?}"),
        }

        feed.exited(Some(0));
        assert_eq!(t.take_events(), vec![TermEvent::Exited(Some(0))]);
        assert!(t.has_exited());
    }

    /// Drag selects characters, double-click a word, triple-click a line;
    /// the text comes back with real line ends, selected cells are drawn on
    /// the selection colour, and typing ends the selection.
    #[test]
    fn select_words_lines_and_spans() {
        let (t, feed, _rx) = Terminal::remote(40, 5);
        feed.feed(b"select id from orders\r\nrow two here");
        let dark = Palette::dark();

        t.select_start(SelectKind::Word, 11, 0, false);
        assert_eq!(t.selection_text().as_deref(), Some("from"));

        t.select_start(SelectKind::Line, 3, 1, false);
        assert_eq!(t.selection_text().as_deref(), Some("row two here"));

        // From "id" on line 0 to "two" on line 1.
        t.select_start(SelectKind::Chars, 7, 0, false);
        t.select_to(6, 1, true);
        assert_eq!(
            t.selection_text().as_deref(),
            Some("id from orders\nrow two")
        );
        let snap = t.snapshot(&dark);
        assert!(snap.has_selection);
        let painted: String = snap.lines[1]
            .iter()
            .filter(|r| r.bg == Some(dark.selection))
            .map(|r| r.text.as_str())
            .collect();
        assert_eq!(painted, "row two");

        // A click without a drag selects nothing.
        t.select_start(SelectKind::Chars, 2, 0, false);
        assert_eq!(t.selection_text(), None);

        t.select_start(SelectKind::Word, 0, 0, false);
        t.write(b"x".to_vec());
        assert_eq!(t.selection_text(), None, "typing ends it");
        assert!(!t.snapshot(&dark).has_selection);
    }
}
