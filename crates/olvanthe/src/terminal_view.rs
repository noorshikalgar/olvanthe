//! A terminal tab: draws an [`olv_term::Terminal`] and sends it keys.

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::{h_flex, ActiveTheme as _, Sizable as _};
use gpui_kit::prelude::*;
use gpui_kit::*;
use olv_term::keys::{key_bytes, Mods};
use olv_term::{CursorShape, Palette, SelectKind, Snapshot, SpawnOptions, TermEvent, Terminal};

use crate::colors::type_scale as ts;
use crate::{colors, io};

const FONT_SIZE: f32 = 13.0;
const LINE_HEIGHT: f32 = 18.0;
const PAD: f32 = 8.0;

pub struct TerminalView {
    terminal: Option<Terminal>,
    pub title: String,
    /// The title says which database a shell is on; the program's own
    /// title (on Windows the console sets it to the exe path) must not
    /// replace it.
    pub keep_title: bool,
    pub exited: Option<Option<i32>>,
    error: Option<String>,
    focus: FocusHandle,
    snapshot: Snapshot,
    /// Last laid-out size, written while painting and read by the poll loop.
    bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    cell_width: Option<Pixels>,
    light: bool,
    /// The left button is down and a drag extends the selection.
    selecting: bool,
    /// Text with line breaks waiting for "Paste": each line break would
    /// run a command in a shell that does not mark pastes.
    pub(crate) pending_paste: Option<String>,
    _poll: Task<()>,
}

impl TerminalView {
    pub fn new(
        title: String,
        opts: SpawnOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let spawned = Terminal::spawn(opts).map_err(|e| e.to_string());
        Self::from_terminal(title, spawned, window, cx)
    }

    /// Wraps a terminal that already exists, e.g. a remote one fed by SSH.
    pub fn from_terminal(
        title: String,
        terminal: Result<Terminal, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (terminal, error) = match terminal {
            Ok(t) => (Some(t), None),
            Err(e) => (None, Some(e)),
        };
        // The PTY reader runs on its own thread and only sets a flag; the UI
        // looks at it once per frame.
        let poll = cx.spawn_in(window, async move |this, cx| loop {
            cx.background_executor().timer(io::TICK).await;
            if this
                .update_in(cx, |this, window, cx| this.tick(window, cx))
                .is_err()
            {
                break;
            }
        });
        Self {
            terminal,
            title,
            keep_title: false,
            exited: None,
            error,
            focus: cx.focus_handle(),
            snapshot: Snapshot::default(),
            bounds: Rc::new(Cell::new(None)),
            cell_width: None,
            light: colors::is_light(),
            selecting: false,
            pending_paste: None,
            _poll: poll,
        }
    }

    /// For macros: type into this terminal and read it from another thread.
    pub fn tap(&self) -> Option<olv_term::Tap> {
        self.terminal.as_ref().map(|t| t.tap())
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        self.focus.focus(window, cx);
    }

