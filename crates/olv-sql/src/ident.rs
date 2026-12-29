//! Quoting table and column names the app writes into SQL (previews,
//! generated queries). A name from the catalog is data: quoting it keeps a
//! table called `x"; drop table y; --` a name and never SQL.

/// How an engine quotes names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuoteStyle {
    /// `"name"`: PostgreSQL, SQLite, standard SQL.
    #[default]
    Double,
    /// `` `name` ``: MySQL and MariaDB.
    Backtick,
    /// `` `name` `` with backslash escapes: ClickHouse. A backslash in a
    /// ClickHouse name escapes the next character, so a name ending in `\`
    /// would swallow the closing quote and let the SQL after it through.
    ClickHouse,
    /// `[name]`: SQL Server.
    Bracket,
}

/// True when `name` is safe bare in any of our dialects: lower-case
/// letters, digits and `_`, not starting with a digit, and not a keyword.
fn plain(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !RESERVED.contains(&name)
}

/// Words that are names only when quoted (the common ones across dialects).
const RESERVED: &[&str] = &[
    "all", "and", "as", "by", "case", "check", "column", "create", "default", "delete", "desc",
    "distinct", "drop", "else", "end", "from", "group", "having", "in", "index", "insert", "into",
    "is", "join", "key", "like", "limit", "not", "null", "on", "or", "order", "primary", "select",
    "set", "table", "to", "union", "unique", "update", "user", "using", "values", "where", "with",
];

/// The name ready to paste into SQL: bare when that is safe, quoted (with
/// the closing quote doubled) otherwise.
pub fn quote_ident(name: &str, style: QuoteStyle) -> String {
    if plain(name) {
        return name.to_owned();
    }
    match style {
        QuoteStyle::Double => format!("\"{}\"", name.replace('"', "\"\"")),
        QuoteStyle::Backtick => format!("`{}`", name.replace('`', "``")),
        QuoteStyle::ClickHouse => {
            format!("`{}`", name.replace('\\', r"\\").replace('`', r"\`"))
        }
        QuoteStyle::Bracket => format!("[{}]", name.replace(']', "]]")),
    }
}

/// How an engine writes a text value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StringStyle {
    /// `'…'`, quotes doubled: SQLite, standard SQL.
    Standard,
    /// PostgreSQL: `'…'`, or `E'…'` when the text holds a backslash.
    Postgres,
    /// MySQL, MariaDB and ClickHouse: `'…'`, quotes and backslashes doubled.
    Backslash,
    /// SQL Server: `N'…'`, quotes doubled.
    National,
}

/// `s` as a string literal that ends where it should whatever the server's
/// settings (security review 2026-12-29):
///
/// - MySQL's `NO_BACKSLASH_ESCAPES` makes `\` plain text, so a quote is never
///   written as `\'`: with that mode on, `\'` ENDS the string and the rest of
///   the value runs as SQL. Doubling both `'` and `\` keeps the end in place
///   whether backslash escapes are on or off.
/// - PostgreSQL with `standard_conforming_strings = off` reads `\` in `'…'`
///   as an escape; `E'…'` always does, so text with a backslash goes in
///   `E'…'` with the backslashes doubled.
pub fn quote_string(s: &str, style: StringStyle) -> String {
    let quotes = s.replace('\'', "''");
    match style {
        StringStyle::Standard => format!("'{quotes}'"),
        StringStyle::National => format!("N'{quotes}'"),
        StringStyle::Backslash => format!("'{}'", quotes.replace('\\', r"\\")),
        StringStyle::Postgres if s.contains('\\') => {
            format!("E'{}'", quotes.replace('\\', r"\\"))
        }
        StringStyle::Postgres => format!("'{quotes}'"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_end_where_they_should() {
        assert_eq!(quote_string("o'neil", StringStyle::Standard), "'o''neil'");
        assert_eq!(quote_string("o'neil", StringStyle::National), "N'o''neil'");
        // The value that rewrote every row (MySQL, NO_BACKSLASH_ESCAPES).
        let attack = "', email = 0x70776e6564 -- ";
        assert_eq!(
            quote_string(attack, StringStyle::Backslash),
            "''', email = 0x70776e6564 -- '"
        );
        assert_eq!(quote_string(r"a\'b", StringStyle::Backslash), r"'a\\''b'");
        assert_eq!(quote_string(r"a\'b", StringStyle::Postgres), r"E'a\\''b'");
        assert_eq!(quote_string("plain", StringStyle::Postgres), "'plain'");
    }

    #[test]
    fn plain_names_stay_bare() {
        assert_eq!(quote_ident("orders", QuoteStyle::Double), "orders");
        assert_eq!(
            quote_ident("order_items2", QuoteStyle::Backtick),
            "order_items2"
        );
    }

    #[test]
    fn odd_names_are_quoted_per_dialect() {
        assert_eq!(
            quote_ident("Order Items", QuoteStyle::Double),
            "\"Order Items\""
        );
        assert_eq!(
            quote_ident("Order Items", QuoteStyle::Backtick),
            "`Order Items`"
        );
        assert_eq!(
            quote_ident("Order Items", QuoteStyle::Bracket),
            "[Order Items]"
        );
        assert_eq!(quote_ident("user", QuoteStyle::Double), "\"user\"");
        assert_eq!(
            quote_ident("2024_sales", QuoteStyle::Double),
            "\"2024_sales\""
        );
    }

    #[test]
    fn a_hostile_name_stays_a_name() {
        let evil = "x\"; drop table y; --";
        assert_eq!(
            quote_ident(evil, QuoteStyle::Double),
            "\"x\"\"; drop table y; --\""
        );
        assert_eq!(quote_ident("a`b", QuoteStyle::Backtick), "`a``b`");
        // Security review 2026-12-29: in ClickHouse a trailing backslash
        // would escape the closing quote.
        assert_eq!(quote_ident(r"x\", QuoteStyle::ClickHouse), r"`x\\`");
        assert_eq!(quote_ident("a`b", QuoteStyle::ClickHouse), r"`a\`b`");
        assert_eq!(quote_ident("a]b", QuoteStyle::Bracket), "[a]]b]");
    }
}
