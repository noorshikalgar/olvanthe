//! SQL statement splitting and the danger classifier.
//!
//! The splitter understands single and double quotes, `--` and `/* */`
//! comments and PostgreSQL dollar quoting (`$$ … $$`, `$tag$ … $tag$`), so a
//! semicolon inside any of those never ends a statement.

pub mod complete;
mod danger;
mod edit;
mod format;
mod ident;
mod preview;
mod split;

pub use danger::{classify, is_read_only, Danger, DangerKind};
pub use edit::{edit_source, EditSource, NotEditable};
pub use format::{format_sql, FormatDialect};
pub use ident::{quote_ident, quote_string, QuoteStyle, StringStyle};
pub use preview::{preview_select, PreviewError};
pub use split::{in_code, split, statement_at, Statement};
