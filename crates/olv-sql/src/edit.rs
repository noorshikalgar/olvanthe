//! Grid editing (DB-2): which one table a SELECT reads, so its rows can be
//! changed in the grid. Like the rest of this crate it reads keywords outside
//! strings, comments and brackets; anything it cannot place surely is left
//! read-only, with the reason in words.

use crate::preview::{split_spaces, top_words};

/// The table a result can be written back to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditSource {
    /// The name as written in the query (quotes kept), for the SQL we build.
    pub text: String,
    /// Its parts without quotes (`["public", "orders"]`), to look it up.
    pub parts: Vec<String>,
}

/// Why a result cannot be edited in the grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotEditable {
    NotSelect,
    NoTable,
    Joins,
    Subquery,
    Grouped,
    Distinct,
    Combined,
}

impl NotEditable {
    pub fn message(self) -> &'static str {
        match self {
            NotEditable::NotSelect => "only a SELECT from one table can be edited",
            NotEditable::NoTable => "could not tell which table it reads",
            NotEditable::Joins => "it reads more than one table",
            NotEditable::Subquery => "it reads from a subquery",
            NotEditable::Grouped => "it groups rows",
            NotEditable::Distinct => "it uses DISTINCT",
            NotEditable::Combined => "it combines results (UNION)",
        }
    }
}

/// The one table `select` reads, or why it is not one plain table.
pub fn edit_source(select: &str) -> Result<EditSource, NotEditable> {
    let sql = select.trim().trim_end_matches(';').trim_end();
    let words = top_words(sql);
    if words.first().map(|w| w.lower.as_str()) != Some("select") {
        return Err(NotEditable::NotSelect);
    }
    for w in &words {
        match w.lower.as_str() {
            "union" | "intersect" | "except" | "minus" => return Err(NotEditable::Combined),
            "group" | "having" => return Err(NotEditable::Grouped),
            "join" => return Err(NotEditable::Joins),
            "into" => return Err(NotEditable::NotSelect),
            _ => {}
        }
    }
    if words.get(1).is_some_and(|w| w.lower == "distinct") {
        return Err(NotEditable::Distinct);
    }
    let from = words
        .iter()
        .position(|w| w.lower == "from")
        .ok_or(NotEditable::NoTable)?;
    let start = words[from].end;
    let end = words[from + 1..]
        .iter()
        .find(|w| {
            matches!(
                w.lower.as_str(),
                "where"
                    | "order"
                    | "limit"
                    | "offset"
                    | "fetch"
                    | "for"
                    | "window"
                    | "qualify"
                    | "sample"
                    | "final"
                    | "format"
                    | "settings"
                    | "with"
                    | "option"
            )
        })
        .map_or(sql.len(), |w| w.start);
    let source = sql[start..end].trim();
    if source.is_empty() {
        return Err(NotEditable::NoTable);
    }
    if source.starts_with('(') {
        return Err(NotEditable::Subquery);
    }
    if top_level_comma(source) {
        return Err(NotEditable::Joins);
    }
    let items = split_spaces(source);
    let name = match items.as_slice() {
        [name] | [name, _] => *name,
        [name, as_, _] if as_.eq_ignore_ascii_case("as") => *name,
        _ => return Err(NotEditable::NoTable),
    };
    if name.contains('(') {
        // A table function, e.g. generate_series(1, 10).
        return Err(NotEditable::Subquery);
    }
    let parts = name_parts(name);
    if parts.is_empty() || parts.iter().any(String::is_empty) {
        return Err(NotEditable::NoTable);
    }
    Ok(EditSource {
        text: name.to_owned(),
        parts,
    })
}

fn top_level_comma(s: &str) -> bool {
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for c in s.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"' | '`') => quote = Some(c),
            (None, '(' | '[') => depth += 1,
            (None, ')' | ']') => depth -= 1,
            (None, ',') if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

/// `public."My Table"` → `["public", "My Table"]`.
fn name_parts(name: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut chars = name.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' | '`' | '[' => {
                let close = match c {
                    '[' => ']',
                    q => q,
                };
                while let Some(x) = chars.next() {
                    if x == close {
                        if close != ']' && chars.peek() == Some(&close) {
                            chars.next();
                            cur.push(close);
                            continue;
                        }
                        break;
                    }
                    cur.push(x);
                }
            }
            '.' => parts.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    parts.push(cur);
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(sql: &str) -> Vec<String> {
        edit_source(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}")).parts
    }

    #[test]
    fn one_table_reads_are_editable() {
        assert_eq!(ok("select * from orders"), ["orders"]);
        assert_eq!(ok("SELECT id, email FROM public.customers c WHERE id > 3 ORDER BY id LIMIT 50;"), ["public", "customers"]);
        assert_eq!(ok("select * from \"My Table\" as t"), ["My Table"]);
        assert_eq!(ok("select top 10 * from [dbo].[Order Lines]"), ["dbo", "Order Lines"]);
        assert_eq!(ok("select * from `shop`.`items` where a = 'x, y'"), ["shop", "items"]);
        assert_eq!(ok("-- note\nselect a from t for update"), ["t"]);
        assert_eq!(edit_source("select * from public.orders o").unwrap().text, "public.orders");
    }

    #[test]
    fn everything_else_says_why() {
        let no = |sql: &str| edit_source(sql).unwrap_err();
        assert_eq!(no("select * from a join b on a.id = b.id"), NotEditable::Joins);
        assert_eq!(no("select * from a, b"), NotEditable::Joins);
        assert_eq!(no("select status, count(*) from orders group by status"), NotEditable::Grouped);
        assert_eq!(no("select distinct status from orders"), NotEditable::Distinct);
        assert_eq!(no("select * from (select 1) q"), NotEditable::Subquery);
        assert_eq!(no("select * from generate_series(1, 3)"), NotEditable::Subquery);
        assert_eq!(no("select 1 union select 2"), NotEditable::Combined);
        assert_eq!(no("update t set a = 1"), NotEditable::NotSelect);
        assert_eq!(no("with x as (select 1) select * from x"), NotEditable::NotSelect);
        assert_eq!(no("select 1"), NotEditable::NoTable);
        // A subquery in WHERE is fine: the rows still come from one table.
        assert!(edit_source("select * from t where id in (select id from u join v on true)").is_ok());
    }
}
