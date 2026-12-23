//! "Preview affected rows" (DX-1): an UPDATE or DELETE becomes the SELECT
//! of the rows it would touch, with the same FROM, joins and WHERE.
//!
//! Like the danger classifier this reads keywords outside strings, comments
//! and brackets; it is not a full parser. It covers the common forms of
//! PostgreSQL, MySQL, SQLite, SQL Server and ClickHouse, and says so when it
//! cannot build a preview rather than guess.

/// A word at nesting depth 0, outside quotes and comments.
#[derive(Debug)]
pub(crate) struct Word {
    pub(crate) lower: String,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

/// Why no preview could be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewError {
    /// Not an UPDATE or DELETE.
    NotAChange,
    /// An UPDATE with no SET, or no table to read.
    NoTable,
    /// The preview itself would write (a data-changing WITH part).
    WouldWrite,
}

impl PreviewError {
    pub fn message(self) -> &'static str {
        match self {
            PreviewError::NotAChange => {
                "Preview works on UPDATE and DELETE: it shows the rows they would change."
            }
            PreviewError::NoTable => "Could not tell which table this statement changes.",
            PreviewError::WouldWrite => {
                "Its WITH part changes data too, so even the preview would write. Not run."
            }
        }
    }
}

/// The SELECT that reads the rows `statement` would change or delete. It
/// is always a plain read, or an error.
pub fn preview_select(statement: &str) -> Result<String, PreviewError> {
    let select = build_preview(statement)?;
    if crate::is_read_only(&select) {
        Ok(select)
    } else {
        Err(PreviewError::WouldWrite)
    }
}

fn build_preview(statement: &str) -> Result<String, PreviewError> {
    let sql = statement.trim().trim_end_matches(';').trim_end();
    let words = top_words(sql);
    let first = words.first().ok_or(PreviewError::NotAChange)?;
    // A leading WITH keeps its CTEs: they come before the UPDATE / DELETE.
    let k = match first.lower.as_str() {
        "update" | "delete" => 0,
        "with" => words
            .iter()
            .position(|w| matches!(w.lower.as_str(), "update" | "delete"))
            .ok_or(PreviewError::NotAChange)?,
        _ => return Err(PreviewError::NotAChange),
    };
    let prefix = &sql[..words[k].start];
    let after_top = skip_top(sql, &words, k);
    // SQL Server's TOP (n) limits the rows changed: the preview shows as many.
    let top = match words.get(k + 1) {
        Some(w) if w.lower == "top" && w.start < after_top.1 => sql[w.start..after_top.1].trim(),
        _ => "",
    };
    let head = if top.is_empty() {
        format!("{prefix}select ")
    } else {
        format!("{prefix}select {top} ")
    };
    let at = |name: &str, from: usize| {
        words[from..]
            .iter()
            .position(|w| w.lower == name)
            .map(|p| from + p)
    };
    // Where the rows end: clauses that only shape what a change returns.
    let end_at = |from: usize| -> usize {
        words[from..]
            .iter()
            .find(|w| matches!(w.lower.as_str(), "returning" | "option"))
            .map_or(sql.len(), |w| w.start)
    };

    if words[k].lower == "delete" {
        let from = at("from", after_top.0);
        let wh = at("where", after_top.0);
        let end = end_at(after_top.0);
        // `DELETE a FROM a JOIN b …` (SQL Server, MySQL): the rows of `a`.
        let (target, source_start) = match from {
            Some(f)
                if words[f].start > after_top.1
                    && !gap_is_blank(sql, after_top.1, words[f].start) =>
            {
                (sql[after_top.1..words[f].start].trim(), words[f].end)
            }
            Some(f) => ("", words[f].end),
            None => ("", after_top.1),
        };
        let stop = wh
            .or_else(|| order_or_limit(&words, source_start))
            .map_or(end, |w| words[w].start)
            .min(end);
        let mut source = sql[source_start..stop].trim().to_owned();
        // SQL Server: OUTPUT deleted.* before WHERE.
        if let Some(o) = find_in(&words, "output", source_start, stop) {
            source = sql[source_start..words[o].start].trim().to_owned();
        }
        // PostgreSQL: DELETE FROM t USING a, b → FROM t, a, b.
        let mut joined = false;
        if let Some(u) = find_in(&words, "using", source_start, stop) {
            let using = sql[words[u].end..stop].trim();
            let base = sql[source_start..words[u].start].trim();
            source = format!("{base}, {using}");
            joined = true;
            if target.is_empty() {
                return Ok(build(
                    &head,
                    &format!("{}.*", table_ref(base)?),
                    &source,
                    sql,
                    wh,
                    end,
                    &words,
                ));
            }
        }
        if source.is_empty() {
            return Err(PreviewError::NoTable);
        }
        let select = if !target.is_empty() {
            format!("{}.*", target.trim_end_matches(".*"))
        } else if joined || is_joined(&source) {
            format!("{}.*", table_ref(&source)?)
        } else {
            "*".to_owned()
        };
        return Ok(build(&head, &select, &source, sql, wh, end, &words));
    }

    // UPDATE target [alias] SET … [FROM …] [WHERE …]
    let set = at("set", after_top.0).ok_or(PreviewError::NoTable)?;
    let target = strip_hints(sql[after_top.1..words[set].start].trim());
    if target.is_empty() {
        return Err(PreviewError::NoTable);
    }
    let wh = at("where", set);
    let end = end_at(set);
    let stop = wh.map_or(end, |w| words[w].start);
    let from = find_in(&words, "from", words[set].end, stop);
    let (source, joined) = match from {
        Some(f) => {
            let mut list = sql[words[f].end..stop].trim();
            if let Some(o) = find_in(&words, "output", words[f].end, stop) {
                list = sql[words[f].end..words[o].start].trim();
            }
            let r = table_ref(target)?;
            // SQL Server repeats the target in FROM; PostgreSQL does not.
            if mentions(list, &r) {
                (list.to_owned(), true)
            } else {
                (format!("{target}, {list}"), true)
            }
        }
        None => (target.to_owned(), is_joined(target)),
    };
    let select = if joined && !is_joined_multi_target(target) {
        format!("{}.*", table_ref(target)?)
    } else {
        "*".to_owned()
    };
    Ok(build(&head, &select, &source, sql, wh, end, &words))
}

