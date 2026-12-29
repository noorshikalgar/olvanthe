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
    // A T-SQL batch holds several statements with no `;` between them:
    // check each one.
    let all = words(statement);
    let mut start = 0;
    for i in 1..=all.len() {
        if i == all.len() || starts_statement(&all, start, i) {
            let part: Vec<String> = all[start..i].iter().map(|(w, _)| w.clone()).collect();
            if let Some(d) = classify_one(&part) {
                return Some(d);
            }
            start = i;
        }
    }
    None
}

/// Whether word `i` begins a new data-changing statement inside a batch
/// whose current statement began at `start`, rather than being part of it
/// (`ON DELETE CASCADE`, `FOR UPDATE`, MySQL's `ON DUPLICATE KEY UPDATE`,
/// MERGE's `THEN UPDATE`). A CREATE (procedure, trigger, view) holds a body
/// that runs later, and a GRANT lists privileges: neither is split.
fn starts_statement(all: &[(String, bool)], start: usize, i: usize) -> bool {
    let (w, quoted) = &all[i];
    if *quoted
        || !matches!(
            w.as_str(),
            "update" | "delete" | "drop" | "truncate" | "alter"
        )
    {
        return false;
    }
    if matches!(
        all[start].0.as_str(),
        "create" | "grant" | "revoke" | "deny"
    ) {
        return false;
    }
    let before = all[i - 1].0.as_str();
    !matches!(
        before,
        "on" | "for" | "after" | "before" | "instead" | "of" | "or" | "then" | "key"
    )
}

fn classify_one(words: &[String]) -> Option<Danger> {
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

/// Words that change data or run code, wherever they appear.
const WRITES: &[&str] = &[
    "insert",
    "update",
    "delete",
    "merge",
    "drop",
    "create",
    "alter",
    "truncate",
    "exec",
    "execute",
    "call",
    "grant",
    "revoke",
    "deny",
    "into",
    "bulk",
    "dbcc",
    "backup",
    "restore",
    "kill",
    "shutdown",
    "reconfigure",
    "writetext",
    "updatetext",
    "openquery",
    "openrowset",
    "opendatasource",
    "lock",
    // T-SQL: switch a trigger, Service Broker reads that take messages off
    // a queue, and conversations.
    "disable",
    "enable",
    "receive",
    "send",
    "conversation",
    "dialog",
];

/// Server functions that change something although they are called from a
/// SELECT. Matched by the last part of the name (`pg_catalog.set_config`).
/// The server's read-only mode stops few of them: `set_config` turns that
/// mode off, `dblink` writes through a new connection of its own, and the
/// rest end sessions, reload settings or write server files.
const SIDE_EFFECTS: &[&str] = &[
    "set_config",
    "dblink",
    "dblink_exec",
    "dblink_send_query",
    "dblink_connect",
    "dblink_connect_u",
    "pg_terminate_backend",
    "pg_cancel_backend",
    "pg_reload_conf",
    "pg_rotate_logfile",
    "pg_switch_wal",
    "pg_create_restore_point",
    "pg_promote",
    "pg_create_physical_replication_slot",
    "pg_create_logical_replication_slot",
    "pg_drop_replication_slot",
    "pg_logical_emit_message",
    "pg_stat_reset",
    "pg_stat_reset_shared",
    "pg_stat_reset_single_table_counters",
    "pg_file_write",
    "pg_file_rename",
    "pg_file_unlink",
    "lo_import",
    "lo_export",
    "lo_unlink",
    "lo_create",
    "lo_creat",
    "lo_put",
    "lo_from_bytea",
    "lo_truncate",
    "lowrite",
];

/// True when the statement only reads: `SELECT`, `WITH … SELECT`, `SHOW`,
/// `EXPLAIN` (without `ANALYZE`), `VALUES`, `TABLE`, `DESCRIBE`. Manual-commit
/// mode opens a transaction before the first statement that is not read-only,
/// and read-only connections refuse the rest.
pub fn is_read_only(statement: &str) -> bool {
    let all = words(statement);
    // Anywhere, not just first: a T-SQL batch (`select 1` then `delete from t`
    // on the next line) is one statement to the splitter.
    if all
        .iter()
        .any(|(w, quoted)| !quoted && WRITES.contains(&w.as_str()))
    {
        return false;
    }
    if all.iter().any(|(w, quoted)| {
        !quoted && SIDE_EFFECTS.contains(&w.rsplit('.').next().unwrap_or(w))
    }) {
        return false;
    }
    let words: Vec<String> = all.into_iter().map(|(w, _)| w).collect();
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

/// Lower-cased words outside strings and comments, each marked `true` when
/// it was a quoted name (`"x"`, `` `x` ``, `[x]`, quotes removed): a column
/// called `[delete]` is not a DELETE.
///
/// MySQL and MariaDB run what is inside `/*! … */`, `/*!50000 … */` and
/// `/*M! … */`, so those are read as code here, not as comments (for other
/// engines that only makes the checks stricter).
fn words(s: &str) -> Vec<(String, bool)> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut in_exec = false;
    while i < b.len() {
        let c = b[i];
        if c == b'/' && b.get(i + 1) == Some(&b'*') && exec_marker(&b[i + 2..]).is_some() {
            i += 2 + exec_marker(&b[i + 2..]).unwrap_or(0);
            in_exec = true;
        } else if in_exec && c == b'*' && b.get(i + 1) == Some(&b'/') {
            in_exec = false;
            i += 2;
        } else if c == b'-' && b.get(i + 1) == Some(&b'-') {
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
            out.push((s[start..i.min(s.len())].to_lowercase(), true));
            i += 1;
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'.') {
                i += 1;
            }
            out.push((s[start..i].to_lowercase(), false));
        } else {
            i += 1;
        }
    }
    out
}

