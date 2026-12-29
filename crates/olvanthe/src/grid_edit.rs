//! Editing rows in the results grid (DB-2): what changed, and the SQL that
//! saves it. The grid's rows are changed in place; this keeps the rows as
//! they were loaded, so the SQL can find each row by its key and check that
//! nobody changed it meanwhile.

use std::collections::{BTreeMap, BTreeSet};

use olv_core::Engine;
use olv_drivers::Value;
use olv_sql::QuoteStyle;

/// A result column that maps to a column of the table.
#[derive(Debug, Clone, PartialEq)]
pub struct EditCol {
    /// The table's own name for it (as the catalog spells it).
    pub name: String,
    pub numeric: bool,
    pub nullable: bool,
}

/// One result being edited.
#[derive(Debug, Clone)]
pub struct EditState {
    /// The table as written in the query, used as is in the SQL.
    pub table: String,
    /// Short name for messages ("orders").
    pub label: String,
    pub engine: Engine,
    /// Per result column: its table column, or `None` (an expression or an
    /// alias): shown, not editable.
    pub cols: Vec<Option<EditCol>>,
    /// The result columns that find a row (primary or unique key).
    pub key: Vec<usize>,
    /// Data row → the row as loaded, kept on its first change.
    pub orig: BTreeMap<usize, Vec<Value>>,
    pub changed: BTreeSet<(usize, usize)>,
    /// Rows added in the grid (data rows at the end of the result).
    pub added: BTreeSet<usize>,
    pub deleted: BTreeSet<usize>,
}

/// A statement to run on Save, and whether it must touch exactly one row.
#[derive(Debug, Clone, PartialEq)]
pub struct Planned {
    pub sql: String,
    pub one_row: bool,
}

impl EditState {
    pub fn new(
        table: String,
        label: String,
        engine: Engine,
        cols: Vec<Option<EditCol>>,
        key: Vec<usize>,
    ) -> Self {
        Self {
            table,
            label,
            engine,
            cols,
            key,
            orig: BTreeMap::new(),
            changed: BTreeSet::new(),
            added: BTreeSet::new(),
            deleted: BTreeSet::new(),
        }
    }

    /// Rows that will change on Save (an added row that is also deleted
    /// does not count: it was never saved).
    pub fn pending(&self) -> usize {
        let updated = self
            .orig
            .keys()
            .filter(|r| !self.deleted.contains(r) && !self.added.contains(r))
            .filter(|r| self.changed.iter().any(|(cr, _)| cr == *r))
            .count();
        let added = self.added.iter().filter(|r| !self.deleted.contains(r)).count();
        let deleted = self.deleted.iter().filter(|r| !self.added.contains(r)).count();
        updated + added + deleted
    }

    pub fn is_clean(&self) -> bool {
        self.pending() == 0
    }

