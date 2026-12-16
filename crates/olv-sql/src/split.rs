use std::ops::Range;

/// One statement inside a script, as a byte range of the original text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    /// Byte range of the trimmed statement text, without the trailing `;`.
    pub range: Range<usize>,
}

impl Statement {
    pub fn text<'a>(&self, script: &'a str) -> &'a str {
        &script[self.range.clone()]
    }
}

/// Splits a script into statements. Empty statements (only whitespace or
/// comments) are dropped.
pub fn split(script: &str) -> Vec<Statement> {
    let mut out = Vec::new();
    let mut start = 0;
    for sep in boundaries(script) {
        push_trimmed(script, start..sep.start, &mut out);
        start = sep.end; // skip the `;` or the `GO` line
    }
    if start < script.len() {
        push_trimmed(script, start..script.len(), &mut out);
    }
    out
}

/// The statement the cursor is in, as used by "Run statement" (Ctrl+Enter).
///
/// A cursor sitting in the blank space right after a statement belongs to the
/// statement before it, so pressing Ctrl+Enter just after typing `;` works.
pub fn statement_at(script: &str, cursor: usize) -> Option<Statement> {
    let cursor = cursor.min(script.len());
    let stmts = split(script);
    // Exact hit first.
    if let Some(s) = stmts
        .iter()
        .find(|s| s.range.start <= cursor && cursor <= s.range.end)
    {
        return Some(s.clone());
    }
    // Otherwise the nearest statement that ends before the cursor, unless a
    // later statement starts on the same line.
    let before = stmts.iter().rev().find(|s| s.range.end <= cursor);
    let after = stmts.iter().find(|s| s.range.start >= cursor);
    match (before, after) {
        (Some(b), Some(a)) => {
            let gap_before = &script[b.range.end..cursor];
            let gap_after = &script[cursor..a.range.start];
            if gap_before.contains('\n') && !gap_after.contains('\n') {
                Some(a.clone())
            } else {
                Some(b.clone())
            }
        }
        (Some(b), None) => Some(b.clone()),
        (None, Some(a)) => Some(a.clone()),
        (None, None) => None,
    }
}

fn push_trimmed(script: &str, range: Range<usize>, out: &mut Vec<Statement>) {
    let raw = &script[range.clone()];
    if !has_code(raw) {
        return;
    }
    let lead = raw.len() - raw.trim_start().len();
    let trail = raw.len() - raw.trim_end().len();
    if lead + trail >= raw.len() {
        return;
    }
    out.push(Statement {
        range: range.start + lead..range.end - trail,
    });
}

/// True when the text holds something other than whitespace and comments.
fn has_code(text: &str) -> bool {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            // Any Unicode space (U+00A0 from a web page, U+000B…), the same
            // set `trim` removes, or a blank statement gets a backwards range.
            c if !c.is_ascii() => {
                let ch = text[i..].chars().next().unwrap_or('x');
                if !ch.is_whitespace() {
                    return true;
                }
                i += ch.len_utf8();
            }
            c if c.is_ascii_whitespace() || c == 0x0b => i += 1,
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
            }
            _ => return true,
        }
    }
    false
}

/// Whether byte `offset` is in plain SQL, not inside a string, a quoted name
/// or a comment. Autocomplete stays quiet in those.
pub fn in_code(script: &str, offset: usize) -> bool {
    let b = script.as_bytes();
    let offset = offset.min(b.len());
    let mut i = 0;
    while i < offset {
        // Each region is `start..end`; `closed` says whether it ended with
        // its delimiter. A caret at `end` of an open region is still inside.
        let (end, closed) = match b[i] {
            q @ (b'\'' | b'"' | b'`') => {
                let end = skip_quoted(b, i);
                (end, end > i + 1 && b[end - 1] == q)
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                let mut j = i;
                while j < b.len() && b[j] != b'\n' {
                    j += 1;
                }
                (j, false)
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let mut j = i + 2;
                while j + 1 < b.len() && !(b[j] == b'*' && b[j + 1] == b'/') {
                    j += 1;
                }
                let end = (j + 2).min(b.len());
                (end, end >= i + 4 && &b[end - 2..end] == b"*/")
            }
            b'$' => {
                let end = skip_dollar_quoted(b, i);
                (end, end < b.len() || b[end - 1] == b'$')
            }
            _ => (i + 1, true),
        };
        if i < offset && (offset < end || (offset == end && !closed)) {
            return false;
        }
        i = end.max(i + 1);
    }
    true
}

