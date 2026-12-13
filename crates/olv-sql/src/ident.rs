//! Quoting table and column names the app writes into SQL (previews,
//! generated queries). A name from the catalog is data: quoting it keeps a
//! table called `x"; drop table y; --` a name and never SQL.

/// How an engine quotes names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuoteStyle {
    /// `"name"`: PostgreSQL, SQLite, ClickHouse, standard SQL.
    Double,
    /// `` `name` ``: MySQL and MariaDB.
    Backtick,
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
        QuoteStyle::Bracket => format!("[{}]", name.replace(']', "]]")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(quote_ident("a]b", QuoteStyle::Bracket), "[a]]b]");
    }
}
