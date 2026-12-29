//! Streaming export: a [`ResultSink`] that writes rows to a file as they
//! arrive, so a result of any size never sits in memory.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use olv_drivers::{Column, ResultSink, Value};
use olv_sql::{quote_ident, QuoteStyle};

/// SQL flavour for INSERT statements: how names and bytes are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Postgres,
    MySql,
    Sqlite,
    SqlServer,
    ClickHouse,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Format {
    /// RFC 4180: header row, CRLF line ends, quotes only where needed.
    Csv,
    /// Tab-separated: header row, LF line ends. Tab, newline, CR and
    /// backslash inside a value are written `\t` `\n` `\r` `\\` (the
    /// text format PostgreSQL COPY and MySQL LOAD DATA read back).
    Tsv,
    /// One JSON array of objects, column names as keys.
    Json,
    /// One JSON object per line (JSON Lines): no wrapping array, so a
    /// reader can stream it and a cut file is still valid up to the cut.
    Ndjson,
    /// A Markdown (GitHub) table: for pasting into an issue, PR or doc.
    Markdown,
    /// One `INSERT INTO table (…) VALUES (…);` per row.
    Sql { table: String, dialect: Dialect },
}

impl Format {
    pub fn extension(&self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Tsv => "tsv",
            Format::Json => "json",
            Format::Ndjson => "ndjson",
            Format::Markdown => "md",
            Format::Sql { .. } => "sql",
        }
    }
}

/// Progress and stop switch shared with the UI.
#[derive(Clone, Default)]
pub struct Progress {
    pub rows: Arc<AtomicU64>,
    pub cancel: Arc<AtomicBool>,
}

impl Progress {
    pub fn rows(&self) -> u64 {
        self.rows.load(Ordering::Relaxed)
    }
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

pub struct ExportSink<W: Write + Send> {
    out: W,
    format: Format,
    columns: Vec<Column>,
    progress: Progress,
    /// The first write error; writing stops there.
    pub error: Option<io::Error>,
    started: bool,
    rows: u64,
    /// The INSERT prefix, built once.
    insert: String,
}

impl<W: Write + Send> ExportSink<W> {
    pub fn new(out: W, format: Format, progress: Progress) -> Self {
        Self {
            out,
            format,
            columns: Vec::new(),
            progress,
            error: None,
            started: false,
            rows: 0,
            insert: String::new(),
        }
    }

    /// Closes the file's structure and flushes; returns the rows written.
    pub fn finish(mut self) -> io::Result<u64> {
        if let Some(e) = self.error.take() {
            return Err(e);
        }
        if self.format == Format::Json {
            let end: &[u8] = match (self.started, self.rows) {
                (false, _) => b"[]\n",
                (true, 0) => b"]\n",
                _ => b"\n]\n",
            };
            self.out.write_all(end)?;
        }
        self.out.flush()?;
        Ok(self.rows)
    }

    fn write_row(&mut self, row: &[Value]) -> io::Result<()> {
        let mut line = String::new();
        match &self.format {
            Format::Csv => {
                for (i, v) in row.iter().enumerate() {
                    if i > 0 {
                        line.push(',');
                    }
                    line.push_str(&csv_field(v));
                }
                line.push_str("\r\n");
            }
            Format::Tsv => {
                for (i, v) in row.iter().enumerate() {
                    if i > 0 {
                        line.push('\t');
                    }
                    line.push_str(&tsv_field(v));
                }
                line.push('\n');
            }
            Format::Json => {
                line.push_str(if self.rows == 0 { "\n  " } else { ",\n  " });
                line.push_str(&json_object(&self.columns, row));
            }
            Format::Ndjson => {
                line.push_str(&json_object(&self.columns, row));
                line.push('\n');
            }
            Format::Markdown => {
                line.push('|');
                for v in row {
                    line.push(' ');
                    line.push_str(&markdown_cell(v));
                    line.push_str(" |");
                }
                line.push('\n');
            }
            Format::Sql { dialect, .. } => {
                line.push_str(&self.insert);
                for (i, v) in row.iter().enumerate() {
                    if i > 0 {
                        line.push_str(", ");
                    }
                    line.push_str(&sql_literal(v, *dialect));
                }
                line.push_str(");\n");
            }
        }
        self.out.write_all(line.as_bytes())
    }
}

impl<W: Write + Send> ResultSink for ExportSink<W> {
    fn columns(&mut self, columns: Vec<Column>) {
        // A statement has one result set; a second one is not mixed in.
        if self.started || self.error.is_some() {
            return;
        }
        self.started = true;
        self.columns = columns;
        let head = match &self.format {
            Format::Csv => {
                let names: Vec<String> = self
                    .columns
                    .iter()
                    .map(|c| csv_field(&Value::Text(c.name.clone())))
                    .collect();
                format!("{}\r\n", names.join(","))
            }
            Format::Tsv => {
                let names: Vec<String> = self
                    .columns
                    .iter()
                    .map(|c| tsv_field(&Value::Text(c.name.clone())))
                    .collect();
                format!("{}\n", names.join("\t"))
            }
            Format::Json => "[".to_owned(),
            Format::Ndjson => String::new(),
            Format::Markdown => {
                let mut head = String::from("|");
                let mut rule = String::from("|");
                for c in &self.columns {
                    head.push(' ');
                    head.push_str(&markdown_cell(&Value::Text(c.name.clone())));
                    head.push_str(" |");
                    rule.push_str(" --- |");
                }
                format!("{head}\n{rule}\n")
            }
            Format::Sql { table, dialect } => {
                let style = quote_style(*dialect);
                let cols: Vec<String> = self
                    .columns
                    .iter()
                    .map(|c| quote_ident(&c.name, style))
                    .collect();
                self.insert = format!(
                    "INSERT INTO {} ({}) VALUES (",
                    quote_table(table, style),
                    cols.join(", ")
                );
                String::new()
            }
        };
        if let Err(e) = self.out.write_all(head.as_bytes()) {
            self.error = Some(e);
        }
    }