    /// Why column `c` cannot be edited, or `None` when it can.
    pub fn locked(&self, c: usize) -> Option<&'static str> {
        match self.cols.get(c) {
            Some(Some(_)) => None,
            _ => Some("This column is computed in the query, not a column of the table."),
        }
    }

    /// Puts `value` in cell (`r`, `c`), remembering the row as loaded.
    pub fn set(&mut self, rows: &mut [Vec<Value>], r: usize, c: usize, value: Value) {
        let Some(row) = rows.get_mut(r) else { return };
        if !self.added.contains(&r) {
            self.orig.entry(r).or_insert_with(|| row.clone());
        }
        if let Some(cell) = row.get_mut(c) {
            *cell = value;
        }
        let back_to_orig = self
            .orig
            .get(&r)
            .is_some_and(|o| o.get(c) == row.get(c));
        if back_to_orig {
            self.changed.remove(&(r, c));
            if !self.changed.iter().any(|(cr, _)| *cr == r) {
                self.orig.remove(&r);
            }
        } else {
            self.changed.insert((r, c));
        }
    }

    /// A new empty row at the end; returns its data row.
    pub fn add_row(&mut self, rows: &mut Vec<Vec<Value>>, width: usize) -> usize {
        rows.push(vec![Value::Null; width]);
        let r = rows.len() - 1;
        self.added.insert(r);
        r
    }

    /// Marks row `r` for deletion, or takes the mark off again.
    pub fn toggle_delete(&mut self, r: usize) {
        if !self.deleted.remove(&r) {
            self.deleted.insert(r);
        }
    }

    /// Puts every changed cell back as loaded; drops added rows.
    pub fn discard(&mut self, rows: &mut Vec<Vec<Value>>) {
        for (r, row) in std::mem::take(&mut self.orig) {
            if let Some(slot) = rows.get_mut(r) {
                *slot = row;
            }
        }
        if let Some(first) = self.added.iter().next().copied() {
            rows.truncate(first);
        }
        self.changed.clear();
        self.added.clear();
        self.deleted.clear();
    }

    /// After a successful Save: the grid now matches the table. Deleted
    /// rows leave the result.
    pub fn saved(&mut self, rows: &mut Vec<Vec<Value>>) {
        for r in self.deleted.iter().rev() {
            if *r < rows.len() {
                rows.remove(*r);
            }
        }
        self.orig.clear();
        self.changed.clear();
        self.added.clear();
        self.deleted.clear();
    }

    /// The statements that save every change, deletes first, then updates,
    /// then inserts.
    pub fn statements(&self, rows: &[Vec<Value>]) -> Result<Vec<Planned>, String> {
        let style = quote_style(self.engine);
        let col = |c: usize| -> Result<String, String> {
            self.cols
                .get(c)
                .and_then(|x| x.as_ref())
                .map(|x| olv_sql::quote_ident(&x.name, style))
                .ok_or_else(|| "a changed column is not a column of the table".to_string())
        };
        let lit = |v: &Value| literal(self.engine, v);
        let matches = |c: usize, v: &Value| -> Result<String, String> {
            Ok(match v {
                Value::Null => format!("{} IS NULL", col(c)?),
                v => format!("{} = {}", col(c)?, lit(v)?),
            })
        };
        let key_where = |row: &[Value]| -> Result<Vec<String>, String> {
            self.key
                .iter()
                .map(|&k| matches(k, row.get(k).unwrap_or(&Value::Null)))
                .collect()
        };
        let mut out = Vec::new();
        for &r in self.deleted.iter().filter(|r| !self.added.contains(r)) {
            let row = self.orig.get(&r).or(rows.get(r)).ok_or("a deleted row is gone")?;
            out.push(Planned {
                sql: format!(
                    "DELETE FROM {} WHERE {}",
                    self.table,
                    key_where(row)?.join(" AND ")
                ),
                one_row: true,
            });
        }
        for (&r, old) in &self.orig {
            if self.deleted.contains(&r) || self.added.contains(&r) {
                continue;
            }
            let cols: Vec<usize> = self
                .changed
                .iter()
                .filter(|(cr, _)| *cr == r)
                .map(|(_, c)| *c)
                .collect();
            if cols.is_empty() {
                continue;
            }
            let new = rows.get(r).ok_or("a changed row is gone")?;
            let set = cols
                .iter()
                .map(|&c| Ok(format!("{} = {}", col(c)?, lit(&new[c])?)))
                .collect::<Result<Vec<_>, String>>()?;
            // Found by its key as loaded, and only if the changed columns
            // still hold what was loaded: otherwise someone else changed it.
            let mut wh = key_where(old)?;
            for &c in &cols {
                if !self.key.contains(&c) && !matches!(old[c], Value::Float(_)) {
                    wh.push(matches(c, &old[c])?);
                }
            }
            out.push(Planned {
                sql: format!(
                    "UPDATE {} SET {} WHERE {}",
                    self.table,
                    set.join(", "),
                    wh.join(" AND ")
                ),
                one_row: true,
            });
        }
        for &r in self.added.iter().filter(|r| !self.deleted.contains(r)) {
            let row = rows.get(r).ok_or("an added row is gone")?;
            let filled: Vec<usize> = (0..row.len())
                .filter(|&c| !row[c].is_null() && self.cols.get(c).is_some_and(|x| x.is_some()))
                .collect();
            let sql = if filled.is_empty() {
                match self.engine {
                    Engine::Mysql => format!("INSERT INTO {} () VALUES ()", self.table),
                    _ => format!("INSERT INTO {} DEFAULT VALUES", self.table),
                }
            } else {
                format!(
                    "INSERT INTO {} ({}) VALUES ({})",
                    self.table,
                    filled.iter().map(|&c| col(c)).collect::<Result<Vec<_>, _>>()?.join(", "),
                    filled
                        .iter()
                        .map(|&c| lit(&row[c]))
                        .collect::<Result<Vec<_>, _>>()?
                        .join(", ")
                )
            };
            out.push(Planned { sql, one_row: false });
        }
        Ok(out)
    }
}

