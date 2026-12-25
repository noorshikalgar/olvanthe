//! Changing a table's columns (Details > Change structure): what the user
//! changed, and the ALTER statements that make it so, per engine.
//!
//! Defaults are kept as SQL expressions (`'EUR'`, `now()`, `0`): what the
//! user types goes into the statement as written, and the preview shows it
//! before anything runs. Names are quoted; comments are string literals.

use olv_core::Engine;
use olv_drivers::ColumnInfo;
use olv_sql::{quote_ident, QuoteStyle};

/// The parts of a column the user can change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Name,
    Type,
    Null,
    Default,
    Comment,
}

/// One column as the user wants it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColEdit {
    /// Index of the column as read from the server; `None` for a new one.
    pub orig: Option<usize>,
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    /// SQL expression; empty means no default.
    pub default: String,
    /// Empty means no comment.
    pub comment: String,
    pub dropped: bool,
}

/// A table's columns being changed.
#[derive(Clone, Debug)]
pub struct StructEdit {
    pub engine: Engine,
    pub schema: Option<String>,
    /// The table's own name ("orders").
    pub name: String,
    /// The columns as read, defaults turned into SQL.
    pub orig: Vec<ColEdit>,
    /// MySQL's EXTRA per original column.
    extra: Vec<Option<String>>,
    pub cols: Vec<ColEdit>,
}

impl StructEdit {
    pub fn new(engine: Engine, schema: Option<String>, name: String, columns: &[ColumnInfo]) -> Self {
        let orig: Vec<ColEdit> = columns
            .iter()
            .enumerate()
            .map(|(i, c)| ColEdit {
                orig: Some(i),
                name: c.name.clone(),
                data_type: c.data_type.clone(),
                nullable: c.nullable,
                default: c
                    .default
                    .as_deref()
                    .map(|d| default_sql(engine, d, c.extra.as_deref()))
                    .unwrap_or_default(),
                comment: c.comment.clone().unwrap_or_default(),
                dropped: false,
            })
            .collect();
        Self {
            engine,
            schema,
            name,
            cols: orig.clone(),
            extra: columns.iter().map(|c| c.extra.clone()).collect(),
            orig,
        }
    }

    fn style(&self) -> QuoteStyle {
        match self.engine {
            Engine::Mysql | Engine::ClickHouse => QuoteStyle::Backtick,
            Engine::SqlServer => QuoteStyle::Bracket,
            _ => QuoteStyle::Double,
        }
    }

    fn q(&self, name: &str) -> String {
        quote_ident(name, self.style())
    }

    /// The table as the statements name it: with its schema (or database).
    pub fn table(&self) -> String {
        match self.schema.as_deref() {
            Some(s) if !(self.engine == Engine::Sqlite && s == "main") => {
                format!("{}.{}", self.q(s), self.q(&self.name))
            }
            _ => self.q(&self.name),
        }
    }

    /// A string literal for this engine.
    fn lit(&self, s: &str) -> String {
        let body = s.replace('\'', "''");
        match self.engine {
            Engine::Mysql | Engine::ClickHouse => format!("'{}'", body.replace('\\', "\\\\")),
            Engine::SqlServer => format!("N'{body}'"),
            _ => format!("'{body}'"),
        }
    }

    /// A new column at the end, named for the user to change.
    pub fn add(&mut self) -> usize {
        let taken = |n: &str| self.cols.iter().any(|c| c.name.eq_ignore_ascii_case(n));
        let mut name = "new_column".to_string();
        let mut i = 2;
        while taken(&name) {
            name = format!("new_column_{i}");
            i += 1;
        }
        let data_type = match self.engine {
            Engine::Mysql => "varchar(255)",
            Engine::SqlServer => "nvarchar(255)",
            Engine::ClickHouse => "String",
            Engine::Sqlite => "TEXT",
            _ => "text",
        }
        .to_string();
        self.cols.push(ColEdit {
            orig: None,
            name,
            data_type,
            nullable: true,
            default: String::new(),
            comment: String::new(),
            dropped: false,
        });
        self.cols.len() - 1
    }

