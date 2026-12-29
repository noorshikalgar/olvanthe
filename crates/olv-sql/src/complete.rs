//! Context-aware SQL suggestions.
//!
//! Pure functions: the app hands over the editor text, the caret and what it
//! knows about the schema, and gets back the range to replace and a ranked
//! list. What we suggest depends on where the caret is:
//!
//! - after `FROM`, `JOIN`, `INTO`, `UPDATE`: tables first;
//! - after `SELECT`, `WHERE`, `ON`, `BY`, a comma or an operator: columns of
//!   the tables the statement uses, then functions;
//! - after `alias.` or `table.`: only that table's columns (CTEs and
//!   subqueries count as tables, with the columns they select);
//! - where a new name goes (an alias, after `AS`): nothing, so Enter still
//!   starts a new line;
//! - elsewhere: keywords, then functions and tables.
//!
//! A pick replaces the whole word around the caret, and names that need
//! quotes in the connection's dialect are inserted quoted.

use std::ops::Range;

use crate::ident::{quote_ident, QuoteStyle};
use crate::split::{in_code, statement_at};

#[derive(Debug, Clone, Default)]
pub struct Schema {
    pub tables: Vec<Table>,
    /// How the connection quotes names, for inserting odd ones.
    pub quote: QuoteStyle,
}

#[derive(Debug, Clone, Default)]
pub struct Table {
    pub schema: Option<String>,
    pub name: String,
    pub view: bool,
    pub columns: Vec<Column>,
}

#[derive(Debug, Clone, Default)]
pub struct Column {
    pub name: String,
    pub data_type: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Keyword,
    Function,
    Table,
    View,
    Column,
    Alias,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub label: String,
    pub kind: Kind,
    /// Short grey text beside the label: a column's type and table, etc.
    pub detail: String,
    /// What a pick writes: the label, quoted when the name needs it.
    pub insert: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    /// Byte range of the word being typed; a pick replaces it.
    pub replace: Range<usize>,
    pub items: Vec<Suggestion>,
}

const MAX_ITEMS: usize = 80;

pub const KEYWORDS: &[&str] = &[
    "select",
    "from",
    "where",
    "group by",
    "order by",
    "having",
    "limit",
    "offset",
    "join",
    "left join",
    "inner join",
    "right join",
    "full join",
    "cross join",
    "on",
    "as",
    "and",
    "or",
    "not",
    "in",
    "is",
    "null",
    "like",
    "ilike",
    "between",
    "exists",
    "distinct",
    "insert into",
    "values",
    "update",
    "set",
    "delete from",
    "create table",
    "create view",
    "create index",
    "alter table",
    "drop table",
    "with",
    "union",
    "union all",
    "case",
    "when",
    "then",
    "else",
    "end",
    "asc",
    "desc",
    "returning",
    "begin",
    "commit",
    "rollback",
    "explain",
    "analyze",
    "true",
    "false",
    "default",
    "primary key",
    "references",
    "truncate",
];

pub const FUNCTIONS: &[&str] = &[
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "coalesce",
    "nullif",
    "cast",
    "round",
    "lower",
    "upper",
    "length",
    "substring",
    "trim",
    "replace",
    "concat",
    "abs",
    "now",
    "current_date",
    "current_timestamp",
    "date_trunc",
    "extract",
    "to_char",
    "greatest",
    "least",
    "row_number",
    "rank",
    "dense_rank",
    "lag",
    "lead",
    "string_agg",
    "array_agg",
    "json_extract",
    "jsonb_build_object",
    "strftime",
    "datetime",
];

/// Keywords that can follow a table name, where an alias could also go.
/// Only these are offered there, and only from two letters on: aliases are
/// usually one letter, and Enter must still start a new line after one.
const AFTER_TABLE: &[&str] = &[
    "where",
    "join",
    "left join",
    "inner join",
    "right join",
    "full join",
    "cross join",
    "on",
    "as",
    "using",
    "group by",
    "order by",
    "having",
    "limit",
    "offset",
    "set",
    "values",
    "union",
    "union all",
    "returning",
];