/// Length of `!`, `!50000` or `M!100100` at the start of a block comment's
/// body: the comments MySQL and MariaDB run.
fn exec_marker(b: &[u8]) -> Option<usize> {
    let bang = match b {
        [b'!', ..] => 1,
        [b'M', b'!', ..] => 2,
        _ => return None,
    };
    Some(bang + b[bang..].iter().take_while(|c| c.is_ascii_digit()).count())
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

    /// T-SQL runs a batch of statements with no `;` between them; each one
    /// is checked, not just the first.
    #[test]
    fn every_statement_of_a_batch_counts() {
        assert_eq!(
            kind("select * from t\ndelete from t"),
            Some(DangerKind::DeleteWithoutWhere)
        );
        assert_eq!(
            kind("declare @x int = 1\nupdate orders set paid = 1"),
            Some(DangerKind::UpdateWithoutWhere)
        );
        assert_eq!(kind("select 1\ndrop table t"), Some(DangerKind::Drop));
        assert!(!is_read_only("select * from t\ndelete from t where id = 1"));
        assert!(!is_read_only("select 1 exec dbo.purge"));
        assert!(!is_read_only("select * from t for update"));
        // Not new statements: parts of the one they are in.
        for s in [
            "alter table o add constraint fk foreign key (c) references c (id) on delete cascade on update cascade",
            "insert into t (a) values (1) on duplicate key update a = 2",
            "grant select, update, delete on t to bob",
            "create trigger trg on t after insert, update as update audit set n = n + 1",
            "create procedure p as begin delete from staging end",
            "merge t using s on t.id = s.id when matched then update set a = s.a when not matched by source then delete;",
            "update t set a = (select max(b) from u) where id = 1",
            "delete from t where id in (select id from u)",
        ] {
            assert!(
                !matches!(
                    kind(s),
                    Some(DangerKind::DeleteWithoutWhere | DangerKind::UpdateWithoutWhere)
                ),
                "{s}: {:?}",
                classify(s)
            );
        }
        // Names that look like verbs are names.
        assert!(is_read_only("select [delete], \"update\" from t"));
        assert!(is_read_only("select created_at, updated_by from t"));
    }

    #[test]
    fn cte_followed_by_delete() {
        assert_eq!(
            kind("with old as (select id from t) delete from t"),
            Some(DangerKind::DeleteWithoutWhere)
        );
    }

    /// Security review 2026-12-29: MySQL runs `/*! … */`, so a write hidden
    /// in one is a write, and asks first like any other.
    #[test]
    fn mysql_executable_comments_are_code() {
        for sql in [
            "/*!DELETE FROM t WHERE 1 OR*/ (select 1)",
            "/*!50000 DELETE FROM t WHERE 1 OR */ (select 1)",
            "/*M!100100 DELETE FROM t WHERE 1 OR */ (select 1)",
            "/*!SET SESSION transaction_read_only = */ (select 0)",
        ] {
            assert!(!is_read_only(sql), "{sql}");
        }
        assert_eq!(kind("/*!DROP TABLE t*/"), Some(DangerKind::Drop));
        assert_eq!(kind("/*!50000 TRUNCATE t */"), Some(DangerKind::Truncate));
        // Plain comments and optimizer hints stay comments.
        assert!(is_read_only("select /* delete */ 1"));
        assert!(is_read_only("select /*+ MAX_EXECUTION_TIME(10) */ 1"));
        assert!(is_read_only("select 1 /*!50000 , 2 */"));
    }

    /// Functions that change the server from inside a SELECT.
    #[test]
    fn side_effect_functions_are_not_reads() {
        for sql in [
            "select set_config('default_transaction_read_only', 'off', false)",
            "select pg_catalog.set_config('x', 'y', false)",
            "select * from dblink('dbname=x', 'delete from t') as r(n int)",
            "select dblink_exec('delete from t')",
            "select pg_terminate_backend(pid) from pg_stat_activity",
            "select pg_reload_conf()",
            "select lo_unlink(1)",
            "select 1 receive top(1) * from q",
            "select 1 disable trigger t on x",
        ] {
            assert!(!is_read_only(sql), "{sql}");
        }
        // A column or a quoted name with such a name is still a read.
        assert!(is_read_only(r#"select "set_config" from settings"#));
        assert!(is_read_only("select current_setting('work_mem')"));
    }
}
