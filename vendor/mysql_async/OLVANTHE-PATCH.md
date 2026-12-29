# mysql_async 0.37.1, patched for Olvanthe

Upstream: https://crates.io/crates/mysql_async (MIT OR Apache-2.0, licences in this folder).
Copied from the local cargo cache, `tests/` left out. Wired in by `[patch.crates-io]` in the
workspace `Cargo.toml`.

## The patch (search for `OLVANTHE PATCH`)

`Opts::get_capabilities` (src/opts/mod.rs) no longer asks for `CLIENT_MULTI_STATEMENTS`.

With it, MySQL and MariaDB run every statement in one query string. The app's lexer and the
server do not read every string the same way: MySQL's `--` needs a space after it (`--1` is
minus minus one) and `#` starts a comment. So `select 1 --1; set session transaction read
write; delete from t` looked like one read to the app and ran as three statements on the
server, emptying a table through a read-only connection (security review 2026-12-29,
`pentest_read_only_holds_against_executable_comments`). Without the flag the server refuses
a second statement in one string. Olvanthe splits scripts itself and never needs it.

`CLIENT_MULTI_RESULTS` stays: a procedure may return several results.

No upstream option exists for this; drop the patch if one appears.