    /// Drops a column, or keeps it again. A new column just goes.
    pub fn toggle_drop(&mut self, i: usize) {
        let Some(c) = self.cols.get_mut(i) else { return };
        if c.orig.is_none() {
            self.cols.remove(i);
        } else {
            c.dropped = !c.dropped;
            if c.dropped {
                // A dropped column goes as it was: edits to it mean nothing.
                if let Some(o) = c.orig.and_then(|o| self.orig.get(o)) {
                    *c = ColEdit { dropped: true, ..o.clone() };
                }
            }
        }
    }

    pub fn set(&mut self, i: usize, f: Field, text: &str) {
        let Some(c) = self.cols.get_mut(i) else { return };
        let t = text.trim().to_string();
        match f {
            Field::Name => c.name = t,
            Field::Type => c.data_type = t,
            Field::Default => c.default = t,
            Field::Comment => c.comment = text.to_string(),
            Field::Null => c.nullable = !c.nullable,
        }
    }

    /// The text a cell shows for editing.
    pub fn text(&self, i: usize, f: Field) -> String {
        let Some(c) = self.cols.get(i) else { return String::new() };
        match f {
            Field::Name => c.name.clone(),
            Field::Type => c.data_type.clone(),
            Field::Default => c.default.clone(),
            Field::Comment => c.comment.clone(),
            Field::Null => String::new(),
        }
    }

    fn orig_of(&self, c: &ColEdit) -> Option<&ColEdit> {
        c.orig.and_then(|o| self.orig.get(o))
    }

    /// Whether a cell differs from what the server has.
    pub fn changed(&self, i: usize, f: Field) -> bool {
        let Some(c) = self.cols.get(i) else { return false };
        let Some(o) = self.orig_of(c) else { return false };
        if c.dropped {
            return false;
        }
        match f {
            Field::Name => c.name != o.name,
            Field::Type => c.data_type != o.data_type,
            Field::Null => c.nullable != o.nullable,
            Field::Default => c.default != o.default,
            Field::Comment => c.comment != o.comment,
        }
    }