/// Every separator that ends a statement: a `;`, or a line holding only
/// `GO` (SQL Server's batch separator, as SSMS and sqlcmd use it; an
/// optional repeat count after it is ignored).
fn boundaries(script: &str) -> Vec<Range<usize>> {
    let b = script.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    // Only spaces so far on this line.
    let mut line_blank = true;
    while i < b.len() {
        match b[i] {
            b';' => {
                out.push(i..i + 1);
                i += 1;
                line_blank = false;
            }
            b'\n' => {
                i += 1;
                line_blank = true;
            }
            c if c.is_ascii_whitespace() => i += 1,
            b'g' | b'G' if line_blank => match go_line(b, i) {
                Some(end) => {
                    out.push(i..end);
                    i = end;
                }
                None => {
                    i += 1;
                    line_blank = false;
                }
            },
            b'\'' | b'"' | b'`' => {
                i = skip_quoted(b, i);
                line_blank = false;
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(b.len());
                line_blank = false;
            }
            b'$' => {
                i = skip_dollar_quoted(b, i);
                line_blank = false;
            }
            _ => {
                i += 1;
                line_blank = false;
            }
        }
    }
    out
}

/// When `GO` at `i` (first thing on its line) is the whole line, with
/// optional spaces, a repeat count and a `--` comment, the end of that line.
fn go_line(b: &[u8], i: usize) -> Option<usize> {
    if !b.get(i + 1).is_some_and(|c| c.eq_ignore_ascii_case(&b'o')) {
        return None;
    }
    let mut j = i + 2;
    while j < b.len() && (b[j] == b' ' || b[j] == b'\t' || b[j].is_ascii_digit()) {
        if b[j].is_ascii_digit() && b[j - 1].is_ascii_alphabetic() {
            return None; // `go2` is a name
        }
        j += 1;
    }
    if b[j..].starts_with(b"--") {
        while j < b.len() && b[j] != b'\n' {
            j += 1;
        }
    }
    match b.get(j) {
        None => Some(j),
        Some(b'\r') if b.get(j + 1) == Some(&b'\n') => Some(j),
        Some(b'\n') => Some(j),
        _ => None,
    }
}

/// Skips a quoted string starting at `i`. A doubled quote is an escape.
fn skip_quoted(b: &[u8], i: usize) -> usize {
    let q = b[i];
    let mut j = i + 1;
    while j < b.len() {
        if b[j] == b'\\' && q == b'\'' {
            j += 2;
            continue;
        }
        if b[j] == q {
            if b.get(j + 1) == Some(&q) {
                j += 2;
                continue;
            }
            return j + 1;
        }
        j += 1;
    }
    b.len()
}