fn build(
    prefix: &str,
    select: &str,
    source: &str,
    sql: &str,
    wh: Option<usize>,
    end: usize,
    words: &[Word],
) -> String {
    let tail = match wh {
        Some(w) => format!(" {}", sql[words[w].start..end].trim()),
        None => {
            // MySQL: ORDER BY … LIMIT n with no WHERE.
            let order = words
                .iter()
                .find(|x| matches!(x.lower.as_str(), "order" | "limit") && x.start < end);
            order.map_or(String::new(), |o| format!(" {}", sql[o.start..end].trim()))
        }
    };
    format!("{prefix}{select} from {source}{tail}")
}

/// Past UPDATE / DELETE (word `k`) and a `TOP (n)`: the word index to search
/// from and the byte offset where the rest begins.
fn skip_top(sql: &str, words: &[Word], k: usize) -> (usize, usize) {
    let blank = |at: usize| at + (sql[at..].len() - sql[at..].trim_start().len());
    let after = blank(words[k].end);
    let w = match words.get(k + 1) {
        Some(w) if w.lower == "top" && w.start == after => w,
        _ => return (k + 1, after),
    };
    let rest = &sql[w.end..];
    let lead = rest.len() - rest.trim_start().len();
    let mut pos = w.end + lead;
    if sql[pos..].starts_with('(') {
        let mut depth = 0;
        for (j, c) in sql[pos..].char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        pos += j + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
    } else {
        pos += sql[pos..]
            .find(|c: char| c.is_whitespace())
            .unwrap_or(sql.len() - pos);
    }
    let next = words
        .iter()
        .position(|x| x.start >= pos)
        .unwrap_or(words.len());
    let rest = &sql[pos..];
    (next, pos + (rest.len() - rest.trim_start().len()))
}

/// MySQL's `ORDER BY … LIMIT n` on a change with no WHERE.
fn order_or_limit(words: &[Word], from: usize) -> Option<usize> {
    words
        .iter()
        .position(|w| w.start >= from && matches!(w.lower.as_str(), "order" | "limit"))
}

fn gap_is_blank(sql: &str, a: usize, b: usize) -> bool {
    sql[a..b].trim().is_empty()
}

fn find_in(words: &[Word], name: &str, from: usize, to: usize) -> Option<usize> {
    words
        .iter()
        .position(|w| w.lower == name && w.start >= from && w.end <= to)
}

