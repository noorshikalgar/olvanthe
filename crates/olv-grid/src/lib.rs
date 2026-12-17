//! The result set behind the grid: columns, rows as they stream in, cell
//! text for display, column widths and the copy formats.

pub mod export;
pub mod view;

use std::sync::Arc;

use olv_drivers::{Column, Value};

/// Longest text drawn in one cell before it is cut with `…`. The full value
/// stays in the row and is what gets copied.
pub const CELL_DISPLAY_CHARS: usize = 200;

#[derive(Debug, Default, Clone)]
pub struct ResultSet {
    pub columns: Vec<Column>,
    /// Shared, so a sort or a filter can read them off the UI thread; a
    /// change copies them only while such a job still holds them.
    pub rows: Arc<Vec<Vec<Value>>>,
}

impl ResultSet {
    pub fn new(columns: Vec<Column>) -> Self {
        Self {
            columns,
            rows: Arc::new(Vec::new()),
        }
    }

    pub fn clear(&mut self) {
        self.columns.clear();
        self.rows = Arc::new(Vec::new());
    }

    pub fn push_rows(&mut self, rows: Vec<Vec<Value>>) {
        let first = self.rows.is_empty();
        Arc::make_mut(&mut self.rows).extend(rows);
        if first {
            self.infer_numeric();
        }
    }

    /// Columns with no declared type (SQLite expressions such as `count(*)`)
    /// count as numeric when their first non-null values are all numbers.
    fn infer_numeric(&mut self) {
        for (i, col) in self.columns.iter_mut().enumerate() {
            if !col.type_name.is_empty() {
                continue;
            }
            let mut seen = self
                .rows
                .iter()
                .take(50)
                .filter_map(|r| r.get(i))
                .filter(|v| !v.is_null())
                .peekable();
            if seen.peek().is_some() {
                col.numeric = seen.all(|v| matches!(v, Value::Int(_) | Value::Float(_)));
            }
        }
    }

    pub fn value(&self, row: usize, col: usize) -> Option<&Value> {
        self.rows.get(row)?.get(col)
    }

    /// Text drawn in a cell: one line, cut to [`CELL_DISPLAY_CHARS`].
    pub fn cell_text(&self, row: usize, col: usize) -> String {
        match self.value(row, col) {
            None => String::new(),
            Some(v) => display_text(v),
        }
    }

    /// Width in pixels for a column, from its header and the first rows.
    pub fn column_width(&self, col: usize, char_px: f32) -> f32 {
        let header = self
            .columns
            .get(col)
            .map_or(0, |c| c.name.chars().count() + 2);
        let longest = self
            .rows
            .iter()
            .take(200)
            .map(|r| r.get(col).map_or(0, |v| display_text(v).chars().count()))
            .max()
            .unwrap_or(0);
        let chars = header.max(longest).clamp(4, 48);
        chars as f32 * char_px + 24.0
    }

    /// Rows as tab-separated text with a header line, for the clipboard.
    pub fn to_tsv(&self, rows: std::ops::Range<usize>) -> String {
        let mut out = self
            .columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>()
            .join("\t");
        for r in rows.filter_map(|i| self.rows.get(i)) {
            out.push('\n');
            let line: Vec<String> = r.iter().map(tsv_field).collect();
            out.push_str(&line.join("\t"));
        }
        out
    }
}

/// One-line display text for a value. A line break shows as "↵" so text
/// that had several lines does not pass for one; a tab is a space.
pub fn display_text(v: &Value) -> String {
    let s = v.to_string().replace("\r\n", "\n");
    let one_line: String = s
        .chars()
        .map(|c| match c {
            '\n' | '\r' => '↵',
            '\t' => ' ',
            c => c,
        })
        .collect();
    if one_line.chars().count() > CELL_DISPLAY_CHARS {
        let cut: String = one_line.chars().take(CELL_DISPLAY_CHARS).collect();
        format!("{cut}…")
    } else {
        one_line
    }
}

fn tsv_field(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        other => other.to_string().replace(['\t', '\n', '\r'], " "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> ResultSet {
        let mut rs = ResultSet::new(vec![Column::new("id", "int8"), Column::new("note", "text")]);
        rs.push_rows(vec![
            vec![Value::Int(1), Value::Text("hello\tworld\nline 2".into())],
            vec![Value::Int(2), Value::Null],
        ]);
        rs
    }

    #[test]
    fn cell_text_is_one_line() {
        let rs = sample();
        assert_eq!(rs.cell_text(0, 1), "hello world↵line 2");
        assert_eq!(rs.cell_text(1, 1), "NULL");
        assert_eq!(rs.cell_text(9, 9), "");
        let crlf = Value::Text("a\r\nb\rc".into());
        assert_eq!(
            display_text(&crlf),
            "a↵b↵c",
            "a Windows line break is one mark"
        );
    }

    #[test]
    fn long_text_is_cut() {
        let t = display_text(&Value::Text("x".repeat(500)));
        assert_eq!(t.chars().count(), CELL_DISPLAY_CHARS + 1);
        assert!(t.ends_with('…'));
    }

    #[test]
    fn tsv_has_header_and_empty_nulls() {
        assert_eq!(
            sample().to_tsv(0..2),
            "id\tnote\n1\thello world line 2\n2\t"
        );
    }

    #[test]
    fn untyped_number_columns_become_numeric() {
        let mut rs = ResultSet::new(vec![
            Column::new("status", ""),
            Column::new("n", ""),
            Column::new("mixed", ""),
        ]);
        rs.push_rows(vec![
            vec![Value::Text("paid".into()), Value::Int(3), Value::Int(1)],
            vec![
                Value::Text("x".into()),
                Value::Null,
                Value::Text("a".into()),
            ],
        ]);
        assert!(!rs.columns[0].numeric);
        assert!(rs.columns[1].numeric);
        assert!(!rs.columns[2].numeric);
    }

    #[test]
    fn widths_are_clamped() {
        let rs = sample();
        let w = rs.column_width(0, 7.0);
        assert_eq!(w, 4.0 * 7.0 + 24.0);
        assert!(rs.column_width(1, 7.0) <= 48.0 * 7.0 + 24.0);
    }
}
