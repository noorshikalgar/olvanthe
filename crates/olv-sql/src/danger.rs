/// Why a statement needs a confirmation before it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DangerKind {
    /// `UPDATE` with no `WHERE`: every row changes.
    UpdateWithoutWhere,
    /// `DELETE` with no `WHERE`: every row goes.
    DeleteWithoutWhere,
    Drop,
    Truncate,
    Alter,
}

impl DangerKind {
    pub fn message(self) -> &'static str {
        match self {
            DangerKind::UpdateWithoutWhere => "UPDATE without WHERE changes every row",
            DangerKind::DeleteWithoutWhere => "DELETE without WHERE deletes every row",
            DangerKind::Drop => "DROP removes the object and its data",
            DangerKind::Truncate => "TRUNCATE deletes every row",
            DangerKind::Alter => "ALTER changes the schema",
        }
    }
}

/// Result of classifying one statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Danger {
    pub kind: DangerKind,
    /// The table the statement targets, when it could be read.
    pub target: Option<String>,
}

/// Classifies one statement (already split). Returns `None` for statements
/// that only read, or that write with a `WHERE` clause.
///
/// It works on keywords outside strings and comments; it is a guard rail,
/// not a parser, so it errs on the side of asking.
pub fn classify(statement: &str) -> Option<Danger> {
    let words = keywords(statement);
    // After a leading WITH … AS (…) prefix, the statement is whatever
    // data-changing verb follows; with none, it only reads.
    let verb_at = if words.first()? == "with" {
        words
            .iter()
            .position(|w| matches!(w.as_str(), "update" | "delete" | "insert"))?
    } else {
        0
    };
    let verb = words[verb_at].as_str();
    let rest = &words[verb_at + 1..];
    let has_where = rest.iter().any(|w| w == "where");
    match verb {
        "update" if !has_where => Some(Danger {
            kind: DangerKind::UpdateWithoutWhere,
            target: rest.iter().find(|w| *w != "only").cloned(),
        }),
        "delete" if !has_where => Some(Danger {
            kind: DangerKind::DeleteWithoutWhere,
            target: rest
                .iter()
                .skip_while(|w| *w != "from")
                .nth(1)
                .filter(|w| *w != "only")
                .cloned(),
        }),
        "drop" => Some(Danger {
            kind: DangerKind::Drop,
            target: rest.get(1).cloned(),
        }),
        "truncate" => Some(Danger {
            kind: DangerKind::Truncate,
            target: rest.iter().find(|w| *w != "table" && *w != "only").cloned(),
        }),
        "alter" => Some(Danger {
            kind: DangerKind::Alter,
            target: rest.get(1).cloned(),
        }),
        _ => None,
    }
}

/// True when the statement only reads: `SELECT`, `WITH … SELECT`, `SHOW`,
/// `EXPLAIN` (without `ANALYZE`), `VALUES`, `TABLE`, `DESCRIBE`. Manual-commit
/// mode opens a transaction before the first statement that is not read-only,
/// and read-only connections refuse the rest.
pub fn is_read_only(statement: &str) -> bool {
    let words = keywords(statement);
    let Some(first) = words.first() else {
        return true;
    };
    match first.as_str() {
        "select" | "show" | "values" | "table" | "describe" | "desc" => {
            // `SELECT … INTO new_table` creates a table.
            !(first == "select" && words.iter().any(|w| w == "into"))
        }
        "explain" => !words.iter().any(|w| w == "analyze" || w == "analyse"),
        "with" => !words
            .iter()
            .any(|w| matches!(w.as_str(), "insert" | "update" | "delete" | "merge")),
        _ => false,
    }
}

/// Lower-cased words outside strings and comments. Quoted identifiers are
/// kept with their quotes removed.
fn keywords(s: &str) -> Vec<String> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'-' && b.get(i + 1) == Some(&b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i += 2;
        } else if c == b'\'' {
            i += 1;
            while i < b.len() && !(b[i] == b'\'' && b.get(i + 1) != Some(&b'\'')) {
                i += if b[i] == b'\'' { 2 } else { 1 };
            }
            i += 1;
        } else if c == b'"' || c == b'`' || c == b'[' {
            let close = if c == b'[' { b']' } else { c };
            let start = i + 1;
            i += 1;
            while i < b.len() && b[i] != close {
                i += 1;
            }
            out.push(s[start..i.min(s.len())].to_lowercase());
            i += 1;
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'.') {
                i += 1;
            }
            out.push(s[start..i].to_lowercase());
        } else {
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(s: &str) -> Option<DangerKind> {
        classify(s).map(|d| d.kind)
    }

    #[test]
    fn reads_are_safe() {
        assert_eq!(kind("select * from orders"), None);
        assert_eq!(kind("with x as (select 1) select * from x"), None);
    }

    #[test]
    fn writes_with_where_are_safe() {
        assert_eq!(kind("update orders set status = 'x' where id = 1"), None);
        assert_eq!(kind("DELETE FROM orders WHERE id = 1"), None);
    }

    #[test]
    fn catches_missing_where() {
        let d = classify("update orders set status = 'cancelled'").unwrap();
        assert_eq!(d.kind, DangerKind::UpdateWithoutWhere);
        assert_eq!(d.target.as_deref(), Some("orders"));
        let d = classify("DELETE FROM public.order_items").unwrap();
        assert_eq!(d.kind, DangerKind::DeleteWithoutWhere);
        assert_eq!(d.target.as_deref(), Some("public.order_items"));
    }

    #[test]
    fn where_inside_a_string_does_not_count() {
        assert_eq!(
            kind("update t set note = 'where am i'"),
            Some(DangerKind::UpdateWithoutWhere)
        );
        assert_eq!(
            kind("delete from t -- where id = 1"),
            Some(DangerKind::DeleteWithoutWhere)
        );
    }

    #[test]
    fn catches_ddl() {
        assert_eq!(kind("drop table orders"), Some(DangerKind::Drop));
        assert_eq!(
            classify("TRUNCATE TABLE logs").unwrap().target.as_deref(),
            Some("logs")
        );
        assert_eq!(
            kind("alter table orders add column x int"),
            Some(DangerKind::Alter)
        );
    }

    #[test]
    fn read_only_detection() {
        for s in [
            "select 1",
            "  -- hi\nSELECT * from t",
            "with x as (select 1) select * from x",
            "show search_path",
            "explain select 1",
            "",
        ] {
            assert!(is_read_only(s), "{s}");
        }
        for s in [
            "insert into t values (1)",
            "update t set a = 1 where id = 2",
            "with d as (delete from t returning *) select * from d",
            "select * into t2 from t",
            "explain analyze delete from t",
            "create table t (a int)",
            "begin",
        ] {
            assert!(!is_read_only(s), "{s}");
        }
        // A word inside a string does not count.
        assert!(is_read_only("select 'insert into' as x"));
    }

    #[test]
    fn cte_followed_by_delete() {
        assert_eq!(
            kind("with old as (select id from t) delete from t"),
            Some(DangerKind::DeleteWithoutWhere)
        );
    }
}
