//! Autocomplete for the SQL editor: adapts `olv_sql::complete` to the
//! editor's completion menu.

use std::cell::RefCell;
use std::rc::Rc;

use gpui_kit::component::input::{CompletionProvider, Position, Rope};
use gpui_kit::{App, Task, Window};
use lsp_types::{
    CompletionContext, CompletionItem, CompletionItemKind, CompletionItemLabelDetails,
    CompletionResponse, CompletionTextEdit, Range as LspRange, TextEdit,
};
use olv_sql::complete::{suggest, Kind, Schema};

/// What the editor knows about the connected database, shared with the
/// workspace, which refreshes it after connecting and after DDL.
pub type SharedSchema = Rc<RefCell<Schema>>;

pub struct SqlCompletions {
    pub schema: SharedSchema,
}

/// Line and UTF-16 column of a byte offset.
fn position(text: &str, offset: usize) -> Position {
    let before = &text[..offset];
    let line = before.matches('\n').count() as u32;
    let col = before
        .rsplit('\n')
        .next()
        .unwrap_or("")
        .encode_utf16()
        .count() as u32;
    Position::new(line, col)
}

/// Long type names in their short, well-known form, so the table name
/// beside them still fits in the menu.
fn short_type(detail: &str) -> String {
    const SHORT: &[(&str, &str)] = &[
        ("timestamp with time zone", "timestamptz"),
        ("timestamp without time zone", "timestamp"),
        ("time with time zone", "timetz"),
        ("time without time zone", "time"),
        ("character varying", "varchar"),
        ("double precision", "float8"),
        ("character", "char"),
    ];
    let mut out = detail.to_string();
    for (long, short) in SHORT {
        if out.starts_with(long) {
            out = format!("{short}{}", &out[long.len()..]);
            break;
        }
    }
    out
}

/// The muted words beside a suggestion: "table · public", "int4 · orders",
/// "function"; none for keywords.
fn shown_detail(k: Kind, detail: &str) -> Option<String> {
    let detail = short_type(detail);
    let detail = detail.as_str();
    let what = match k {
        Kind::Table => Some("table"),
        Kind::View => Some("view"),
        _ => None,
    };
    match (what, detail.is_empty()) {
        (Some(w), true) => Some(w.to_string()),
        (Some(w), false) => Some(format!("{w} · {detail}")),
        (None, true) => None,
        (None, false) => Some(detail.to_string()),
    }
}

/// The kit sizes the menu by laying out its widest row on its own, in the
/// window's UI font, then draws the rows in the editor's monospace font,
/// which is wider: the end of the widest row was cut ("bigint · o"). A few
/// figure spaces after the detail give the menu that room; when the cut
/// happens, it falls on them. Every row gets the same number, sized for the
/// widest, so the details still line up on the right.
fn with_room(detail: Option<String>, widest: usize) -> Option<String> {
    let d = detail.unwrap_or_default();
    Some(format!("{d}{}", "\u{2007}".repeat(widest / 5 + 1)))
}

fn kind(k: Kind) -> CompletionItemKind {
    match k {
        Kind::Keyword => CompletionItemKind::KEYWORD,
        Kind::Function => CompletionItemKind::FUNCTION,
        Kind::Table => CompletionItemKind::CLASS,
        Kind::View => CompletionItemKind::INTERFACE,
        Kind::Column => CompletionItemKind::FIELD,
        Kind::Alias => CompletionItemKind::VARIABLE,
    }
}

/// The menu's items for the caret at `offset`.
pub fn items(text: &str, offset: usize, schema: &Schema) -> Vec<CompletionItem> {
    let c = suggest(text, offset, schema);
    let range = LspRange::new(
        position(text, c.replace.start),
        position(text, c.replace.end),
    );
    let widest = c
        .items
        .iter()
        .map(|s| s.label.chars().count() + shown_detail(s.kind, &s.detail).map_or(0, |d| d.chars().count()))
        .max()
        .unwrap_or(0);
    c.items
        .into_iter()
        .map(|s| CompletionItem {
            label: s.label.clone(),
            kind: Some(kind(s.kind)),
            // The menu draws `detail` (muted, on the right): what the word
            // is, so "orders" (a table) and "order by" do not look alike.
            detail: with_room(shown_detail(s.kind, &s.detail), widest),
            label_details: (!s.detail.is_empty()).then(|| CompletionItemLabelDetails {
                detail: None,
                description: Some(s.detail.clone()),
            }),
            // Matched against what the user typed, so "Order Date" is found
            // by "ord" even though it inserts "\"Order Date\"".
            filter_text: Some(s.label.clone()),
            text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(range, s.insert))),
            ..Default::default()
        })
        .collect()
}

impl CompletionProvider for SqlCompletions {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        _trigger: CompletionContext,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Task<anyhow::Result<CompletionResponse>> {
        let text = text.to_string();
        let items = items(&text, offset, &self.schema.borrow());
        Task::ready(Ok(CompletionResponse::Array(items)))
    }

    fn is_completion_trigger(&self, _offset: usize, new_text: &str, _cx: &mut App) -> bool {
        // Only words and `alias.` open the menu. Strings, comments and
        // numbers are filtered in `suggest`, which returns nothing there.
        new_text
            .chars()
            .last()
            .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.')
    }
}

#[cfg(test)]
mod tests {
    use super::{items, short_type};

    #[test]
    fn long_types_are_shortened() {
        assert_eq!(
            short_type("timestamp with time zone · customers"),
            "timestamptz · customers"
        );
        assert_eq!(short_type("character varying(20) · t"), "varchar(20) · t");
        assert_eq!(short_type("bigint · orders"), "bigint · orders");
    }
    use olv_sql::complete::{Column, Schema, Table};

    #[test]
    fn items_replace_the_typed_word() {
        let schema = Schema {
            tables: vec![Table {
                name: "orders".into(),
                columns: vec![Column {
                    name: "status".into(),
                    data_type: "TEXT".into(),
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let text = "select o.st from orders o";
        let got = items(text, 11, &schema);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].label, "status");
        let Some(lsp_types::CompletionTextEdit::Edit(edit)) = &got[0].text_edit else {
            panic!("no edit");
        };
        assert_eq!(
            (edit.range.start.character, edit.range.end.character),
            (9, 11)
        );
    }
}