/// Keywords after which the next word is a table.
const TABLE_CONTEXT: &[&str] = &["from", "join", "into", "update", "table"];
/// Keywords after which the next word is most likely a column.
const COLUMN_CONTEXT: &[&str] = &[
    "select",
    "where",
    "by",
    "on",
    "and",
    "or",
    "set",
    "having",
    "when",
    "then",
    "else",
    "distinct",
    "not",
    "returning",
];

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `at`, clamped to the text and moved back onto a character boundary. The
/// editor's offsets are usually on one; an insert it reports differently
/// (auto-paired quotes, IME) must never become a crash.
fn floor_boundary(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// Start of the identifier that ends at `end`.
fn word_start(text: &str, end: usize) -> usize {
    text[..end]
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_ident(*c))
        .last()
        .map_or(end, |(i, _)| i)
}

/// Whether typing `typed` just before byte `offset` should open suggestions.
pub fn should_trigger(text: &str, offset: usize, typed: &str) -> bool {
    let Some(last) = typed.chars().last() else {
        return false;
    };
    if !(is_ident(last) || last == '.') || !text.is_char_boundary(offset.min(text.len())) {
        return false;
    }
    let end = floor_boundary(text, offset + typed.len());
    let start = word_start(text, end);
    // `1`, `20` …: numbers never need suggestions.
    if text[start..end].starts_with(|c: char| c.is_ascii_digit()) {
        return false;
    }
    in_code(text, end)
}

/// Words of a statement, lower-cased, with their byte ranges.
fn tokens(stmt: &str) -> Vec<(String, Range<usize>)> {
    let mut out = Vec::new();
    let mut it = stmt.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        if is_ident(c) || c == '"' {
            let quoted = c == '"';
            let mut end = i + c.len_utf8();
            while let Some(&(j, d)) = it.peek() {
                let keep = if quoted {
                    d != '"'
                } else {
                    is_ident(d) || d == '.'
                };
                if !keep {
                    if quoted {
                        end = j + 1;
                        it.next();
                    }
                    break;
                }
                end = j + d.len_utf8();
                it.next();
            }
            let word = stmt[i..end].trim_matches('"').to_lowercase();
            out.push((word, i..end));
        } else if c == ',' || "=<>!+-*/(".contains(c) {
            out.push((c.to_string(), i..i + 1));
        }
    }
    out
}

fn is_keyword(word: &str) -> bool {
    KEYWORDS.iter().any(|k| k.split(' ').any(|p| p == word))
}

/// A table the statement reads from: its name, the schema it was written
/// with (`archive.orders`), and its alias.
#[derive(Debug, Clone)]
struct Ref {
    schema: Option<String>,
    table: String,
    alias: Option<String>,
}

/// The tables the statement reads from.
fn referenced_tables(toks: &[(String, Range<usize>)], before: usize) -> Vec<Ref> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        if TABLE_CONTEXT.contains(&toks[i].0.as_str()) {
            if let Some((name, r)) = toks.get(i + 1) {
                // The word the caret is in is not a reference yet.
                if (r.end < before || r.start > before)
                    && !is_keyword(name)
                    && is_ident(name.chars().next().unwrap_or(' '))
                {
                    let (schema, table) = match name.rsplit_once('.') {
                        Some((s, t)) => (Some(s.rsplit('.').next().unwrap_or(s).to_string()), t),
                        None => (None, name.as_str()),
                    };
                    let table = table.to_string();
                    let mut j = i + 2;
                    if toks.get(j).is_some_and(|t| t.0 == "as") {
                        j += 1;
                    }
                    let alias = toks
                        .get(j)
                        .filter(|t| !is_keyword(&t.0) && t.0.chars().next().is_some_and(is_ident))
                        .map(|t| t.0.clone());
                    out.push(Ref {
                        schema,
                        table,
                        alias,
                    });
                }
            }
        }
        i += 1;
    }
    out
}

