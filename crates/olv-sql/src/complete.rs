//! Context-aware SQL suggestions.
//!
//! Pure functions: the app hands over the editor text, the caret and what it
//! knows about the schema, and gets back the range to replace and a ranked
//! list. What we suggest depends on where the caret is:
//!
//! - after `FROM`, `JOIN`, `INTO`, `UPDATE`: tables first;
//! - after `SELECT`, `WHERE`, `ON`, `BY`, a comma or an operator: columns of
//!   the tables the statement uses, then functions;
//! - after `alias.` or `table.`: only that table's columns;
//! - elsewhere: keywords, then functions and tables.

use std::ops::Range;

use crate::split::{in_code, statement_at};

#[derive(Debug, Clone, Default)]
pub struct Schema {
    pub tables: Vec<Table>,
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

/// `(table, alias)` pairs the statement reads from.
fn referenced_tables(
    toks: &[(String, Range<usize>)],
    before: usize,
) -> Vec<(String, Option<String>)> {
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
                    let table = name.rsplit('.').next().unwrap_or(name).to_string();
                    let mut j = i + 2;
                    if toks.get(j).is_some_and(|t| t.0 == "as") {
                        j += 1;
                    }
                    let alias = toks
                        .get(j)
                        .filter(|t| !is_keyword(&t.0) && t.0.chars().next().is_some_and(is_ident))
                        .map(|t| t.0.clone());
                    out.push((table, alias));
                }
            }
        }
        i += 1;
    }
    out
}

fn find_table<'a>(schema: &'a Schema, name: &str) -> Option<&'a Table> {
    schema
        .tables
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case(name))
}

/// Suggestions for the caret at byte `offset`.
/// Adds one suggestion: (items, label, kind, detail).
type Push<'a> = dyn FnMut(&mut Vec<Suggestion>, String, Kind, String) + 'a;

pub fn suggest(text: &str, offset: usize, schema: &Schema) -> Completion {
    let offset = floor_boundary(text, offset);
    let start = word_start(text, offset);
    let prefix = text[start..offset].to_lowercase();
    let empty = Completion {
        replace: start..offset,
        items: Vec::new(),
    };
    if !in_code(text, offset) || prefix.starts_with(|c: char| c.is_ascii_digit()) {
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

    let matches = |label: &str| prefix.is_empty() || label.to_lowercase().starts_with(&prefix);
    let mut items: Vec<Suggestion> = Vec::new();
    let mut push = |items: &mut Vec<Suggestion>, label: String, kind: Kind, detail: String| {
        if matches(&label) && !items.iter().any(|s| s.label == label && s.kind == kind) {
            items.push(Suggestion {
                label,
                kind,
                detail,
            });
        }
    };
    let columns_of = |items: &mut Vec<Suggestion>, push: &mut Push, t: &Table| {
        for c in &t.columns {
            push(
                items,
                c.name.clone(),
                Kind::Column,
                format!("{} · {}", c.data_type.to_lowercase(), t.name),
            );
        }
    };

    // `alias.` or `table.`: only that table's columns.
    if start > 0 && text[..start].ends_with('.') {
        let q_end = start - 1;
        let qual = text[word_start(text, q_end)..q_end].to_lowercase();
        let table = refs
            .iter()
            .find(|(_, a)| a.as_deref() == Some(qual.as_str()))
            .and_then(|(t, _)| find_table(schema, t))
            .or_else(|| find_table(schema, &qual));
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
        return Completion {
            replace: start..offset,
            items,
        };
    }

    // The word before the one being typed decides the context.
    let prev = toks
        .iter()
        .rev()
        .find(|(_, r)| r.end <= rel)
        .map(|(w, _)| w.as_str());
    let tables_first = prev.is_some_and(|p| TABLE_CONTEXT.contains(&p));
    let columns_first = prev
        .is_some_and(|p| COLUMN_CONTEXT.contains(&p) || p.len() == 1 && ",=<>!+-*/(".contains(p));

    let keyword = |k: &str| {
        if upper {
            k.to_uppercase()
        } else {
            k.to_string()
        }
    };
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

    if tables_first {
        add_tables(&mut items, &mut push);
        for k in KEYWORDS {
            push(&mut items, keyword(k), Kind::Keyword, String::new());
        }
    } else if columns_first {
        let used: Vec<&Table> = refs
            .iter()
            .filter_map(|(t, _)| find_table(schema, t))
            .collect();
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
        for (_, alias) in &refs {
            if let Some(a) = alias {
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
    Completion {
        replace: start..offset,
        items,
    }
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

    #[test]
    fn a_typed_word_is_not_offered_back() {
        assert!(!labels("select * from orders|").contains(&"orders".to_string()));
    }
}