pub fn quote_style(engine: Engine) -> QuoteStyle {
    match engine {
        Engine::Mysql => QuoteStyle::Backtick,
        Engine::ClickHouse => QuoteStyle::ClickHouse,
        Engine::SqlServer => QuoteStyle::Bracket,
        _ => QuoteStyle::Double,
    }
}

/// How `engine` writes text (see `olv_sql::quote_string`).
pub fn string_style(engine: Engine) -> olv_sql::StringStyle {
    use olv_sql::StringStyle;
    match engine {
        Engine::Postgres => StringStyle::Postgres,
        Engine::Mysql | Engine::ClickHouse => StringStyle::Backslash,
        Engine::SqlServer => StringStyle::National,
        _ => StringStyle::Standard,
    }
}

/// `v` written as SQL for `engine`.
pub fn literal(engine: Engine, v: &Value) -> Result<String, String> {
    Ok(match v {
        Value::Null => "NULL".into(),
        Value::Bool(b) => match engine {
            Engine::SqlServer => (if *b { "1" } else { "0" }).into(),
            _ => (if *b { "TRUE" } else { "FALSE" }).into(),
        },
        Value::Int(i) => i.to_string(),
        Value::Float(f) if f.is_finite() => format!("{f:?}"),
        Value::Float(_) => return Err("infinity and NaN cannot be saved as a number".into()),
        Value::Text(s) => olv_sql::quote_string(s, string_style(engine)),
        Value::Bytes(b) => {
            let hex: String = b.iter().map(|x| format!("{x:02X}")).collect();
            match engine {
                // Not '\x…': read as an escape when standard_conforming_strings is off.
                Engine::Postgres => format!("decode('{hex}', 'hex')"),
                Engine::SqlServer => format!("0x{hex}"),
                _ => format!("X'{hex}'"),
            }
        }
    })
}