    #[cfg(test)]
    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    fn palette() -> Palette {
        if colors::is_light() {
            Palette::light()
        } else {
            Palette::dark()
        }
    }

    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cell_width = self.cell_width(window, cx);
        let Some(term) = self.terminal.as_mut() else {
            return;
        };
        let mut changed = false;
        for ev in term.take_events() {
            match ev {
                TermEvent::Title(t) if !t.is_empty() && !self.keep_title => {
                    self.title = short_title(&t)
                }
                TermEvent::Exited(code) => self.exited = Some(code),
                _ => {}
            }
            changed = true;
        }
        // Fit the PTY to the space the tab has.
        if let (Some(b), Some(cw)) = (self.bounds.get(), cell_width) {
            let cols = ((b.size.width - px(PAD * 2.)) / cw).floor().max(2.) as u16;
            let rows = ((b.size.height - px(PAD * 2.)) / px(LINE_HEIGHT))
                .floor()
                .max(2.) as u16;
            if cols as usize != term.cols() || rows as usize != term.rows() {
                term.resize(cols, rows, f32::from(cw) as u16, LINE_HEIGHT as u16);
                changed = true;
            }
        }
        let light = colors::is_light();
        if term.take_dirty() || changed || light != self.light {
            self.light = light;
            self.snapshot = term.snapshot(&Self::palette());
            cx.notify();
        }
    }

    fn cell_width(&mut self, window: &mut Window, cx: &App) -> Option<Pixels> {
        if self.cell_width.is_none() {
            let font = font(cx.theme().mono_font_family.clone());
            let id = window.text_system().resolve_font(&font);
            self.cell_width = window
                .text_system()
                .advance(id, px(FONT_SIZE), 'm')
                .ok()
                .map(|s| s.width);
        }
        self.cell_width
    }

    fn on_key(&mut self, ev: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(term) = self.terminal.as_ref() else {
            return;
        };
        let ks = &ev.keystroke;
        let m = &ks.modifiers;
        // A paste waiting for an answer takes Enter / Esc and nothing else.
        if let Some(text) = self.pending_paste.take() {
            match ks.key.as_str() {
                "enter" => term.paste(&text),
                "escape" => {}
                _ => self.pending_paste = Some(text),
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        // Ctrl+Shift+C copies the selection, Ctrl+Shift+V pastes.
        if m.control && m.shift && ks.key == "c" {
            if let Some(text) = term.selection_text() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                term.select_clear();
            }
            cx.stop_propagation();
            return;
        }
        if m.control && m.shift && ks.key == "v" {
            if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                self.paste_or_ask(text, cx);
            }
            cx.stop_propagation();
            return;
        }
        if m.platform {
            return; // Cmd shortcuts belong to the app.
        }
        // Special keys and Ctrl combinations are encoded here. Plain typed
        // text (and IME input) arrives through the input handler below.
        let mods = Mods {
            ctrl: m.control,
            alt: m.alt,
            shift: m.shift,
        };
        if let Some(bytes) = key_bytes(&ks.key, mods, term.app_cursor()) {
            term.write(bytes);
            cx.stop_propagation();
        }
    }

    /// Where a screen cell's middle is drawn, in window coordinates (tests
    /// point the mouse with it). `None` before the first layout.
    #[cfg(test)]
    pub fn cell_center(&self, col: usize, row: usize) -> Option<Point<Pixels>> {
        let (b, cw) = (self.bounds.get()?, self.cell_width?);
        Some(point(
            b.origin.x + px(PAD) + cw * (col as f32 + 0.5),
            b.origin.y + px(PAD + LINE_HEIGHT * (row as f32 + 0.5)),
        ))
    }

    /// The screen cell under a window position, and whether the pointer is
    /// on its right half.
    fn cell_at(&self, pos: Point<Pixels>) -> Option<(usize, usize, bool)> {
        let (b, cw) = (self.bounds.get()?, self.cell_width?);
        let x = f32::from(pos.x - b.origin.x) - PAD;
        let y = f32::from(pos.y - b.origin.y) - PAD;
        let fx = (x / f32::from(cw)).max(0.);
        let row = (y / LINE_HEIGHT).max(0.) as usize;
        Some((fx as usize, row, fx.fract() > 0.5))
    }

    /// Click starts a selection: drag for characters, double-click a word,
    /// triple-click a line.
    fn on_left_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus(window, cx);
        let Some((col, row, right)) = self.cell_at(ev.position) else {
            return;
        };
        let Some(term) = self.terminal.as_ref() else {
            return;
        };
        let kind = match ev.click_count {
            0 | 1 => SelectKind::Chars,
            2 => SelectKind::Word,
            _ => SelectKind::Line,
        };
        term.select_start(kind, col, row, right);
        self.selecting = kind == SelectKind::Chars;
        cx.notify();
    }

    fn on_drag(&mut self, ev: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selecting || ev.pressed_button != Some(MouseButton::Left) {
            self.selecting = false;
            return;
        }
        if let (Some((col, row, right)), Some(term)) =
            (self.cell_at(ev.position), self.terminal.as_ref())
        {
            term.select_to(col, row, right);
            cx.notify();
        }
    }

    /// Right-click copies the selection, or pastes when nothing is
    /// selected (as in Windows Terminal).
    fn on_right_down(&mut self, _: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus(window, cx);
        let Some(term) = self.terminal.as_ref() else {
            return;
        };
        if let Some(text) = term.selection_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            term.select_clear();
        } else if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
            self.paste_or_ask(text, cx);
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Pastes one line at once. Several lines into a program that does not
    /// mark pastes would run each line as typed, so that asks first.
    fn paste_or_ask(&mut self, text: String, cx: &mut Context<Self>) {
        let Some(term) = self.terminal.as_ref() else {
            return;
        };
        if text.contains(['\n', '\r']) && !term.bracketed_paste() {
            self.pending_paste = Some(text);
        } else {
            term.paste(&text);
        }
        cx.notify();
    }

    fn answer_paste(&mut self, paste: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let (Some(text), Some(term)) = (self.pending_paste.take(), self.terminal.as_ref()) {
            if paste {
                term.paste(&text);
            }
        }
        self.focus(window, cx);
        cx.notify();
    }

    fn on_scroll(&mut self, ev: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(term) = self.terminal.as_ref() else {
            return;
        };
        let dy = ev.delta.pixel_delta(px(LINE_HEIGHT)).y;
        let lines = (f32::from(dy) / LINE_HEIGHT).round() as i32;
        if lines != 0 {
            term.scroll(lines);
            cx.notify();
        }
    }
}

