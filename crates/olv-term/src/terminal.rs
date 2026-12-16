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

/// Longest title kept, in characters (a tab shows far fewer).
const TITLE_MAX: usize = 120;

/// A title set by the program (a remote server, too) as one line of plain
/// text: line breaks and tabs become spaces, other control characters and
/// direction overrides (which could make a tab read as another name) go,
/// and it is capped at [`TITLE_MAX`] characters.
fn clean_title(t: &str) -> String {
    let bidi = |c: char| matches!(c, '\u{200e}' | '\u{200f}' | '\u{061c}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let mut out = String::new();
    for c in t.chars() {
        if out.chars().count() == TITLE_MAX {
            out.pop();
            out.push('…');
            break;
        }
        match c {
            '\t' | '\n' | '\r' => out.push(' '),
            c if c.is_control() || bidi(c) => {}
            c => out.push(c),
        }
    }
    out.trim().to_owned()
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
            Event::Title(t) => self
                .events
                .lock()
                .unwrap()
                .push(TermEvent::Title(clean_title(&t))),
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

/// A terminal as a script sees it (macros): types into it and reads its
/// text, from any thread, while the tab keeps showing it.
#[derive(Clone)]
pub struct Tap {
    term: Arc<FairMutex<Term<Listener>>>,
    sink: Sink,
}

impl Tap {
    /// Types `text` as if from the keyboard.
    pub fn write(&self, text: &str) {
        self.term.lock().scroll_display(Scroll::Bottom);
        self.sink.send_bytes(Cow::Owned(text.as_bytes().to_vec()));
    }

    /// Where the cursor's line is, counted from the oldest line kept. Text
    /// written after this point is what [`Tap::text_since`] returns. Once
    /// the history is full ([`SCROLLBACK`] lines) old marks drift by the
    /// lines dropped since.
    pub fn mark(&self) -> u64 {
        let term = self.term.lock();
        let grid = term.grid();
        (grid.history_size() as i64 + grid.cursor.point.line.0 as i64).max(0) as u64
    }

    /// The text from the line at `mark` to the cursor, wrapped lines joined,
    /// trailing spaces trimmed.
    pub fn text_since(&self, mark: u64) -> String {
        use alacritty_terminal::term::cell::Flags;
        let term = self.term.lock();
        let grid = term.grid();
        let history = grid.history_size() as i64;
        let first = (mark as i64 - history).max(-history) as i32;
        let last = grid.cursor.point.line.0.max(first);
        let cols = grid.columns();
        let mut out = String::new();
        for l in first..=last {
            let row = &grid[Line(l)];
            let mut text = String::new();
            for c in 0..cols {
                let cell = &row[Column(c)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                text.push(cell.c);
            }
            let wrapped = row[Column(cols - 1)].flags.contains(Flags::WRAPLINE);
            if wrapped {
                out.push_str(&text);
            } else {
                out.push_str(text.trim_end());
                if l < last {
                    out.push('\n');
                }
            }
        }
        out
    }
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

    /// A handle for scripts: type and read from another thread.
    pub fn tap(&self) -> Tap {
        Tap {
            term: self.term.clone(),
            sink: self.sink.clone(),
        }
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

    /// Feeds bytes as a remote server would; returns the titles it set and
    /// everything the terminal wrote back to the server.
    fn hostile(bytes: &[u8]) -> (Vec<String>, Vec<u8>) {
        let (mut t, feed, mut rx) = Terminal::remote(80, 24);
        feed.feed(bytes);
        let titles = t
            .take_events()
            .into_iter()
            .filter_map(|e| match e {
                TermEvent::Title(s) => Some(s),
                _ => None,
            })
            .collect();
        let mut back = Vec::new();
        while let Ok(m) = rx.try_recv() {
            if let RemoteInput::Bytes(b) = m {
                back.extend(b);
            }
        }
        (titles, back)
    }

    /// Macros: a tap types into the terminal and reads only what came after
    /// its mark, wrapped lines joined and across a scroll.
    #[test]
    fn a_tap_types_and_reads_what_came_after() {
        let (t, feed, mut rx) = Terminal::remote(20, 4);
        feed.feed(b"old ERROR\r\n$ ");
        let tap = t.tap();
        let mark = tap.mark();
        tap.write("ls\r");
        let mut typed = Vec::new();
        while let Ok(RemoteInput::Bytes(b)) = rx.try_recv() {
            typed.extend(b);
        }
        assert_eq!(typed, b"ls\r");
        feed.feed(b"ls\r\none\r\ntwo\r\nthree\r\nfour\r\n");
        feed.feed(b"a line much longer than twenty columns\r\nERROR new\r\n$ ");
        let text = tap.text_since(mark);
        assert!(text.starts_with("$ ls\none\ntwo"), "{text:?}");
        assert!(
            text.contains("a line much longer than twenty columns\n"),
            "{text:?}"
        );
        assert!(text.ends_with("ERROR new\n$"), "{text:?}");
        assert!(!text.contains("old ERROR"));
    }

    /// S4: a server must not be able to type into the shell by asking the
    /// terminal to echo text it chose (the old title-report attack).
    #[test]
    fn title_reports_do_not_echo_back() {
        let (_, back) = hostile(b"\x1b]2;rm -rf ~\n\x07\x1b[21t\x1b[20t\x1b]l\x07");
        let back = String::from_utf8_lossy(&back);
        assert!(!back.contains("rm -rf"), "title echoed: {back:?}");
    }

    /// S4: OSC 52 must neither read the user's clipboard back to the server
    /// nor write to it.
    #[test]
    fn clipboard_escapes_do_nothing() {
        let (titles, back) = hostile(b"\x1b]52;c;?\x07\x1b]52;c;aGVsbG8=\x07\x1b]52;p;?\x1b\\");
        assert!(
            back.is_empty(),
            "clipboard reply: {:?}",
            String::from_utf8_lossy(&back)
        );
        assert!(titles.is_empty());
    }

    /// S4: colour queries get no answer (nothing for a server to fish for),
    /// cursor and device queries get the short standard replies.
    #[test]
    fn queries_get_only_short_standard_replies() {
        let (_, back) = hostile(b"\x1b]10;?\x07\x1b]11;?\x07\x1b]4;1;?\x07\x1bP$q\"p\x1b\\");
        assert!(back.is_empty(), "{:?}", String::from_utf8_lossy(&back));
        let (_, back) = hostile(b"\x1b[6n\x1b[c");
        let back = String::from_utf8_lossy(&back);
        assert!(back.starts_with("\x1b[1;1R"), "{back:?}");
        assert!(back.len() < 32, "{back:?}");
    }

    /// S4: a title is one short line of plain text: no control characters,
    /// no direction overrides that could disguise a tab, no 1 MB label.
    #[test]
    fn titles_are_cleaned_and_capped() {
        let mut long = b"\x1b]2;".to_vec();
        long.extend(std::iter::repeat_n(b'x', 100_000));
        long.push(7);
        let (titles, _) = hostile(&long);
        assert_eq!(titles.len(), 1);
        assert!(
            titles[0].chars().count() <= TITLE_MAX,
            "{}",
            titles[0].len()
        );
        assert!(titles[0].ends_with('…'));

        let (titles, _) =
            hostile("\x1b]2;prod\u{202e}gnits\u{2066}\tdb\u{7f}\u{9b}\x07".as_bytes());
        assert_eq!(titles, vec!["prodgnitsdb".to_string()]);
        // Breaks that reach us some other way become spaces.
        assert_eq!(clean_title(" a\r\nb\tc\u{1b}[2J "), "a  b c[2J");
    }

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