/// The table called `name` (in `in_schema` when the query names one):
/// CTEs and subqueries of the statement first, then the database's.
fn find_table<'a>(
    schema: &'a Schema,
    derived: &'a [Table],
    in_schema: Option<&str>,
    name: &str,
) -> Option<&'a Table> {
    if in_schema.is_none() {
        if let Some(t) = derived.iter().find(|t| t.name.eq_ignore_ascii_case(name)) {
            return Some(t);
        }
    }
    let named = |t: &&Table| t.name.eq_ignore_ascii_case(name);
    match in_schema {
        Some(s) => schema
            .tables
            .iter()
            .filter(named)
            .find(|t| {
                t.schema
                    .as_deref()
                    .is_some_and(|ts| ts.eq_ignore_ascii_case(s))
            })
            .or_else(|| schema.tables.iter().find(named)),
        None => schema.tables.iter().find(named),
    }
}

/// The byte just after the `)` that closes the `(` at `open`, skipping
/// strings; `None` while it is still unclosed.
fn closing_paren(stmt: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    for (i, c) in stmt[open..].char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None => match c {
                '\'' | '"' | '`' => quote = Some(c),
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(open + i + 1);
                    }
                }
                _ => {}
            },
        }
    }
    None
}

/// The column names a `select ... from ...` gives back: each item's alias,
/// or its last name part; `*` and `t.*` bring the columns of those tables.
fn selected_columns(inner: &str, schema: &Schema) -> Vec<Column> {
    let toks = tokens(inner);
    let Some(sel) = toks.iter().position(|t| t.0 == "select") else {
        return Vec::new();
    };
    // Top level `from` of this select (nested parens are skipped).
    let lower = inner.to_lowercase();
    let mut from_at = inner.len();
    let mut depth = 0i32;
    for (i, c) in lower.char_indices().skip(toks[sel].1.end) {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            'f' if depth == 0
                && lower[i..].starts_with("from")
                && !lower[..i].ends_with(|c: char| is_ident(c))
                && !lower[i + 4..].starts_with(|c: char| is_ident(c)) =>
            {
                from_at = i;
                break;
            }
            _ => {}
        }
    }
    let list = &inner[toks[sel].1.end..from_at];
    let refs = referenced_tables(&toks, usize::MAX);
    let mut out: Vec<Column> = Vec::new();
    let mut depth = 0i32;
    let mut item_start = 0;
    let mut items = Vec::new();
    for (i, c) in list.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                items.push(&list[item_start..i]);
                item_start = i + 1;
            }
            _ => {}
        }
    }
    items.push(&list[item_start..]);
    for item in items {
        let item = item.trim();
        if item == "*" || item.ends_with(".*") {
            let qual = item.strip_suffix(".*").map(|q| q.trim().to_lowercase());
            for r in &refs {
                if qual
                    .as_ref()
                    .is_some_and(|q| r.alias.as_ref() != Some(q) && &r.table != q)
                {
                    continue;
                }
                if let Some(t) = find_table(schema, &[], r.schema.as_deref(), &r.table) {
                    out.extend(t.columns.iter().cloned());
                }
            }
            continue;
        }
        // The last word is the name: `x as total`, `x total`, `o.status`.
        let words = tokens(item);
        let Some((last, _)) = words.last() else {
            continue;
        };
        if !last.chars().next().is_some_and(is_ident) || is_keyword(last) && words.len() > 1 {
            continue;
        }
        let name = last.rsplit('.').next().unwrap_or(last);
        // Keep the case the user wrote.
        let orig = item
            .rsplit(|c: char| !(is_ident(c) || c == '"'))
            .find(|w| !w.is_empty())
            .map(|w| w.trim_matches('"').to_string())
            .filter(|w| w.eq_ignore_ascii_case(name))
            .unwrap_or_else(|| name.to_string());
        let data_type = refs
            .iter()
            .filter_map(|r| find_table(schema, &[], r.schema.as_deref(), &r.table))
            .flat_map(|t| t.columns.iter())
            .find(|c| c.name.eq_ignore_ascii_case(&orig))
            .map(|c| c.data_type.clone())
            .unwrap_or_default();
        out.push(Column {
            name: orig,
            data_type,
        });
    }
    out
}

