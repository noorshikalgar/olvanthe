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

/// The muted words beside a suggestion: "table · public", "int4 · orders",
/// "function"; none for keywords.
fn shown_detail(k: Kind, detail: &str) -> Option<String> {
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
    c.items
        .into_iter()
        .map(|s| CompletionItem {
            label: s.label.clone(),
            kind: Some(kind(s.kind)),
            // The menu draws `detail` (muted, on the right): what the word
            // is, so "orders" (a table) and "order by" do not look alike.
            detail: shown_detail(s.kind, &s.detail),
            label_details: (!s.detail.is_empty()).then(|| CompletionItemLabelDetails {
                detail: None,
                description: Some(s.detail.clone()),
            }),
            text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(range, s.label))),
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
    use super::items;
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
