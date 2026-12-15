use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{RenderableContent, TermMode};
use alacritty_terminal::vte::ansi::CursorShape as AlacrittyShape;

use crate::palette::{dim, Palette};

/// A run of characters that share one style, ready to draw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    /// 0xRRGGBB.
    pub fg: u32,
    /// `None` means the terminal's default background.
    pub bg: Option<u32>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikeout: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorShape {
    Block,
    Underline,
    Beam,
    Hidden,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    pub col: usize,
    pub row: usize,
    pub shape: CursorShape,
}

/// What the screen shows right now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub cols: usize,
    pub rows: usize,
    /// One entry per screen row, top to bottom.
    pub lines: Vec<Vec<Run>>,
    /// `None` while scrolled back into history or when the app hides it.
    pub cursor: Option<Cursor>,
    /// Lines scrolled back from the bottom (0 = live view).
    pub display_offset: usize,
    /// Some text is selected (drawn on the selection colour).
    pub has_selection: bool,
}

impl Snapshot {
    /// Plain text of one row, trailing spaces trimmed.
    pub fn line_text(&self, row: usize) -> String {
        self.lines
            .get(row)
            .map(|runs| runs.iter().map(|r| r.text.as_str()).collect::<String>())
            .unwrap_or_default()
            .trim_end()
            .to_owned()
    }

    /// All rows as text, for search and tests.
    pub fn text(&self) -> String {
        (0..self.lines.len())
            .map(|r| self.line_text(r))
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(crate) fn build(
        content: RenderableContent<'_>,
        cols: usize,
        rows: usize,
        palette: &Palette,
    ) -> Self {
        let offset = content.display_offset as i32;
        let selection = content.selection;
        let mut lines: Vec<Vec<Run>> = vec![Vec::new(); rows];
        let mut current: Vec<Option<Run>> = vec![None; rows];

        for indexed in content.display_iter {
            let row = indexed.point.line.0 + offset;
            if row < 0 || row as usize >= rows {
                continue;
            }
            let row = row as usize;
            let cell = indexed.cell;
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER)
                || cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let mut fg = palette.resolve(cell.fg, content.colors);
            let mut bg = match cell.bg {
                alacritty_terminal::vte::ansi::Color::Named(
                    alacritty_terminal::vte::ansi::NamedColor::Background,
                ) => None,
                other => Some(palette.resolve(other, content.colors)),
            };
            if cell.flags.contains(Flags::DIM) {
                fg = dim(fg);
            }
            if cell.flags.contains(Flags::INVERSE) {
                let back = bg.unwrap_or(palette.background);
                bg = Some(fg);
                fg = back;
            }
            if selection.is_some_and(|s| s.contains(indexed.point)) {
                bg = Some(palette.selection);
            }
            let ch = if cell.flags.contains(Flags::HIDDEN) {
                ' '
            } else {
                cell.c
            };
            let style = Run {
                text: String::new(),
                fg,
                bg,
                bold: cell.flags.contains(Flags::BOLD),
                italic: cell.flags.contains(Flags::ITALIC),
                underline: cell.flags.intersects(Flags::ALL_UNDERLINES),
                strikeout: cell.flags.contains(Flags::STRIKEOUT),
            };
            let slot = &mut current[row];
            match slot {
                Some(run) if same_style(run, &style) => run.text.push(ch),
                _ => {
                    if let Some(done) = slot.take() {
                        lines[row].push(done);
                    }
                    let mut run = style;
                    run.text.push(ch);
                    *slot = Some(run);
                }
            }
        }
        for (row, slot) in current.into_iter().enumerate() {
            if let Some(run) = slot {
                lines[row].push(run);
            }
        }

        let c = content.cursor;
        let shape = match c.shape {
            AlacrittyShape::Block | AlacrittyShape::HollowBlock => CursorShape::Block,
            AlacrittyShape::Underline => CursorShape::Underline,
            AlacrittyShape::Beam => CursorShape::Beam,
            AlacrittyShape::Hidden => CursorShape::Hidden,
        };
        let cursor_row = c.point.line.0 + offset;
        let cursor = (content.mode.contains(TermMode::SHOW_CURSOR)
            && shape != CursorShape::Hidden
            && cursor_row >= 0
            && (cursor_row as usize) < rows)
            .then_some(Cursor {
                col: c.point.column.0,
                row: cursor_row as usize,
                shape,
            });

        Snapshot {
            cols,
            rows,
            lines,
            cursor,
            display_offset: content.display_offset,
            has_selection: selection.is_some(),
        }
    }
}

fn same_style(a: &Run, b: &Run) -> bool {
    a.fg == b.fg
        && a.bg == b.bg
        && a.bold == b.bold
        && a.italic == b.italic
        && a.underline == b.underline
        && a.strikeout == b.strikeout
}