/// "C:\Program Files\PowerShell\7\pwsh.exe" → "pwsh"; other titles stay.
fn short_title(t: &str) -> String {
    let looks_like_path = (t.contains('\\') || t.contains('/')) && !t.contains(' ')
        || t.to_ascii_lowercase().ends_with(".exe");
    if looks_like_path {
        if let Some(stem) = std::path::Path::new(t).file_stem() {
            return stem.to_string_lossy().into_owned();
        }
    }
    t.to_owned()
}

/// Typed text and IME input come in here (the platform's text-input path).
impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        _: std::ops::Range<usize>,
        _: &mut Option<std::ops::Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<std::ops::Range<usize>> {
        None
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {}

    fn replace_text_in_range(
        &mut self,
        _: Option<std::ops::Range<usize>>,
        text: &str,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        if let Some(term) = self.terminal.as_ref() {
            term.write(text.to_owned().into_bytes());
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<std::ops::Range<usize>>,
        _: &str,
        _: Option<std::ops::Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        // IME composition in progress: the committed text arrives through
        // `replace_text_in_range`.
    }

    fn bounds_for_range(
        &mut self,
        _: std::ops::Range<usize>,
        element_bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // Put the IME candidate window at the cursor.
        let c = self.snapshot.cursor?;
        let cw = self.cell_width.unwrap_or(px(7.8));
        Some(Bounds::new(
            element_bounds.origin
                + point(
                    px(PAD) + cw * c.col as f32,
                    px(PAD) + px(LINE_HEIGHT) * c.row as f32,
                ),
            size(cw, px(LINE_HEIGHT)),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Self::palette();
        let bg = colors::term_bg();
        let mono = cx.theme().mono_font_family.clone();
        let cw = self.cell_width(window, cx).unwrap_or(px(7.8));
        let bounds = self.bounds.clone();
        let entity = cx.entity();
        let focus = self.focus.clone();

        let mut root = div()
            .id("terminal")
            .debug_selector(|| "terminal".into())
            .key_context("Terminal")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(bg)
            .p(px(PAD))
            .font_family(mono)
            .text_size(px(FONT_SIZE))
            .line_height(px(LINE_HEIGHT))
            .on_key_down(cx.listener(Self::on_key))
            .on_scroll(cx.listener(Self::on_scroll))
            .cursor(CursorStyle::IBeam)
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_left_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_right_down))
            .on_mouse_move(cx.listener(Self::on_drag))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.selecting = false),
            )
            .child(
                // Records the laid-out size, so the PTY can follow it.
                // Records the laid-out size (so the PTY can follow it) and
                // registers the text-input handler for typed characters.
                canvas(
                    move |b, _, _| bounds.set(Some(b)),
                    move |b, _, window, cx| {
                        window.handle_input(&focus, ElementInputHandler::new(b, entity), cx);
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            );

        if let Some(err) = &self.error {
            return root.child(div().text_color(colors::error_text()).child(err.clone()));
        }

        for runs in &self.snapshot.lines {
            let mut line = div().flex().h(px(LINE_HEIGHT)).whitespace_nowrap();
            for run in runs {
                let mut span = div().text_color(rgb(run.fg)).child(run.text.clone());
                if let Some(b) = run.bg {
                    span = span.bg(rgb(b));
                }
                if run.bold {
                    span = span.font_weight(FontWeight::BOLD);
                }
                if run.italic {
                    span = span.italic();
                }
                if run.underline {
                    span = span.underline();
                }
                if run.strikeout {
                    span = span.line_through();
                }
                line = line.child(span);
            }
            root = root.child(line);
        }

        if let Some(c) = self.snapshot.cursor {
            let focused = self.focus.is_focused(window);
            let x = px(PAD) + cw * c.col as f32;
            let y = px(PAD) + px(LINE_HEIGHT) * c.row as f32;
            let color = rgb(palette.cursor);
            let cursor = div().absolute().left(x).top(y);
            let cursor = match (c.shape, focused) {
                (CursorShape::Beam, _) => cursor.w(px(2.)).h(px(LINE_HEIGHT)).bg(color),
                (CursorShape::Underline, _) => cursor
                    .top(y + px(LINE_HEIGHT - 2.))
                    .w(cw)
                    .h(px(2.))
                    .bg(color),
                // Unfocused: hollow block, like most terminals.
                (_, false) => cursor
                    .w(cw)
                    .h(px(LINE_HEIGHT))
                    .border_1()
                    .border_color(color),
                _ => cursor.w(cw).h(px(LINE_HEIGHT)).bg(color).opacity(0.7),
            };
            root = root.child(cursor);
        }

        if let Some(text) = &self.pending_paste {
            let lines = text.trim_end_matches(['\n', '\r']).lines().count().max(1)
                + usize::from(text.ends_with(['\n', '\r']));
            root = root.child(
                h_flex()
                    .debug_selector(|| "paste-ask".into())
                    .absolute()
                    .top_2()
                    .right_2()
                    .gap_2()
                    .pl_3()
                    .pr_1()
                    .py_1()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(colors::warn())
                    .bg(colors::warn_soft())
                    .text_size(px(ts::BODY))
                    .font_family(cx.theme().font_family.clone())
                    .cursor(CursorStyle::Arrow)
                    .child(
                        crate::icons::warning()
                            .size(px(14.))
                            .text_color(colors::warn()),
                    )
                    .child(
                        div()
                            .text_color(colors::text())
                            .child(format!("Paste {lines} lines? Each line runs as a command.")),
                    )
                    .child(
                        crate::workspace::button("paste-yes")
                            .debug_selector(|| "paste-yes".into())
                            .small()
                            .primary()
                            .label("Paste")
                            .tooltip("Paste all lines (Enter)")
                            .on_click(cx.listener(|this, _, w, cx| this.answer_paste(true, w, cx))),
                    )
                    .child(
                        crate::workspace::button("paste-no")
                            .debug_selector(|| "paste-no".into())
                            .small()
                            .ghost()
                            .label("Cancel")
                            .tooltip("Paste nothing (Esc)")
                            .on_click(
                                cx.listener(|this, _, w, cx| this.answer_paste(false, w, cx)),
                            ),
                    )
                    // Clicks on the bar are not terminal clicks.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation()),
            );
        }

        if let Some(code) = self.exited {
            let text = match code {
                Some(c) => {
                    format!("Process exited with code {c}. Close the tab with Ctrl+Shift+W.")
                }
                None => "Process exited. Close the tab with Ctrl+Shift+W.".into(),
            };
            root = root.child(
                div()
                    .absolute()
                    .bottom_2()
                    .left_2()
                    .px_2()
                    .py_1()
                    .rounded(px(4.))
                    .bg(colors::bg_elevated())
                    .text_color(colors::text_muted())
                    .text_size(px(ts::SMALL))
                    .child(text),
            );
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::short_title;

    #[test]
    fn titles_from_exe_paths_are_shortened() {
        assert_eq!(
            short_title(r"C:\Program Files\PowerShell\7\pwsh.exe"),
            "pwsh"
        );
        assert_eq!(short_title(r"C:\WINDOWS\system32\cmd.exe"), "cmd");
        assert_eq!(short_title("vim README.md"), "vim README.md");
        assert_eq!(short_title("deploy@bastion-1: ~"), "deploy@bastion-1: ~");
    }
}
