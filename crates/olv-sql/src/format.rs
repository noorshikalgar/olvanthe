//! "Format": lays SQL out one clause per line, keyword case left as typed.
//! A thin layer over the `sqlformat` crate, so the app only names a dialect.

/// Which quoting and operators the formatter should expect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatDialect {
    Generic,
    Postgres,
    SqlServer,
}

/// The text laid out, two-space indents, one blank line between statements.
/// Comments and string contents are kept as they are.
pub fn format_sql(sql: &str, dialect: FormatDialect) -> String {
    let options = sqlformat::FormatOptions {
        indent: sqlformat::Indent::Spaces(2),
        uppercase: None,
        lines_between_queries: 2,
        max_inline_arguments: Some(60),
        max_inline_block: 60,
        max_inline_top_level: Some(60),
        joins_as_top_level: true,
        dialect: match dialect {
            FormatDialect::Generic => sqlformat::Dialect::Generic,
            FormatDialect::Postgres => sqlformat::Dialect::PostgreSql,
            FormatDialect::SqlServer => sqlformat::Dialect::SQLServer,
        },
        ..Default::default()
    };
    let mut out = sqlformat::format(sql, &sqlformat::QueryParams::None, &options);
    if sql.ends_with('\n') && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_get_their_own_line() {
        let out = format_sql(
            "select * from orders o join customers c on c.id = o.customer_id where o.id > 1",
            FormatDialect::Generic,
        );
        assert!(out.contains("\njoin customers"), "{out}");
    }

    #[test]
    fn one_clause_per_line_and_case_kept() {
        let out = format_sql(
            "select id, name from items where id > 1 order by name",
            FormatDialect::Generic,
        );
        assert!(out.starts_with("select"), "{out}");
        assert!(out.contains("\nfrom"), "{out}");
        assert!(out.contains("\nwhere"), "{out}");
        assert_eq!(
            format_sql("select 1", FormatDialect::Generic),
            "select 1",
            "short statements stay on one line"
        );
        assert!(!out.contains("SELECT"), "keyword case is left alone: {out}");
    }

    #[test]
    fn strings_and_comments_survive() {
        let sql = "-- keep me\nselect 'a  ;  b' as x;";
        let out = format_sql(sql, FormatDialect::Generic);
        assert!(out.contains("-- keep me"), "{out}");
        assert!(out.contains("'a  ;  b'"), "{out}");
    }

    #[test]
    fn statements_stay_apart() {
        let out = format_sql("select 1; select 2;", FormatDialect::Generic);
        assert_eq!(out.matches("select").count(), 2);
        assert!(out.contains(";\n\nselect 2"), "{out}");
    }
}