/// What the user typed into a cell, as a value for that column. NULL is
/// never guessed from text: it has its own button.
pub fn parse_input(text: &str, col: &EditCol) -> Result<Value, String> {
    if col.numeric {
        let t = text.trim();
        if let Ok(i) = t.parse::<i64>() {
            return Ok(Value::Int(i));
        }
        return match t.parse::<f64>() {
            Ok(f) if f.is_finite() => Ok(Value::Float(f)),
            _ => Err(format!("{} takes a number; \"{t}\" is not one.", col.name)),
        };
    }
    Ok(Value::Text(text.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, numeric: bool) -> Option<EditCol> {
        Some(EditCol {
            name: name.into(),
            numeric,
            nullable: true,
        })
    }

    fn state(engine: Engine) -> (EditState, Vec<Vec<Value>>) {
        let s = EditState::new(
            "public.customers".into(),
            "customers".into(),
            engine,
            vec![col("id", true), col("email", false), None],
            vec![0],
        );
        let rows = vec![
            vec![Value::Int(1), Value::Text("a@x.io".into()), Value::Int(9)],
            vec![Value::Int(2), Value::Null, Value::Int(9)],
        ];
        (s, rows)
    }

    #[test]
    fn an_edit_updates_by_key_and_checks_the_old_value() {
        let (mut s, mut rows) = state(Engine::Postgres);
        s.set(&mut rows, 0, 1, Value::Text("o'neil@x.io".into()));
        assert_eq!(s.pending(), 1);
        let p = s.statements(&rows).unwrap();
        assert_eq!(
            p,
            [Planned {
                sql: "UPDATE public.customers SET email = 'o''neil@x.io' WHERE id = 1 AND email = 'a@x.io'"
                    .into(),
                one_row: true
            }]
        );
        // Typing the old value back is no change at all.
        s.set(&mut rows, 0, 1, Value::Text("a@x.io".into()));
        assert!(s.is_clean());
        assert!(s.statements(&rows).unwrap().is_empty());
    }

    #[test]
    fn null_is_matched_with_is_null() {
        let (mut s, mut rows) = state(Engine::Sqlite);
        s.set(&mut rows, 1, 1, Value::Text("b@x.io".into()));
        assert_eq!(
            s.statements(&rows).unwrap()[0].sql,
            "UPDATE public.customers SET email = 'b@x.io' WHERE id = 2 AND email IS NULL"
        );
    }

    #[test]
    fn add_and_delete_rows() {
        let (mut s, mut rows) = state(Engine::Mysql);
        s.toggle_delete(0);
        let r = s.add_row(&mut rows, 3);
        s.set(&mut rows, r, 1, Value::Text("c\\d@x.io".into()));
        let r2 = s.add_row(&mut rows, 3);
        s.toggle_delete(r2); // added then removed: never saved
        assert_eq!(s.pending(), 2);
        let sql: Vec<String> = s.statements(&rows).unwrap().into_iter().map(|p| p.sql).collect();
        assert_eq!(
            sql,
            [
                "DELETE FROM public.customers WHERE id = 1",
                "INSERT INTO public.customers (email) VALUES ('c\\\\d@x.io')",
            ]
        );
        s.discard(&mut rows);
        assert_eq!(rows.len(), 2);
        assert!(s.is_clean());
    }

    #[test]
    fn saved_drops_deleted_rows() {
        let (mut s, mut rows) = state(Engine::Postgres);
        s.toggle_delete(0);
        s.saved(&mut rows);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0], Value::Int(2));
    }

    #[test]
    fn literals_per_engine() {
        let t = Value::Text("it's".into());
        assert_eq!(literal(Engine::Postgres, &t).unwrap(), "'it''s'");
        assert_eq!(literal(Engine::SqlServer, &t).unwrap(), "N'it''s'");
        // Never `\'`: with NO_BACKSLASH_ESCAPES that ends the string.
        assert_eq!(literal(Engine::Mysql, &t).unwrap(), "'it''s'");
        let attack = Value::Text("', email = 0x70776e6564 -- ".into());
        assert_eq!(
            literal(Engine::Mysql, &attack).unwrap(),
            "''', email = 0x70776e6564 -- '"
        );
        let b = Value::Bytes(vec![0xAB, 0x01]);
        assert_eq!(literal(Engine::Postgres, &b).unwrap(), "decode('AB01', 'hex')");
        assert_eq!(literal(Engine::Sqlite, &b).unwrap(), "X'AB01'");
        assert_eq!(literal(Engine::SqlServer, &Value::Bool(true)).unwrap(), "1");
        assert_eq!(literal(Engine::Postgres, &Value::Float(1.5)).unwrap(), "1.5");
        assert!(literal(Engine::Postgres, &Value::Float(f64::NAN)).is_err());
    }

    #[test]
    fn typed_text_becomes_a_value() {
        let n = col("amount", true).unwrap();
        assert_eq!(parse_input(" 42 ", &n).unwrap(), Value::Int(42));
        assert_eq!(parse_input("4.5", &n).unwrap(), Value::Float(4.5));
        assert!(parse_input("abc", &n).is_err());
        let t = col("note", false).unwrap();
        assert_eq!(parse_input("NULL", &t).unwrap(), Value::Text("NULL".into()));
    }

    #[test]
    fn a_changed_key_is_found_by_its_old_value() {
        let (mut s, mut rows) = state(Engine::Postgres);
        s.set(&mut rows, 0, 0, Value::Int(10));
        assert_eq!(
            s.statements(&rows).unwrap()[0].sql,
            "UPDATE public.customers SET id = 10 WHERE id = 1"
        );
    }
}