/// SQL Server table hints: `t WITH (ROWLOCK)`.
fn strip_hints(target: &str) -> &str {
    let words = top_words(target);
    match words.iter().find(|w| w.lower == "with") {
        Some(w) => target[..w.start].trim(),
        None => target,
    }
}

fn is_joined(source: &str) -> bool {
    source.contains(',') && top_level_comma(source)
        || top_words(source).iter().any(|w| w.lower == "join")
}

/// MySQL's `UPDATE a JOIN b ON … SET …`: the join is the target itself.
fn is_joined_multi_target(target: &str) -> bool {
    is_joined(target)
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

/// What a `.*` names: the alias when there is one, else the table.
/// `public.orders o` → `o`; `orders AS o` → `o`; `"Order Items"` → itself.
fn table_ref(source: &str) -> Result<String, PreviewError> {
    // The first table of a list or join.
    let words = top_words(source);
    let cut = words
        .iter()
        .find(|w| {
            matches!(
                w.lower.as_str(),
                "join" | "inner" | "left" | "right" | "full" | "cross" | "natural" | "on"
            )
        })
        .map_or(source.len(), |w| w.start);
    let first = first_item(&source[..cut]);
    let parts = split_spaces(first);
    match parts.as_slice() {
        [] => Err(PreviewError::NoTable),
        [name] => Ok(name.to_string()),
        [_, as_, alias] if as_.eq_ignore_ascii_case("as") => Ok(alias.to_string()),
        [_, alias, ..] => Ok(alias.to_string()),
    }
}

fn first_item(s: &str) -> &str {
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for (i, c) in s.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"' | '`') => quote = Some(c),
            (None, '(' | '[') => depth += 1,
            (None, ')' | ']') => depth -= 1,
            (None, ',') if depth == 0 => return s[..i].trim(),
            _ => {}
        }
    }
    s.trim()
}

/// Splits on spaces outside quotes and brackets.
pub(crate) fn split_spaces(s: &str) -> Vec<&str> {
    let (mut out, mut start) = (Vec::new(), None::<usize>);
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for (i, c) in s.char_indices() {
        let blank = quote.is_none() && depth == 0 && c.is_whitespace();
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"' | '`') => quote = Some(c),
            (None, '(' | '[') => depth += 1,
            (None, ')' | ']') => depth -= 1,
            _ => {}
        }
        match (blank, start) {
            (true, Some(st)) => {
                out.push(&s[st..i]);
                start = None;
            }
            (false, None) => start = Some(i),
            _ => {}
        }
    }
    if let Some(st) = start {
        out.push(&s[st..]);
    }
    out
}

/// Whether `list` names `table_ref` as a word (case ignored).
fn mentions(list: &str, r: &str) -> bool {
    let r = r.to_ascii_lowercase();
    let lower = list.to_ascii_lowercase();
    lower
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '"' | '`' | '[' | ']' | '.')))
        .any(|w| w == r || w.rsplit('.').next() == Some(r.as_str()))
}