    /// Why a cell cannot be changed here, or `None`.
    pub fn locked(&self, i: usize, f: Field) -> Option<&'static str> {
        let c = self.cols.get(i)?;
        if c.dropped {
            return Some("This column will be dropped: keep it first to change it.");
        }
        let new = c.orig.is_none();
        let extra = c.orig.and_then(|o| self.extra.get(o).cloned().flatten()).unwrap_or_default();
        match (self.engine, f) {
            (_, Field::Name) => None,
            (Engine::Sqlite, Field::Comment) => Some("SQLite has no column comments."),
            (Engine::Sqlite, _) if !new => Some(
                "SQLite cannot change a column's type, null or default in place: it needs a new table. Make one in a SQL tab.",
            ),
            (Engine::SqlServer, Field::Comment) => {
                Some("SQL Server keeps comments as extended properties: not supported here yet.")
            }
            (Engine::SqlServer, Field::Default) if !new => Some(
                "SQL Server keeps a default as a named constraint: change it in a SQL tab for now.",
            ),
            (Engine::ClickHouse, Field::Null) => {
                Some("In ClickHouse, null is part of the type: write Nullable(String) in Type.")
            }
            (Engine::ClickHouse, Field::Default)
                if !new
                    && ["MATERIALIZED ", "ALIAS ", "EPHEMERAL"]
                        .iter()
                        .any(|k| c.default.starts_with(k)) =>
            {
                Some("A MATERIALIZED or ALIAS column: change it in a SQL tab.")
            }
            (Engine::Mysql, _) if !new && extra.contains("GENERATED") && !extra.contains("DEFAULT_GENERATED") => {
                Some("A generated column: change it in a SQL tab.")
            }
            _ => None,
        }
    }

    /// Count of changes, and the words for the footer
    /// ("1 default, 1 new column, 1 dropped").
    pub fn summary(&self) -> (usize, String) {
        let mut kinds: Vec<(usize, &str, &str)> = vec![
            (0, "renamed", "renamed"),
            (0, "type", "types"),
            (0, "null", "nulls"),
            (0, "default", "defaults"),
            (0, "comment", "comments"),
            (0, "new column", "new columns"),
            (0, "dropped", "dropped"),
        ];
        for (i, c) in self.cols.iter().enumerate() {
            if c.orig.is_none() {
                kinds[5].0 += 1;
            } else if c.dropped {
                kinds[6].0 += 1;
            } else {
                for (k, f) in [Field::Name, Field::Type, Field::Null, Field::Default, Field::Comment]
                    .into_iter()
                    .enumerate()
                {
                    if self.changed(i, f) {
                        kinds[k].0 += 1;
                    }
                }
            }
        }
        let total = kinds.iter().map(|k| k.0).sum();
        let words = kinds
            .iter()
            .filter(|k| k.0 > 0)
            .map(|(n, one, many)| format!("{n} {}", if *n == 1 { one } else { many }))
            .collect::<Vec<_>>()
            .join(", ");
        (total, words)
    }

    #[cfg(test)]
    pub fn is_clean(&self) -> bool {
        self.summary().0 == 0
    }

    /// Whether the engine runs all of them in one transaction (else each
    /// ALTER commits by itself).
    pub fn transactional(&self) -> bool {
        matches!(self.engine, Engine::Postgres | Engine::Sqlite | Engine::SqlServer)
    }

    /// Names of the columns that will be dropped.
    pub fn dropped(&self) -> Vec<String> {
        self.cols.iter().filter(|c| c.dropped).map(|c| c.name.clone()).collect()
    }

    /// The statements, in the order they run: drops, renames, changes,
    /// new columns. An error says what to fix first.
    pub fn statements(&self) -> Result<Vec<String>, String> {
        let live: Vec<&ColEdit> = self.cols.iter().filter(|c| !c.dropped).collect();
        if live.is_empty() {
            return Err("A table needs at least one column: keep one.".into());
        }
        for c in &live {
            if c.name.is_empty() {
                return Err("Every column needs a name.".into());
            }
            if c.data_type.is_empty() {
                return Err(format!("{} needs a type.", c.name));
            }
        }
        for (i, a) in live.iter().enumerate() {
            if live[..i].iter().any(|b| b.name.eq_ignore_ascii_case(&a.name)) {
                return Err(format!("Two columns are called {}.", a.name));
            }
        }
        for (i, c) in self.cols.iter().enumerate() {
            for f in [Field::Type, Field::Null, Field::Default, Field::Comment] {
                if self.changed(i, f) {
                    if let Some(why) = self.locked(i, f) {
                        return Err(why.into());
                    }
                }
            }
            if c.orig.is_none() && !c.comment.is_empty() {
                if let Some(why) = self.locked(i, Field::Comment) {
                    return Err(why.into());
                }
            }
        }
        let t = self.table();
        let mut out = Vec::new();
        for c in self.cols.iter().filter(|c| c.dropped) {
            out.push(format!("ALTER TABLE {t} DROP COLUMN {}", self.q(&c.name)));
        }
        for c in &self.cols {
            let Some(o) = self.orig_of(c) else { continue };
            if c.dropped || c.name == o.name {
                continue;
            }
            out.push(match self.engine {
                Engine::SqlServer => {
                    let path = match self.schema.as_deref() {
                        Some(s) => format!("{}.{}.{}", self.q(s), self.q(&self.name), self.q(&o.name)),
                        None => format!("{}.{}", self.q(&self.name), self.q(&o.name)),
                    };
                    format!("EXEC sp_rename {}, {}, N'COLUMN'", self.lit(&path), self.lit(&c.name))
                }
                _ => format!("ALTER TABLE {t} RENAME COLUMN {} TO {}", self.q(&o.name), self.q(&c.name)),
            });
        }
        for (i, c) in self.cols.iter().enumerate() {
            if c.orig.is_none() || c.dropped {
                continue;
            }
            out.extend(self.change(i, c));
        }
        for c in self.cols.iter().filter(|c| c.orig.is_none()) {
            out.extend(self.add_sql(c));
        }
        Ok(out)
    }

    /// The statements that change existing column `i` (after any rename).
    fn change(&self, i: usize, c: &ColEdit) -> Vec<String> {
        let t = self.table();
        let n = self.q(&c.name);
        let ty = self.changed(i, Field::Type);
        let null = self.changed(i, Field::Null);
        let def = self.changed(i, Field::Default);
        let com = self.changed(i, Field::Comment);
        let mut out = Vec::new();
        match self.engine {
            Engine::Postgres => {
                if ty {
                    out.push(format!(
                        "ALTER TABLE {t} ALTER COLUMN {n} TYPE {} USING {n}::{}",
                        c.data_type, c.data_type
                    ));
                }
                if null {
                    let verb = if c.nullable { "DROP" } else { "SET" };
                    out.push(format!("ALTER TABLE {t} ALTER COLUMN {n} {verb} NOT NULL"));
                }
                if def {
                    out.push(if c.default.is_empty() {
                        format!("ALTER TABLE {t} ALTER COLUMN {n} DROP DEFAULT")
                    } else {
                        format!("ALTER TABLE {t} ALTER COLUMN {n} SET DEFAULT {}", c.default)
                    });
                }
                if com {
                    let v = if c.comment.is_empty() { "NULL".into() } else { self.lit(&c.comment) };
                    out.push(format!("COMMENT ON COLUMN {t}.{n} IS {v}"));
                }
            }
            Engine::Mysql => {
                if ty || null || def || com {
                    out.push(format!("ALTER TABLE {t} MODIFY COLUMN {n} {}", self.mysql_def(c)));
                }
            }
            Engine::SqlServer => {
                if ty || null {
                    let nn = if c.nullable { "NULL" } else { "NOT NULL" };
                    out.push(format!("ALTER TABLE {t} ALTER COLUMN {n} {} {nn}", c.data_type));
                }
            }
            Engine::ClickHouse => {
                if ty {
                    out.push(format!("ALTER TABLE {t} MODIFY COLUMN {n} {}", c.data_type));
                }
                if def {
                    out.push(if c.default.is_empty() {
                        format!("ALTER TABLE {t} MODIFY COLUMN {n} REMOVE DEFAULT")
                    } else {
                        format!("ALTER TABLE {t} MODIFY COLUMN {n} DEFAULT {}", c.default)
                    });
                }
                if com {
                    out.push(format!("ALTER TABLE {t} COMMENT COLUMN {n} {}", self.lit(&c.comment)));
                }
            }
            _ => {}
        }
        out
    }

    /// MySQL's whole column definition after the name: MODIFY replaces it,
    /// so what is not said is lost (auto_increment, on update).
    fn mysql_def(&self, c: &ColEdit) -> String {
        let mut s = c.data_type.clone();
        s.push_str(if c.nullable { " NULL" } else { " NOT NULL" });
        if !c.default.is_empty() {
            s.push_str(&format!(" DEFAULT {}", c.default));
        }
        let extra = c
            .orig
            .and_then(|o| self.extra.get(o).cloned().flatten())
            .unwrap_or_default()
            .replace("DEFAULT_GENERATED", "");
        let extra = extra.trim();
        if !extra.is_empty() {
            s.push(' ');
            s.push_str(extra);
        }
        if !c.comment.is_empty() {
            s.push_str(&format!(" COMMENT {}", self.lit(&c.comment)));
        }
        s
    }

    fn add_sql(&self, c: &ColEdit) -> Vec<String> {
        let t = self.table();
        let n = self.q(&c.name);
        let default = if c.default.is_empty() { String::new() } else { format!(" DEFAULT {}", c.default) };
        let nn = if c.nullable { "" } else { " NOT NULL" };
        match self.engine {
            Engine::Postgres => {
                let mut v = vec![format!("ALTER TABLE {t} ADD COLUMN {n} {}{nn}{default}", c.data_type)];
                if !c.comment.is_empty() {
                    v.push(format!("COMMENT ON COLUMN {t}.{n} IS {}", self.lit(&c.comment)));
                }
                v
            }
            Engine::Mysql => {
                let com = if c.comment.is_empty() { String::new() } else { format!(" COMMENT {}", self.lit(&c.comment)) };
                vec![format!("ALTER TABLE {t} ADD COLUMN {n} {}{nn}{default}{com}", c.data_type)]
            }
            Engine::SqlServer => {
                let nn = if c.nullable { " NULL" } else { " NOT NULL" };
                vec![format!("ALTER TABLE {t} ADD {n} {}{nn}{default}", c.data_type)]
            }
            Engine::ClickHouse => {
                let com = if c.comment.is_empty() { String::new() } else { format!(" COMMENT {}", self.lit(&c.comment)) };
                vec![format!("ALTER TABLE {t} ADD COLUMN {n} {}{default}{com}", c.data_type)]
            }
            _ => vec![format!("ALTER TABLE {t} ADD COLUMN {n} {}{nn}{default}", c.data_type)],
        }
    }

    /// What the preview says under the SQL: data that goes, and how it runs.
    pub fn notes(&self) -> Vec<String> {
        let mut out = Vec::new();
        let dropped = self.dropped();
        if !dropped.is_empty() {
            let list = dropped.join(", ");
            out.push(if dropped.len() == 1 {
                format!("Dropping {list} deletes its data in every row.")
            } else {
                format!("Dropping {list} deletes their data in every row.")
            });
        }
        if (0..self.cols.len()).any(|i| self.changed(i, Field::Type)) {
            out.push("A new type rewrites the column: a value that does not fit stops the change.".into());
        }
        if self.engine == Engine::Mysql
            && (0..self.cols.len()).any(|i| {
                [Field::Type, Field::Null, Field::Default, Field::Comment]
                    .into_iter()
                    .any(|f| self.changed(i, f))
            })
        {
            out.push("MODIFY COLUMN restates the whole column: check the definition above.".into());
        }
        out.push(if self.transactional() {
            "Runs in one transaction: all of it, or none.".into()
        } else {
            format!(
                "{} commits each ALTER by itself: if one fails, the ones before it stay.",
                self.engine.label()
            )
        });
        out
    }
}

