//! The value viewer's formatting: one cell shown in full as text, pretty
//! JSON or a hex dump. Pure functions; the panel lives in `workspace.rs`.

use olv_drivers::Value;

/// Characters drawn at most; Copy still takes the whole value.
pub const SHOW_CHARS: usize = 200_000;
/// Bytes drawn at most in the hex dump.
pub const SHOW_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Text,
    Json,
    Hex,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::Text => "Text",
            Mode::Json => "JSON",
            Mode::Hex => "Hex",
        }
    }
}

/// The mode a value opens in: bytes as hex, JSON objects/arrays pretty,
/// everything else as text.
pub fn default_mode(v: &Value) -> Mode {
    match v {
        Value::Bytes(_) => Mode::Hex,
        Value::Text(s) if pretty_json(s).is_some() => Mode::Json,
        _ => Mode::Text,
    }
}

/// Modes that make sense for this value (JSON only when it parses).
pub fn modes(v: &Value) -> Vec<Mode> {
    let mut m = vec![Mode::Text];
    if let Value::Text(s) = v {
        if pretty_json(s).is_some() {
            m.push(Mode::Json);
        }
    }
    m.push(Mode::Hex);
    m
}

/// Objects and arrays re-indented, keys in their original order. Bare
/// scalars (`42`, `"x"`) are not worth a JSON view.
pub fn pretty_json(s: &str) -> Option<String> {
    let t = s.trim_start();
    if !(t.starts_with('{') || t.starts_with('[')) {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(s).ok()?;
    serde_json::to_string_pretty(&v).ok()
}

/// The bytes behind a value: text as UTF-8, numbers as their text.
pub fn bytes_of(v: &Value) -> Vec<u8> {
    match v {
        Value::Bytes(b) => b.clone(),
        Value::Null => Vec::new(),
        other => other.to_string().into_bytes(),
    }
}

/// `00000010  48 65 6c 6c 6f 20 77 6f  72 6c 64 0a           |Hello world.|`
pub fn hex_dump(bytes: &[u8], limit: usize) -> String {
    let mut out = String::new();
    for (i, chunk) in bytes[..bytes.len().min(limit)].chunks(16).enumerate() {
        out.push_str(&format!("{:08x}  ", i * 16));
        for j in 0..16 {
            match chunk.get(j) {
                Some(b) => out.push_str(&format!("{b:02x} ")),
                None => out.push_str("   "),
            }
            if j == 7 {
                out.push(' ');
            }
        }
        out.push_str(" |");
        out.extend(chunk.iter().map(|&b| {
            if b.is_ascii_graphic() || b == b' ' {
                b as char
            } else {
                '.'
            }
        }));
        out.push_str("|\n");
    }
    if bytes.len() > limit {
        out.push_str(&format!("… {} more bytes", bytes.len() - limit));
    }
    out
}

/// The text the panel shows for a value in a mode, cut to what can be drawn.
/// Returns the text and whether it was cut.
pub fn render(v: &Value, mode: Mode) -> (String, bool) {
    let full = match (mode, v) {
        (_, Value::Null) => return ("NULL".into(), false),
        (Mode::Hex, _) => {
            return (
                hex_dump(&bytes_of(v), SHOW_BYTES),
                bytes_of(v).len() > SHOW_BYTES,
            )
        }
        (Mode::Json, Value::Text(s)) => pretty_json(s).unwrap_or_else(|| s.clone()),
        (_, Value::Bytes(b)) => String::from_utf8_lossy(b).into_owned(),
        (_, other) => other.to_string(),
    };
    match full.char_indices().nth(SHOW_CHARS) {
        Some((cut, _)) => (full[..cut].to_owned(), true),
        None => (full, false),
    }
}

/// What Copy puts on the clipboard: the whole value, in the mode shown.
pub fn copy_text(v: &Value, mode: Mode) -> String {
    match (mode, v) {
        (_, Value::Null) => String::new(),
        (Mode::Hex, _) => hex_dump(&bytes_of(v), usize::MAX),
        (Mode::Json, Value::Text(s)) => pretty_json(s).unwrap_or_else(|| s.clone()),
        (_, Value::Bytes(b)) => String::from_utf8_lossy(b).into_owned(),
        (_, other) => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_is_pretty_and_keeps_key_order() {
        let v = Value::Text(r#"{"b":1,"a":[1,2],"c":{"z":null}}"#.into());
        assert_eq!(default_mode(&v), Mode::Json);
        let (text, cut) = render(&v, Mode::Json);
        assert!(!cut);
        assert_eq!(
            text,
            "{\n  \"b\": 1,\n  \"a\": [\n    1,\n    2\n  ],\n  \"c\": {\n    \"z\": null\n  }\n}"
        );
        assert_eq!(modes(&v), [Mode::Text, Mode::Json, Mode::Hex]);
    }

    #[test]
    fn plain_text_and_scalars_are_not_json() {
        assert_eq!(default_mode(&Value::Text("hello".into())), Mode::Text);
        assert_eq!(default_mode(&Value::Text("42".into())), Mode::Text);
        assert_eq!(default_mode(&Value::Text("{broken".into())), Mode::Text);
        assert_eq!(modes(&Value::Int(1)), [Mode::Text, Mode::Hex]);
    }

    #[test]
    fn bytes_open_as_a_hex_dump() {
        let v = Value::Bytes(b"Hello world\n\x00\xff".to_vec());
        assert_eq!(default_mode(&v), Mode::Hex);
        let (text, _) = render(&v, Mode::Hex);
        assert_eq!(
            text,
            "00000000  48 65 6c 6c 6f 20 77 6f  72 6c 64 0a 00 ff        |Hello world...|\n"
        );
    }

    #[test]
    fn long_values_are_cut_for_drawing_but_copied_whole() {
        let v = Value::Text("x".repeat(SHOW_CHARS + 10));
        let (text, cut) = render(&v, Mode::Text);
        assert!(cut);
        assert_eq!(text.len(), SHOW_CHARS);
        assert_eq!(copy_text(&v, Mode::Text).len(), SHOW_CHARS + 10);

        let big = Value::Bytes(vec![0; SHOW_BYTES + 1]);
        let (dump, cut) = render(&big, Mode::Hex);
        assert!(cut);
        assert!(dump.ends_with("… 1 more bytes"));
    }

    #[test]
    fn null_says_so() {
        assert_eq!(render(&Value::Null, Mode::Text), ("NULL".into(), false));
        assert_eq!(copy_text(&Value::Null, Mode::Hex), "");
    }
}