/// Words at depth 0, outside strings, quoted names and comments.
pub(crate) fn top_words(sql: &str) -> Vec<Word> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let (mut i, mut depth) = (0usize, 0i32);
    while i < b.len() {
        let c = b[i];
        match c {
            b'-' if b.get(i + 1) == Some(&b'-') => {
                i = sql[i..].find('\n').map_or(b.len(), |n| i + n);
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = sql[i + 2..].find("*/").map_or(b.len(), |n| i + 2 + n + 2);
                continue;
            }
            b'\'' | b'"' | b'`' => {
                let close = c;
                i += 1;
                while i < b.len() {
                    if b[i] == close {
                        if b.get(i + 1) == Some(&close) {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
                continue;
            }
            b'$' => {
                // Dollar quoting: $$ … $$ or $tag$ … $tag$.
                if let Some(len) = sql[i + 1..].find('$') {
                    let tag = &sql[i..i + 1 + len + 1];
                    if tag[1..tag.len() - 1]
                        .bytes()
                        .all(|x| x.is_ascii_alphanumeric() || x == b'_')
                    {
                        let body = i + tag.len();
                        i = sql[body..]
                            .find(tag)
                            .map_or(b.len(), |n| body + n + tag.len());
                        continue;
                    }
                }
                i += 1;
                continue;
            }
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            _ if c.is_ascii_alphabetic() || c == b'_' => {
                let start = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                if depth == 0 {
                    out.push(Word {
                        lower: sql[start..i].to_ascii_lowercase(),
                        start,
                        end: i,
                    });
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(sql: &str) -> String {
        preview_select(sql).unwrap()
    }

    #[test]
    fn simple_deletes_and_updates() {
        assert_eq!(
            p("delete from orders where status = 'old';"),
            "select * from orders where status = 'old'"
        );
        assert_eq!(
            p("UPDATE orders SET status = 'cancelled' WHERE id = 991"),
            "select * from orders WHERE id = 991"
        );
        assert_eq!(p("delete from orders"), "select * from orders");
        assert_eq!(
            p("update public.\"Order Items\" o set qty = 0 where o.qty < 0"),
            "select * from public.\"Order Items\" o where o.qty < 0"
        );
    }

    #[test]
    fn keywords_inside_strings_and_comments_do_not_count() {
        assert_eq!(
            p("update t set note = 'where from set' -- where\n where id = 1"),
            "select * from t where id = 1"
        );
        assert_eq!(
            p("delete from t where note = 'returning' and x in (select y from z where w)"),
            "select * from t where note = 'returning' and x in (select y from z where w)"
        );
    }

    #[test]
    fn returning_and_output_are_left_out() {
        assert_eq!(
            p("delete from t where id = 1 returning *"),
            "select * from t where id = 1"
        );
        assert_eq!(
            p("update t set a = 1 output inserted.* where id = 2"),
            "select * from t where id = 2"
        );
        assert_eq!(
            p("delete from t output deleted.id where id = 2"),
            "select * from t where id = 2"
        );
    }

    #[test]
    fn postgres_joins() {
        assert_eq!(
            p("update orders o set status = 'x' from customers c where c.id = o.customer_id and c.vip"),
            "select o.* from orders o, customers c where c.id = o.customer_id and c.vip"
        );
        assert_eq!(
            p("delete from orders o using customers c where c.id = o.customer_id"),
            "select o.* from orders o, customers c where c.id = o.customer_id"
        );
    }

    #[test]
    fn sql_server_forms() {
        assert_eq!(
            p("update top (10) dbo.orders set status = 'x' where id > 5"),
            "select top (10) * from dbo.orders where id > 5"
        );
        assert_eq!(
            p("update o set status = 'x' from dbo.orders o join dbo.customers c on c.id = o.cid where c.vip = 1"),
            "select o.* from dbo.orders o join dbo.customers c on c.id = o.cid where c.vip = 1"
        );
        assert_eq!(
            p("delete o from dbo.orders o join dbo.customers c on c.id = o.cid where c.gone = 1"),
            "select o.* from dbo.orders o join dbo.customers c on c.id = o.cid where c.gone = 1"
        );
        assert_eq!(
            p("delete [Order Items] where qty = 0"),
            "select * from [Order Items] where qty = 0"
        );
        assert_eq!(
            p("update t with (rowlock) set a = 1 where b = 2 option (maxdop 1)"),
            "select * from t where b = 2"
        );
    }

    #[test]
    fn mysql_forms() {
        assert_eq!(
            p("update orders o join customers c on c.id = o.cid set o.status = 'x' where c.vip"),
            "select * from orders o join customers c on c.id = o.cid where c.vip"
        );
        assert_eq!(
            p("delete from `log` where at < now() order by at limit 1000"),
            "select * from `log` where at < now() order by at limit 1000"
        );
        assert_eq!(
            p("delete from log order by at limit 10"),
            "select * from log order by at limit 10"
        );
    }

    #[test]
    fn ctes_stay_in_front() {
        assert_eq!(
            p("with old as (select id from orders where at < '2020-01-01') delete from orders where id in (select id from old)"),
            "with old as (select id from orders where at < '2020-01-01') select * from orders where id in (select id from old)"
        );
    }

    #[test]
    fn a_writing_with_part_is_never_run() {
        assert_eq!(
            preview_select(
                "with gone as (delete from a where x returning id) delete from b where id in (select id from gone)"
            ),
            Err(PreviewError::WouldWrite)
        );
    }

    #[test]
    fn other_statements_say_why_not() {
        assert_eq!(preview_select("select 1"), Err(PreviewError::NotAChange));
        assert_eq!(
            preview_select("drop table t"),
            Err(PreviewError::NotAChange)
        );
        assert_eq!(preview_select(""), Err(PreviewError::NotAChange));
        assert_eq!(preview_select("update t"), Err(PreviewError::NoTable));
        assert!(PreviewError::NotAChange
            .message()
            .contains("UPDATE and DELETE"));
    }
}
