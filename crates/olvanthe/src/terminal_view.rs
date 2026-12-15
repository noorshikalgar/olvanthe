//! A terminal tab: draws an [`olv_term::Terminal`] and sends it keys.

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::prelude::*;
use gpui_kit::*;
use olv_term::keys::{key_bytes, Mods};
use olv_term::{CursorShape, Palette, Snapshot, SpawnOptions, TermEvent, Terminal};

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
            _poll: poll,
        }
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
        // Ctrl+Shift+V pastes; Ctrl+Shift+C is left for copy (selection comes later).
        if m.control && m.shift && ks.key == "v" {
            if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                term.paste(&text);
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
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.focus(window, cx)),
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