/// CTEs (`with recent as (select ...)`) and subqueries
/// (`from (select ...) t`) as tables with the columns they select.
fn derived_tables(stmt: &str, schema: &Schema) -> Vec<Table> {
    let toks = tokens(stmt);
    let mut out = Vec::new();
    for (k, (w, r)) in toks.iter().enumerate() {
        if w != "(" || toks.get(k + 1).map(|t| t.0.as_str()) != Some("select") {
            continue;
        }
        let Some(close) = closing_paren(stmt, r.start) else {
            continue;
        };
        // `name as (` …
        let cte = (k >= 2 && toks[k - 1].0 == "as")
            .then(|| toks[k - 2].0.clone())
            .filter(|n| !is_keyword(n) && n.chars().next().is_some_and(is_ident));
        // … or `) name` / `) as name`.
        let sub = || {
            let mut after = toks.iter().skip_while(|t| t.1.start < close);
            let mut next = after.next()?;
            if next.0 == "as" {
                next = after.next()?;
            }
            (!is_keyword(&next.0) && next.0.chars().next().is_some_and(is_ident))
                .then(|| next.0.clone())
        };
        let Some(name) = cte.or_else(sub) else {
            continue;
        };
        out.push(Table {
            schema: None,
            name,
            view: false,
            columns: selected_columns(&stmt[r.start + 1..close - 1], schema),
        });
    }
    out
}

/// Adds one suggestion: (items, label, kind, detail).
type Push<'a> = dyn FnMut(&mut Vec<Suggestion>, String, Kind, String) + 'a;

/// End of the identifier that starts at or before `at`: a pick replaces
/// the whole word, so accepting in the middle of `sta|tus` gives `status`,
/// not `statustus`.
fn word_end(text: &str, at: usize) -> usize {
    at + text[at..]
        .char_indices()
        .find(|(_, c)| !is_ident(*c))
        .map_or(text.len() - at, |(i, _)| i)
}