    fn rows(&mut self, rows: Vec<Vec<Value>>) -> bool {
        if self.error.is_some() || self.progress.cancelled() {
            return false;
        }
        for row in &rows {
            if let Err(e) = self.write_row(row) {
                self.error = Some(e);
                return false;
            }
            self.rows += 1;
        }
        self.progress.rows.store(self.rows, Ordering::Relaxed);
        !self.progress.cancelled()
    }
}

/// Writes rows already in memory to `dest`, through `dest.part` renamed
/// when complete, so a failed or cancelled save leaves no file. A cancel
/// comes back as [`io::ErrorKind::Interrupted`].
pub fn save_rows(
    dest: &std::path::Path,
    format: Format,
    columns: Vec<Column>,
    rows: std::sync::Arc<Vec<Vec<Value>>>,
    // The rows as shown (sorted, filtered); `None` = all, as they came.
    order: Option<std::sync::Arc<Vec<u32>>>,
    progress: &Progress,
) -> io::Result<u64> {
    let mut part = dest.as_os_str().to_owned();
    part.push(".part");
    let part = std::path::PathBuf::from(part);
    let result = (|| {
        let file = std::fs::File::create(&part)?;
        let mut sink = ExportSink::new(
            io::BufWriter::with_capacity(1 << 20, file),
            format,
            progress.clone(),
        );
        sink.columns(columns);
        let all = order.is_none();
        let order = order.unwrap_or_default();
        let mut shown: Box<dyn Iterator<Item = &Vec<Value>>> = match all {
            true => Box::new(rows.iter()),
            false => Box::new(order.iter().filter_map(|&i| rows.get(i as usize))),
        };
        loop {
            let chunk: Vec<Vec<Value>> = shown.by_ref().take(500).cloned().collect();
            if chunk.is_empty() || !sink.rows(chunk) {
                break;
            }
        }
        let written = sink.finish()?;
        if progress.cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        std::fs::rename(&part, dest)?;
        Ok(written)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

fn quote_style(d: Dialect) -> QuoteStyle {
    match d {
        Dialect::MySql => QuoteStyle::Backtick,
        Dialect::ClickHouse => QuoteStyle::ClickHouse,
        Dialect::SqlServer => QuoteStyle::Bracket,
        Dialect::Postgres | Dialect::Sqlite => QuoteStyle::Double,
    }
}

/// `schema.table` stays two names; each part quoted on its own.
fn quote_table(table: &str, style: QuoteStyle) -> String {
    table
        .split('.')
        .map(|p| quote_ident(p, style))
        .collect::<Vec<_>>()
        .join(".")
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn csv_field(v: &Value) -> String {
    let s = match v {
        Value::Null => return String::new(),
        Value::Bytes(b) => return format!("0x{}", hex(b)),
        other => other.to_string(),
    };
    let needs = s.contains([',', '"', '\n', '\r']) || s.starts_with(' ') || s.ends_with(' ');
    if needs {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

/// `\t` `\n` `\r` `\\` escaped; NULL is an empty field, as in CSV.
fn tsv_field(v: &Value) -> String {
    let s = match v {
        Value::Null => return String::new(),
        Value::Bytes(b) => return format!("0x{}", hex(b)),
        other => other.to_string(),
    };
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

/// A cell that renders as its text: Markdown and HTML characters escaped,
/// `|` kept inside the cell, line breaks as `<br>`. NULL is shown as an
/// empty cell, as in CSV.
fn markdown_cell(v: &Value) -> String {
    let s = match v {
        Value::Null => return String::new(),
        Value::Bytes(b) => return format!("0x{}", hex(b)),
        other => other.to_string(),
    };
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' | '`' | '*' | '_' | '[' | ']' | '|' | '~' | '#' | '!' => {
                out.push('\\');
                out.push(c);
            }
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '\r' if chars.peek() == Some(&'\n') => {}
            '\r' | '\n' => out.push_str("<br>"),
            '\t' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

fn json_object(columns: &[Column], row: &[Value]) -> String {
    let mut out = String::from("{");
    for (i, (c, v)) in columns.iter().zip(row).enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&json_string(&c.name));
        out.push_str(": ");
        out.push_str(&json_value(v));
    }
    out.push('}');
    out
}

fn json_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

fn json_value(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) if f.is_finite() => serde_json::Number::from_f64(*f)
            .map(|n| n.to_string())
            .unwrap_or_else(|| "null".into()),
        Value::Float(_) => "null".into(),
        Value::Text(s) => json_string(s),
        Value::Bytes(b) => json_string(&format!("0x{}", hex(b))),
    }
}

fn sql_literal(v: &Value, d: Dialect) -> String {
    match v {
        Value::Null => "NULL".into(),
        // SQL Server's bit has no TRUE/FALSE literals.
        Value::Bool(b) if d == Dialect::SqlServer => if *b { "1" } else { "0" }.into(),
        Value::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) if f.is_finite() => f.to_string(),
        Value::Float(_) => "NULL".into(),
        Value::Text(s) => {
            use olv_sql::StringStyle;
            let style = match d {
                Dialect::Postgres => StringStyle::Postgres,
                Dialect::MySql | Dialect::ClickHouse => StringStyle::Backslash,
                // N'…' keeps characters outside the column's code page.
                Dialect::SqlServer => StringStyle::National,
                _ => StringStyle::Standard,
            };
            olv_sql::quote_string(s, style)
        }
        Value::Bytes(b) => match d {
            // Not '\x…': read as an escape when standard_conforming_strings is off.
            Dialect::Postgres => format!("decode('{}', 'hex')", hex(b)),
            Dialect::MySql | Dialect::Sqlite => format!("X'{}'", hex(b)),
            Dialect::SqlServer => format!("0x{}", hex(b)),
            Dialect::ClickHouse => format!("unhex('{}')", hex(b)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(format: Format) -> String {
        let mut buf = Vec::new();
        let mut sink = ExportSink::new(&mut buf, format, Progress::default());
        sink.columns(vec![
            Column::new("id", "int"),
            Column::new("name", "text"),
            Column::new("raw", "blob"),
        ]);
        assert!(sink.rows(vec![
            vec![Value::Int(1), Value::Text("plain".into()), Value::Null],
            vec![
                Value::Int(2),
                Value::Text("it's \"quoted\", ok\nnext".into()),
                Value::Bytes(vec![0, 255]),
            ],
        ]));
        assert_eq!(sink.finish().unwrap(), 2);
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn csv_quotes_only_where_needed() {
        assert_eq!(
            run(Format::Csv),
            "id,name,raw\r\n1,plain,\r\n2,\"it's \"\"quoted\"\", ok\nnext\",0x00ff\r\n"
        );
    }

    #[test]
    fn json_is_one_valid_array() {
        let text = run(Format::Json);
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v[0]["name"], "plain");
        assert_eq!(v[0]["raw"], serde_json::Value::Null);
        assert_eq!(v[1]["name"], "it's \"quoted\", ok\nnext");
        assert_eq!(v[1]["raw"], "0x00ff");
        // No rows is still valid JSON.
        let mut buf = Vec::new();
        let mut sink = ExportSink::new(&mut buf, Format::Json, Progress::default());
        sink.columns(vec![Column::new("id", "int")]);
        sink.finish().unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "[]\n");
    }

    #[test]
    fn tsv_escapes_tabs_and_line_breaks() {
        assert_eq!(
            run(Format::Tsv),
            "id\tname\traw\n1\tplain\t\n2\tit's \"quoted\", ok\\nnext\t0x00ff\n"
        );
        let mut buf = Vec::new();
        let mut sink = ExportSink::new(&mut buf, Format::Tsv, Progress::default());
        sink.columns(vec![Column::new("a\tb", "text")]);
        sink.rows(vec![vec![Value::Text("x\ty\r\nC:\\temp".into())]]);
        sink.finish().unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "a\\tb\nx\\ty\\r\\nC:\\\\temp\n"
        );
    }

    #[test]
    fn ndjson_is_one_object_per_line() {
        let text = run(Format::Ndjson);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(second["name"], "it's \"quoted\", ok\nnext");
        assert_eq!(second["raw"], "0x00ff");
        assert!(text.ends_with("}\n"));
        // No rows: an empty file, which is valid NDJSON.
        let mut buf = Vec::new();
        let mut sink = ExportSink::new(&mut buf, Format::Ndjson, Progress::default());
        sink.columns(vec![Column::new("id", "int")]);
        sink.finish().unwrap();
        assert!(buf.is_empty());
    }

    #[test]
    fn markdown_table_renders_the_text_as_is() {
        assert_eq!(
            run(Format::Markdown),
            "| id | name | raw |\n| --- | --- | --- |\n| 1 | plain |  |\n\
             | 2 | it's \"quoted\", ok<br>next | 0x00ff |\n"
        );
        let mut buf = Vec::new();
        let mut sink = ExportSink::new(&mut buf, Format::Markdown, Progress::default());
        sink.columns(vec![Column::new("a|b", "text")]);
        sink.rows(vec![vec![Value::Text(
            "*x* | <b> `y`\r\nz_1 & [l](u)".into(),
        )]]);
        sink.finish().unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "| a\\|b |\n| --- |\n| \\*x\\* \\| &lt;b&gt; \\`y\\`<br>z\\_1 &amp; \\[l\\](u) |\n"
        );
    }

    #[test]
    fn sql_inserts_per_dialect() {
        let pg = run(Format::Sql {
            table: "public.Order Items".into(),
            dialect: Dialect::Postgres,
        });
        assert_eq!(
            pg.lines().next().unwrap(),
            "INSERT INTO public.\"Order Items\" (id, name, raw) VALUES (1, 'plain', NULL);"
        );
        assert!(pg.contains("'it''s \"quoted\", ok\nnext', decode('00ff', 'hex'));"));

        let my = run(Format::Sql {
            table: "t".into(),
            dialect: Dialect::MySql,
        });
        assert!(my.contains("X'00ff'"));
        let mut buf = Vec::new();
        let mut sink = ExportSink::new(
            &mut buf,
            Format::Sql {
                table: "t".into(),
                dialect: Dialect::MySql,
            },
            Progress::default(),
        );
        sink.columns(vec![Column::new("p", "text")]);
        sink.rows(vec![vec![Value::Text(r"C:\temp".into())]]);
        sink.finish().unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "INSERT INTO t (p) VALUES ('C:\\\\temp');\n"
        );
    }

    #[test]
    fn sql_server_literals_load_back() {
        let mut buf = Vec::new();
        let mut sink = ExportSink::new(
            &mut buf,
            Format::Sql {
                table: "dbo.Order Items".into(),
                dialect: Dialect::SqlServer,
            },
            Progress::default(),
        );
        sink.columns(vec![
            Column::new("ok", "bit"),
            Column::new("name", "nvarchar"),
            Column::new("raw", "varbinary"),
        ]);
        sink.rows(vec![vec![
            Value::Bool(true),
            Value::Text("it's \u{e4}".into()),
            Value::Bytes(vec![0, 255]),
        ]]);
        sink.finish().unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "INSERT INTO dbo.[Order Items] (ok, name, raw) VALUES (1, N'it''s \u{e4}', 0x00ff);\n"
        );
    }

    #[test]
    fn clickhouse_literals_load_back() {
        let mut buf = Vec::new();
        let mut sink = ExportSink::new(
            &mut buf,
            Format::Sql {
                table: "events".into(),
                dialect: Dialect::ClickHouse,
            },
            Progress::default(),
        );
        sink.columns(vec![
            Column::new("p", "String"),
            Column::new("raw", "String"),
        ]);
        sink.rows(vec![vec![
            Value::Text(r"C:\it's".into()),
            Value::Bytes(vec![0, 255]),
        ]]);
        sink.finish().unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "INSERT INTO events (p, raw) VALUES ('C:\\\\it''s', unhex('00ff'));\n"
        );
    }

    #[test]
    fn cancel_stops_the_stream() {
        let progress = Progress::default();
        let mut buf = Vec::new();
        let mut sink = ExportSink::new(&mut buf, Format::Csv, progress.clone());
        sink.columns(vec![Column::new("n", "int")]);
        assert!(sink.rows(vec![vec![Value::Int(1)]]));
        assert_eq!(progress.rows(), 1);
        progress.cancel();
        assert!(!sink.rows(vec![vec![Value::Int(2)]]));
    }

    #[test]
    fn a_write_error_stops_and_is_reported() {
        struct Full;
        impl Write for Full {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("disk full"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut sink = ExportSink::new(Full, Format::Csv, Progress::default());
        sink.columns(vec![Column::new("n", "int")]);
        assert!(!sink.rows(vec![vec![Value::Int(1)]]));
        assert_eq!(sink.finish().unwrap_err().to_string(), "disk full");
    }
}