/// Skips `$tag$ … $tag$` when `i` starts a dollar quote; otherwise moves one byte.
fn skip_dollar_quoted(b: &[u8], i: usize) -> usize {
    let mut j = i + 1;
    while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
        j += 1;
    }
    if j >= b.len() || b[j] != b'$' {
        return i + 1; // `$1` parameter or a lone `$`
    }
    if j > i + 1 && b[i + 1].is_ascii_digit() {
        return i + 1; // `$1$` is not a valid tag
    }
    let tag = &b[i..=j];
    let mut k = j + 1;
    while k + tag.len() <= b.len() {
        if &b[k..k + tag.len()] == tag {
            return k + tag.len();
        }
        k += 1;
    }
    b.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SSMS and sqlcmd scripts end each batch with a `GO` line.
    #[test]
    fn go_lines_separate_batches() {
        let script = "create table t (a int)\ninsert into t values (1)\nGO\nselect * from t\n  go 2  \r\nselect 2 -- x\nGo -- done\n";
        let texts: Vec<&str> = split(script).iter().map(|s| s.text(script)).collect();
        assert_eq!(
            texts,
            vec![
                "create table t (a int)\ninsert into t values (1)",
                "select * from t",
                "select 2 -- x",
            ]
        );
        // Not a separator: inside a string or comment, part of a line, a name.
        for s in [
            "select 'a\ngo\nb'",
            "select 1 /*\ngo\n*/",
            "select go from t",
            "select 1\ngoto_x",
            "select 1\ngo2",
            "exec x\n go on",
        ] {
            assert_eq!(split(s).len(), 1, "{s:?}");
        }
    }

    /// Found by fuzzing (S3): a non-breaking space after the last `;` (common
    /// in SQL pasted from a web page) came back as a backwards range, and
    /// Run all crashed slicing it.
    #[test]
    fn unicode_spaces_are_not_a_statement() {
        for script in [
            "select 1;\u{a0}",
            "select 1;\u{3000}\n",
            "\u{b};select 2",
            "\u{a0}/* c */\u{2003}-- d\n;select 3",
        ] {
            let stmts = split(script);
            assert_eq!(stmts.len(), 1, "{script:?} -> {stmts:?}");
            assert!(stmts[0].text(script).starts_with("select"));
            for c in 0..=script.len() {
                if script.is_char_boundary(c) {
                    let _ = statement_at(script, c).map(|s| s.text(script).len());
                }
            }
        }
    }

    fn texts(s: &str) -> Vec<&str> {
        split(s).iter().map(|st| st.text(s)).collect()
    }

    #[test]
    fn splits_simple_script() {
        assert_eq!(texts("select 1; select 2;"), vec!["select 1", "select 2"]);
    }

    #[test]
    fn keeps_last_statement_without_semicolon() {
        assert_eq!(texts("select 1;\nselect 2"), vec!["select 1", "select 2"]);
    }

    #[test]
    fn ignores_semicolons_in_strings_and_comments() {
        let s = "select ';', \"a;b\" -- x;y\nfrom t; /* ; */ select 2";
        assert_eq!(
            texts(s),
            vec!["select ';', \"a;b\" -- x;y\nfrom t", "/* ; */ select 2"]
        );
    }

    #[test]
    fn handles_doubled_quotes() {
        assert_eq!(
            texts("select 'it''s; fine'; select 2"),
            vec!["select 'it''s; fine'", "select 2"]
        );
    }

    #[test]
    fn handles_dollar_quoting() {
        let s = "create function f() returns int as $$ begin; return 1; end; $$ language plpgsql; select 1";
        assert_eq!(texts(s).len(), 2);
        let s2 = "do $body$ begin; end $body$; select $1";
        assert_eq!(texts(s2), vec!["do $body$ begin; end $body$", "select $1"]);
    }

    #[test]
    fn drops_comment_only_statements() {
        assert_eq!(texts("-- only a comment\n;  ;select 1"), vec!["select 1"]);
    }

    #[test]
    fn statement_at_cursor() {
        let s = "select 1;\n\nselect 2;\nselect 3";
        assert_eq!(statement_at(s, 3).unwrap().text(s), "select 1");
        // Right after `;` on the same line belongs to the statement before.
        assert_eq!(statement_at(s, 9).unwrap().text(s), "select 1");
        // On the blank line before `select 2`: next statement starts on a later line,
        // so the previous one wins.
        assert_eq!(statement_at(s, 10).unwrap().text(s), "select 1");
        assert_eq!(statement_at(s, 14).unwrap().text(s), "select 2");
        assert_eq!(statement_at(s, s.len()).unwrap().text(s), "select 3");
        assert!(statement_at("  -- nothing", 2).is_none());
    }
}