/// Suggestions for the caret at byte `offset`.
pub fn suggest(text: &str, offset: usize, schema: &Schema) -> Completion {
    let offset = floor_boundary(text, offset);
    let start = word_start(text, offset);
    let prefix = text[start..offset].to_lowercase();
    let mut replace = start..word_end(text, offset);
    // A name the user opened with a quote (`"Ord`) is replaced quote and all.
    let open_quote = text[..start]
        .chars()
        .next_back()
        .filter(|c| matches!(c, '"' | '`' | '['));
    if let Some(q) = open_quote {
        replace.start -= q.len_utf8();
        let close = match q {
            '[' => ']',
            c => c,
        };
        if text[replace.end..].starts_with(close) {
            replace.end += close.len_utf8();
        }
    }
    let empty = Completion {
        replace: replace.clone(),
        items: Vec::new(),
    };
    // Inside a quoted name the text is code for us, but `in_code` sees a
    // string for `"`; allow it there.
    if (!in_code(text, offset) && open_quote != Some('"'))
        || prefix.starts_with(|c: char| c.is_ascii_digit())
    {
        return empty;
    }
    let upper = !prefix.is_empty() && text[start..offset].chars().all(|c| !c.is_lowercase());

    // The statement around the caret (also when it is still being typed).
    let stmt_range = statement_at(text, offset).map_or(0..text.len(), |s| s.range);
    let stmt_start = stmt_range.start.min(start);
    let stmt_end = stmt_range.end.max(offset);
    let stmt = &text[stmt_start..stmt_end];
    let toks = tokens(stmt);
    let rel = start - stmt_start;
    let refs = referenced_tables(&toks, rel);
    let derived = derived_tables(stmt, schema);
    let quote = |name: &str| quote_ident(name, schema.quote);

    let matches = |label: &str| prefix.is_empty() || label.to_lowercase().starts_with(&prefix);
    let mut items: Vec<Suggestion> = Vec::new();
    let mut push = |items: &mut Vec<Suggestion>, label: String, kind: Kind, detail: String| {
        if matches(&label) && !items.iter().any(|s| s.label == label && s.kind == kind) {
            let insert = match kind {
                Kind::Table | Kind::View | Kind::Column => quote(&label),
                _ => label.clone(),
            };
            items.push(Suggestion {
                label,
                kind,
                detail,
                insert,
            });
        }
    };
    let columns_of = |items: &mut Vec<Suggestion>, push: &mut Push, t: &Table| {
        for c in &t.columns {
            let ty = c.data_type.to_lowercase();
            let detail = if ty.is_empty() {
                t.name.clone()
            } else {
                format!("{ty} · {}", t.name)
            };
            push(items, c.name.clone(), Kind::Column, detail);
        }
    };
    let table_of = |r: &Ref| find_table(schema, &derived, r.schema.as_deref(), &r.table);

    // `alias.` or `table.`: only that table's columns.
    if start > 0 && text[..start].ends_with('.') {
        let q_end = start - 1;
        let qual = text[word_start(text, q_end)..q_end].to_lowercase();
        // A subquery's own name wins over the table inside it.
        let table = derived
            .iter()
            .find(|t| t.name == qual)
            .or_else(|| {
                refs.iter()
                    .find(|r| r.alias.as_deref() == Some(qual.as_str()))
                    .and_then(table_of)
            })
            .or_else(|| {
                refs.iter()
                    .find(|r| r.alias.is_none() && r.table == qual)
                    .and_then(table_of)
            })
            .or_else(|| find_table(schema, &derived, None, &qual));
        if let Some(t) = table {
            columns_of(&mut items, &mut push, t);
        } else {
            // `public.` → the tables of that schema.
            for t in schema.tables.iter().filter(|t| {
                t.schema
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&qual))
            }) {
                push(
                    &mut items,
                    t.name.clone(),
                    if t.view { Kind::View } else { Kind::Table },
                    String::new(),
                );
            }
        }
        items.truncate(MAX_ITEMS);
        return Completion { replace, items };
    }

    // The word before the one being typed decides the context.
    let mut before = toks.iter().rev().filter(|(_, r)| r.end <= rel);
    let prev_tok = before.next();
    let prev = prev_tok.map(|(w, _)| w.as_str());
    let prev2 = before.next().map(|(w, _)| w.as_str());
    let prev3 = before.next().map(|(w, _)| w.as_str());
    let keyword = |k: &str| {
        if upper {
            k.to_uppercase()
        } else {
            k.to_string()
        }
    };

    // A new name goes here: after `AS`, or right after a table name (its
    // alias). Offer nothing for `AS`; after a table only the keywords that
    // can follow it, and only from two letters on.
    let new_name = prev == Some("as") && open_quote.is_none();
    let alias_slot = prev2.is_some_and(|p| TABLE_CONTEXT.contains(&p))
        && prev.is_some_and(|p| !is_keyword(p) && p.chars().next().is_some_and(is_ident));
    if new_name {
        return empty;
    }
    // `from orders o le|`: after a table and its alias, what follows a table.
    let name = |p: Option<&str>| {
        p.is_some_and(|p| !is_keyword(p) && p.chars().next().is_some_and(is_ident))
    };
    if prev3.is_some_and(|p| TABLE_CONTEXT.contains(&p)) && name(prev2) && name(prev) {
        for k in AFTER_TABLE.iter().filter(|k| **k != "as") {
            push(&mut items, keyword(k), Kind::Keyword, String::new());
        }
        items.retain(|s| s.label.to_lowercase() != prefix);
        return Completion { replace, items };
    }
    if alias_slot {
        // Empty only when asked for (Ctrl+Space): typing never opens it there.
        if prefix.is_empty() || prefix.chars().count() >= 2 {
            for k in AFTER_TABLE {
                push(&mut items, keyword(k), Kind::Keyword, String::new());
            }
        }
        items.retain(|s| s.label.to_lowercase() != prefix);
        return Completion { replace, items };
    }

    let tables_first = prev.is_some_and(|p| TABLE_CONTEXT.contains(&p));
    let columns_first = prev
        .is_some_and(|p| COLUMN_CONTEXT.contains(&p) || p.len() == 1 && ",=<>!+-*/(".contains(p));

    let add_tables = |items: &mut Vec<Suggestion>, push: &mut Push| {
        for t in &schema.tables {
            let kind = if t.view { Kind::View } else { Kind::Table };
            push(
                items,
                t.name.clone(),
                kind,
                t.schema.clone().unwrap_or_default(),
            );
        }
    };
    let add_ctes = |items: &mut Vec<Suggestion>, push: &mut Push| {
        for t in &derived {
            push(items, t.name.clone(), Kind::Table, "with".into());
        }
    };

    // `order by amount d|`: the direction first.
    if prev2 == Some("by") && prev.is_some_and(|p| !is_keyword(p)) {
        for k in ["asc", "desc"] {
            push(&mut items, keyword(k), Kind::Keyword, String::new());
        }
    }
    if tables_first {
        add_ctes(&mut items, &mut push);
        add_tables(&mut items, &mut push);
        for k in KEYWORDS {
            push(&mut items, keyword(k), Kind::Keyword, String::new());
        }
    } else if columns_first {
        let used: Vec<&Table> = refs.iter().filter_map(table_of).collect();
        if used.is_empty() {
            // `select |` before any FROM: every column, so the user can start anywhere.
            for t in &schema.tables {
                columns_of(&mut items, &mut push, t);
            }
        } else {
            for t in used {
                columns_of(&mut items, &mut push, t);
            }
        }
        for r in &refs {
            if let Some(a) = &r.alias {
                push(&mut items, a.clone(), Kind::Alias, "alias".into());
            }
        }
        for f in FUNCTIONS {
            push(&mut items, keyword(f), Kind::Function, "function".into());
        }
        for k in KEYWORDS {
            push(&mut items, keyword(k), Kind::Keyword, String::new());
        }
        add_tables(&mut items, &mut push);
    } else {
        for k in KEYWORDS {
            push(&mut items, keyword(k), Kind::Keyword, String::new());
        }
        for f in FUNCTIONS {
            push(&mut items, keyword(f), Kind::Function, "function".into());
        }
        add_tables(&mut items, &mut push);
    }
    // Typing a whole word should not offer that same word back.
    items.retain(|s| s.label.to_lowercase() != prefix);
    items.truncate(MAX_ITEMS);
    Completion { replace, items }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Found by fuzzing (S3): an insert reported as ending inside a
    /// multi-byte letter crashed the app.
    #[test]
    fn offsets_inside_a_letter_do_not_crash() {
        let text = "select ޔޔ from t";
        for offset in 0..=text.len() + 2 {
            for typed in ["a", "ޔ", "."] {
                let _ = should_trigger(text, offset, typed);
            }
            let c = suggest(text, offset, &schema());
            assert!(text.is_char_boundary(c.replace.start));
            assert!(text.is_char_boundary(c.replace.end));
        }
    }

    fn schema() -> Schema {
        let t = |name: &str, cols: &[&str]| Table {
            schema: Some("public".into()),
            name: name.into(),
            view: false,
            columns: cols
                .iter()
                .map(|c| Column {
                    name: c.to_string(),
                    data_type: "TEXT".into(),
                })
                .collect(),
        };
        Schema {
            tables: vec![
                t("orders", &["id", "status", "customer_id", "amount"]),
                t("customers", &["id", "email", "created_at"]),
            ],
            ..Default::default()
        }
    }

    fn labels(text: &str) -> Vec<String> {
        // `|` marks the caret.
        let at = text.find('|').unwrap();
        let text = text.replace('|', "");
        suggest(&text, at, &schema())
            .items
            .into_iter()
            .map(|s| s.label)
            .collect()
    }

    #[test]
    fn tables_after_from() {
        let l = labels("select * from o|");
        assert_eq!(l[0], "orders");
        assert!(!l.contains(&"customers".to_string()));
        assert_eq!(labels("select * from |")[..2], ["orders", "customers"]);
    }

    #[test]
    fn columns_of_the_used_tables_after_select_and_where() {
        let l = labels("select st| from orders");
        assert_eq!(l[0], "status");
        let l = labels("select * from customers where |");
        assert_eq!(l[..3], ["id", "email", "created_at"]);
        assert!(
            !l.contains(&"status".to_string()),
            "orders is not in this query"
        );
    }

    #[test]
    fn alias_dot_lists_that_tables_columns() {
        let l = labels("select c.| from orders o join customers c on c.id = o.customer_id");
        assert_eq!(l, ["id", "email", "created_at"]);
        let l = labels("select o.cu| from orders as o");
        assert_eq!(l, ["customer_id"]);
        // A table name works as its own qualifier.
        assert_eq!(labels("select orders.am| from orders"), ["amount"]);
        // And a schema name lists its tables.
        assert_eq!(labels("select * from public.c|"), ["customers"]);
    }

    #[test]
    fn keywords_follow_the_users_case() {
        assert_eq!(labels("SEL|")[0], "SELECT");
        assert_eq!(labels("sel|")[0], "select");
        assert!(labels("select * from orders gr|").contains(&"group by".to_string()));
    }

    #[test]
    fn replace_range_is_the_word() {
        let c = suggest("select o.cust", 13, &schema());
        assert_eq!(c.replace, 9..13);
    }

    #[test]
    fn quiet_in_strings_comments_and_numbers() {
        assert!(labels("select 'or|'").is_empty());
        assert!(labels("-- from or|").is_empty());
        assert!(labels("select 1|").is_empty());
        assert!(!should_trigger("select 1", 7, "1"));
        assert!(should_trigger("select o", 7, "o"));
        assert!(should_trigger("select o.", 8, "."));
        assert!(!should_trigger("select ", 6, " "));
        assert!(!should_trigger("-- o", 3, "o"));
    }

    fn schema2() -> Schema {
        let t = |s: &str, name: &str, cols: &[&str]| Table {
            schema: Some(s.into()),
            name: name.into(),
            view: false,
            columns: cols
                .iter()
                .map(|c| Column {
                    name: c.to_string(),
                    data_type: "TEXT".into(),
                })
                .collect(),
        };
        Schema {
            tables: vec![
                t("sales", "orders", &["id", "status", "Order Date"]),
                t("archive", "orders", &["old_id", "archived_at"]),
                t("public", "OrderItems", &["id", "qty"]),
            ],
            quote: QuoteStyle::Double,
        }
    }

    fn at(text: &str, schema: &Schema) -> Completion {
        let at = text.find('|').unwrap();
        suggest(&text.replace('|', ""), at, schema)
    }

    fn names(c: &Completion) -> Vec<&str> {
        c.items.iter().map(|s| s.label.as_str()).collect()
    }

    /// Typing an alias and pressing Enter must give a new line, not
    /// `order by`: a new name gets no menu.
    #[test]
    fn typing_a_new_name_opens_nothing() {
        let s = schema();
        assert!(names(&at("select * from orders o|", &s)).is_empty());
        assert!(names(&at("select * from orders c|", &s)).is_empty());
        assert!(names(&at("select * from orders as |", &s)).is_empty());
        assert!(names(&at("select amount as tot|", &s)).is_empty());
        assert!(names(&at("update orders o|", &s)).is_empty());
        // Two letters after a table: only what can follow a table.
        assert_eq!(names(&at("select * from orders wh|", &s)), ["where"]);
        assert_eq!(names(&at("select * from orders o le|", &s)), ["left join"]);
        assert_eq!(names(&at("select * from orders o w|", &s)), ["where"]);
        assert!(names(&at("select * from orders jo|", &s)).contains(&"join"));
        // Ctrl+Space right after a table.
        assert!(names(&at("select * from orders |", &s)).contains(&"where"));
    }

    #[test]
    fn schema_written_in_the_query_picks_the_table() {
        let s = schema2();
        assert_eq!(
            names(&at("select * from archive.orders a where a.|", &s)),
            ["old_id", "archived_at"]
        );
        assert_eq!(
            names(&at("select * from sales.orders a where a.|", &s)),
            ["id", "status", "Order Date"]
        );
        assert_eq!(
            names(&at("select a.| from archive.orders a", &s)),
            ["old_id", "archived_at"]
        );
    }

    #[test]
    fn ctes_and_subqueries_are_tables() {
        let s = schema();
        let c = at(
            "with recent as (select id, status as st from orders) select * from recent r where r.|",
            &s,
        );
        assert_eq!(names(&c), ["id", "st"]);
        let c = at(
            "with recent as (select * from customers) select r.| from recent r",
            &s,
        );
        assert_eq!(names(&c), ["id", "email", "created_at"]);
        let c = at(
            "select * from (select id, amount from orders) t where t.|",
            &s,
        );
        assert_eq!(names(&c), ["id", "amount"]);
        let c = at(
            "with recent as (select id from orders) select * from rec|",
            &s,
        );
        assert_eq!(names(&c)[0], "recent");
        // An unclosed subquery is ignored, not a crash.
        let _ = at("select * from (select id from orders t where t.|", &s);
    }

    #[test]
    fn a_pick_replaces_the_whole_word() {
        let c = at("select sta|tus from orders", &schema());
        assert_eq!(c.replace, 7..13);
        assert_eq!(c.items[0].insert, "status");
    }

    #[test]
    fn odd_names_are_inserted_quoted() {
        let s = schema2();
        let c = at("select * from sales.orders where Ord|", &s);
        assert_eq!(c.items[0].label, "Order Date");
        assert_eq!(c.items[0].insert, "\"Order Date\"");
        let c = at("select * from Ord|", &s);
        let item = c.items.iter().find(|i| i.label == "OrderItems").unwrap();
        assert_eq!(item.insert, "\"OrderItems\"");
        // Keywords never get quotes; plain names stay bare.
        assert!(c
            .items
            .iter()
            .any(|i| i.label == "order by" && i.insert == "order by"));
        let c = at("select * from orders where sta|", &s);
        assert_eq!(c.items[0].insert, "status");
        // Typed with its opening quote: the quote is replaced too.
        let c = at("select * from \"Ord|", &s);
        assert_eq!(c.replace, 14..18);
        let c = at("select * from \"Ord|\"", &s);
        assert_eq!(c.replace, 14..19);
        let my = Schema {
            quote: QuoteStyle::Backtick,
            ..schema2()
        };
        assert_eq!(
            at("select * from sales.orders where Ord|", &my).items[0].insert,
            "`Order Date`"
        );
    }

    /// Not connected yet, or tables not read: keywords and functions only.
    #[test]
    fn no_schema_still_helps() {
        let none = Schema::default();
        assert_eq!(at("sel|", &none).items[0].label, "select");
        assert!(at("select * from orders where cou|", &none)
            .items
            .iter()
            .any(|i| i.label == "count"));
        assert!(at("select * from o|", &none)
            .items
            .iter()
            .all(|i| i.kind == Kind::Keyword));
        assert!(at("select x.|", &none).items.is_empty());
    }

    #[test]
    fn direction_first_after_order_by_a_column() {
        assert_eq!(
            names(&at("select * from orders order by amount d|", &schema()))[0],
            "desc"
        );
    }

    #[test]
    fn a_typed_word_is_not_offered_back() {
        assert!(!labels("select * from orders|").contains(&"orders".to_string()));
    }
}