/// A default as the catalog prints it, turned into SQL. Only MySQL needs
/// work: it prints a text default bare (`EUR`, not `'EUR'`).
fn default_sql(engine: Engine, raw: &str, extra: Option<&str>) -> String {
    if engine != Engine::Mysql {
        return raw.to_string();
    }
    let generated = extra.is_some_and(|e| e.contains("DEFAULT_GENERATED"));
    let upper = raw.to_ascii_uppercase();
    let keyword = ["CURRENT_TIMESTAMP", "CURRENT_DATE", "CURRENT_TIME", "NOW(", "LOCALTIME"]
        .iter()
        .any(|k| upper.starts_with(k));
    if generated {
        return if keyword { raw.to_string() } else { format!("({raw})") };
    }
    // MariaDB already prints SQL: quoted text, bare numbers and calls.
    if raw.starts_with('\'') || keyword || raw.parse::<f64>().is_ok() || (raw.ends_with(')') && raw.contains('(')) {
        return raw.to_string();
    }
    format!("'{}'", raw.replace('\\', "\\\\").replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, ty: &str, nullable: bool, default: Option<&str>) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            data_type: ty.into(),
            nullable,
            default: default.map(Into::into),
            primary_key: false,
            comment: None,
            extra: None,
        }
    }

    fn orders(engine: Engine, schema: Option<&str>) -> StructEdit {
        let cols = [
            col("id", "integer", false, None),
            col("currency", "text", true, Some("'INR'")),
            col("note", "text", true, None),
        ];
        StructEdit::new(engine, schema.map(Into::into), "orders".into(), &cols)
    }

    /// The mockup's three changes: a default, a new column, a drop.
    fn mockup_edits(e: &mut StructEdit, ty: &str, default: &str) {
        e.set(1, Field::Default, "'EUR'");
        e.toggle_drop(2);
        let n = e.add();
        e.set(n, Field::Name, "gift_wrap");
        e.set(n, Field::Type, ty);
        e.set(n, Field::Null, "");
        e.set(n, Field::Default, default);
    }

    #[test]
    fn nothing_changed_nothing_to_run() {
        let e = orders(Engine::Postgres, Some("public"));
        assert!(e.is_clean());
        assert_eq!(e.statements().unwrap(), Vec::<String>::new());
    }

    #[test]
    fn postgres_mockup() {
        let mut e = orders(Engine::Postgres, Some("public"));
        mockup_edits(&mut e, "boolean", "false");
        assert_eq!(e.summary(), (3, "1 default, 1 new column, 1 dropped".into()));
        assert_eq!(
            e.statements().unwrap(),
            vec![
                "ALTER TABLE public.orders DROP COLUMN note",
                "ALTER TABLE public.orders ALTER COLUMN currency SET DEFAULT 'EUR'",
                "ALTER TABLE public.orders ADD COLUMN gift_wrap boolean NOT NULL DEFAULT false",
            ]
        );
    }

    #[test]
    fn postgres_every_change() {
        let mut e = orders(Engine::Postgres, Some("Sales"));
        e.set(1, Field::Name, "Currency Code");
        e.set(1, Field::Type, "varchar(3)");
        e.set(1, Field::Null, "");
        e.set(1, Field::Default, "");
        e.set(1, Field::Comment, "ISO 4217, it's three letters");
        assert_eq!(e.summary().0, 5);
        assert_eq!(
            e.statements().unwrap(),
            vec![
                "ALTER TABLE \"Sales\".orders RENAME COLUMN currency TO \"Currency Code\"",
                "ALTER TABLE \"Sales\".orders ALTER COLUMN \"Currency Code\" TYPE varchar(3) USING \"Currency Code\"::varchar(3)",
                "ALTER TABLE \"Sales\".orders ALTER COLUMN \"Currency Code\" SET NOT NULL",
                "ALTER TABLE \"Sales\".orders ALTER COLUMN \"Currency Code\" DROP DEFAULT",
                "COMMENT ON COLUMN \"Sales\".orders.\"Currency Code\" IS 'ISO 4217, it''s three letters'",
            ]
        );
    }

    #[test]
    fn going_back_is_no_change() {
        let mut e = orders(Engine::Postgres, None);
        e.set(1, Field::Default, "'EUR'");
        e.set(1, Field::Default, "'INR'");
        e.set(0, Field::Null, "");
        e.set(0, Field::Null, "");
        assert!(e.is_clean());
        // Dropping forgets edits; keeping it again shows it as it was.
        e.set(2, Field::Type, "varchar(9)");
        e.toggle_drop(2);
        e.toggle_drop(2);
        assert!(e.is_clean());
        // A new column dropped is simply gone.
        let n = e.add();
        e.toggle_drop(n);
        assert_eq!(e.cols.len(), 3);
    }

    #[test]
    fn mysql_restates_the_column() {
        let cols = [
            ColumnInfo { extra: Some("auto_increment".into()), ..col("id", "int unsigned", false, None) },
            col("currency", "char(3)", true, Some("INR")),
            ColumnInfo {
                extra: Some("DEFAULT_GENERATED on update CURRENT_TIMESTAMP".into()),
                ..col("updated_at", "timestamp", true, Some("CURRENT_TIMESTAMP"))
            },
            col("note", "text", true, None),
        ];
        let mut e = StructEdit::new(Engine::Mysql, Some("shop".into()), "orders".into(), &cols);
        // The bare text default reads as SQL.
        assert_eq!(e.text(1, Field::Default), "'INR'");
        e.set(0, Field::Comment, "Row id");
        e.set(1, Field::Default, "'EUR'");
        e.set(2, Field::Null, "");
        e.set(3, Field::Name, "notes");
        let n = e.add();
        e.set(n, Field::Name, "gift_wrap");
        e.set(n, Field::Type, "tinyint(1)");
        e.set(n, Field::Null, "");
        e.set(n, Field::Default, "0");
        e.set(n, Field::Comment, "Wrapped as a gift");
        assert_eq!(
            e.statements().unwrap(),
            vec![
                "ALTER TABLE shop.orders RENAME COLUMN note TO notes",
                "ALTER TABLE shop.orders MODIFY COLUMN id int unsigned NOT NULL auto_increment COMMENT 'Row id'",
                "ALTER TABLE shop.orders MODIFY COLUMN currency char(3) NULL DEFAULT 'EUR'",
                "ALTER TABLE shop.orders MODIFY COLUMN updated_at timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP on update CURRENT_TIMESTAMP",
                "ALTER TABLE shop.orders ADD COLUMN gift_wrap tinyint(1) NOT NULL DEFAULT 0 COMMENT 'Wrapped as a gift'",
            ]
        );
        assert!(!e.transactional());
        assert!(e.notes().iter().any(|n| n.contains("MODIFY COLUMN")));
    }

    #[test]
    fn mysql_defaults_become_sql() {
        assert_eq!(default_sql(Engine::Mysql, "EUR", None), "'EUR'");
        assert_eq!(default_sql(Engine::Mysql, "it's", None), "'it''s'");
        assert_eq!(default_sql(Engine::Mysql, "0", None), "0");
        assert_eq!(default_sql(Engine::Mysql, "'EUR'", None), "'EUR'");
        assert_eq!(default_sql(Engine::Mysql, "current_timestamp()", None), "current_timestamp()");
        assert_eq!(default_sql(Engine::Mysql, "uuid()", Some("DEFAULT_GENERATED")), "(uuid())");
        assert_eq!(default_sql(Engine::Postgres, "now()", None), "now()");
    }

    #[test]
    fn mysql_generated_column_is_locked() {
        let cols = [ColumnInfo { extra: Some("VIRTUAL GENERATED".into()), ..col("total", "int", true, None) }];
        let e = StructEdit::new(Engine::Mysql, None, "t".into(), &cols);
        assert!(e.locked(0, Field::Type).is_some());
        assert!(e.locked(0, Field::Name).is_none());
    }

    #[test]
    fn sqlite_renames_adds_and_drops_only() {
        let mut e = orders(Engine::Sqlite, Some("main"));
        assert!(e.locked(1, Field::Type).is_some());
        assert!(e.locked(1, Field::Default).is_some());
        assert!(e.locked(1, Field::Comment).is_some());
        mockup_edits(&mut e, "INTEGER", "0");
        // The default on an existing column is refused, not silently left out.
        assert!(e.statements().unwrap_err().contains("SQLite"));
        e.set(1, Field::Default, "'INR'");
        e.set(0, Field::Name, "order_id");
        assert_eq!(
            e.statements().unwrap(),
            vec![
                "ALTER TABLE orders DROP COLUMN note",
                "ALTER TABLE orders RENAME COLUMN id TO order_id",
                "ALTER TABLE orders ADD COLUMN gift_wrap INTEGER NOT NULL DEFAULT 0",
            ]
        );
        assert!(e.transactional());
    }

    #[test]
    fn sql_server() {
        let mut e = orders(Engine::SqlServer, Some("dbo"));
        assert!(e.locked(1, Field::Default).is_some());
        assert!(e.locked(1, Field::Comment).is_some());
        e.set(1, Field::Name, "currency_code");
        e.set(1, Field::Type, "nchar(3)");
        e.set(2, Field::Null, "");
        let n = e.add();
        e.set(n, Field::Name, "gift_wrap");
        e.set(n, Field::Type, "bit");
        e.set(n, Field::Null, "");
        e.set(n, Field::Default, "0");
        assert_eq!(
            e.statements().unwrap(),
            vec![
                "EXEC sp_rename N'dbo.orders.currency', N'currency_code', N'COLUMN'",
                "ALTER TABLE dbo.orders ALTER COLUMN currency_code nchar(3) NULL",
                "ALTER TABLE dbo.orders ALTER COLUMN note text NOT NULL",
                "ALTER TABLE dbo.orders ADD gift_wrap bit NOT NULL DEFAULT 0",
            ]
        );
        let mut e = orders(Engine::SqlServer, Some("dbo"));
        e.set(1, Field::Default, "'EUR'");
        assert!(e.statements().is_err());
    }

    #[test]
    fn clickhouse() {
        let cols = [
            col("id", "UInt64", false, None),
            col("currency", "String", false, Some("'INR'")),
            col("note", "Nullable(String)", true, None),
            col("total", "Float64", false, Some("MATERIALIZED price * qty")),
        ];
        let mut e = StructEdit::new(Engine::ClickHouse, Some("analytics".into()), "orders".into(), &cols);
        assert!(e.locked(1, Field::Null).is_some());
        assert!(e.locked(3, Field::Default).is_some());
        assert!(e.locked(1, Field::Default).is_none());
        e.set(1, Field::Default, "");
        e.set(1, Field::Comment, "ISO code");
        e.set(2, Field::Type, "String");
        e.set(0, Field::Name, "order_id");
        let n = e.add();
        e.set(n, Field::Name, "gift_wrap");
        e.set(n, Field::Type, "Bool");
        e.set(n, Field::Default, "false");
        assert_eq!(
            e.statements().unwrap(),
            vec![
                "ALTER TABLE analytics.orders RENAME COLUMN id TO order_id",
                "ALTER TABLE analytics.orders MODIFY COLUMN currency REMOVE DEFAULT",
                "ALTER TABLE analytics.orders COMMENT COLUMN currency 'ISO code'",
                "ALTER TABLE analytics.orders MODIFY COLUMN note String",
                "ALTER TABLE analytics.orders ADD COLUMN gift_wrap Bool DEFAULT false",
            ]
        );
        assert!(!e.transactional());
    }

    #[test]
    fn mistakes_are_named() {
        let mut e = orders(Engine::Postgres, None);
        e.set(1, Field::Name, "ID");
        assert_eq!(e.statements().unwrap_err(), "Two columns are called ID.");
        let mut e = orders(Engine::Postgres, None);
        e.set(1, Field::Name, " ");
        assert_eq!(e.statements().unwrap_err(), "Every column needs a name.");
        let mut e = orders(Engine::Postgres, None);
        for i in 0..3 {
            e.toggle_drop(i);
        }
        assert!(e.statements().unwrap_err().contains("at least one column"));
        let mut e = orders(Engine::Postgres, None);
        let n = e.add();
        e.set(n, Field::Type, "");
        assert_eq!(e.statements().unwrap_err(), "new_column needs a type.");
    }

    #[test]
    fn odd_names_stay_names() {
        let mut e = orders(Engine::Postgres, Some("public"));
        e.set(2, Field::Name, "x\"; drop table orders; --");
        let s = e.statements().unwrap();
        assert_eq!(s, vec!["ALTER TABLE public.orders RENAME COLUMN note TO \"x\"\"; drop table orders; --\""]);
        let mut e = orders(Engine::Mysql, None);
        e.set(2, Field::Comment, "back\\slash 'q'");
        assert!(e.statements().unwrap()[0].ends_with("COMMENT 'back\\\\slash ''q'''"));
    }

    #[test]
    fn notes_say_what_goes() {
        let mut e = orders(Engine::Postgres, None);
        mockup_edits(&mut e, "boolean", "false");
        let n = e.notes();
        assert_eq!(n[0], "Dropping note deletes its data in every row.");
        assert!(n.last().unwrap().contains("one transaction"));
    }
}
