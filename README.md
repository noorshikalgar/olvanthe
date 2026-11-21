# Olvanthe

A database client and an SSH terminal in one fast, native window. Written in Rust and drawn on the GPU
with [GPUI](https://www.gpui.rs/) through [GPUI Kit](https://gpui-kit.com).

![Olvanthe: a query on a Dev database with its results](.github/screenshot.webp)

**Status: preview.** Windows 10 and 11 (64-bit) first; macOS and Linux are coming. Builds are not
code-signed yet, so Windows SmartScreen warns on first start.

## What it does

**Databases:** PostgreSQL, MySQL, MariaDB, SQL Server, SQLite and ClickHouse.

- SQL editor with autocomplete for tables, columns, aliases and CTEs; Format SQL; Explain.
- Results stream into a grid that stays smooth with a million rows. Sort, filter, page, and export to
  CSV, TSV, JSON, NDJSON, Markdown or INSERT statements.
- Edit cells in the grid, see the exact SQL first, save in one go.
- Database tree, a Details tab (columns, keys, indexes, functions, triggers, roles), Generate DDL,
  Change structure (ALTER), and an ER diagram.
- Query history per connection, command palette, split view, three themes, macros (Rhai scripts).

**Safety:**

- Dev, Staging and Prod look different on the tab, the address bar and the Run button.
- An UPDATE or DELETE can show the rows it will touch before it runs.
- Read-only connections, manual commit, and typing the name before DROP or TRUNCATE, as settings per
  connection.
- Passwords live in the OS keychain, never in a file. TLS on every engine, with your own CA and
  client certificates.

**Servers:** terminal tabs (local and SSH), SSH hosts with known_hosts checks, jump hosts at any depth,
and databases reached through SSH tunnels.

## Build it

Needs Rust (the pinned toolchain in `rust-toolchain.toml` installs itself) and, on Windows, the MSVC
build tools.

```bash
cargo run --release
```

On first start Olvanthe creates a small demo SQLite database in its config folder and connects to
it, so there is something to query right away.

| Shortcut | Action |
| --- | --- |
| Ctrl+Enter | Run the statement under the cursor (or the selection) |
| Ctrl+Shift+Enter | Run every statement in the editor |
| Ctrl+. | Cancel the running query |
| Alt+Enter | Preview the rows an UPDATE or DELETE would change |
| Ctrl+Space | Suggestions at the cursor |
| Ctrl+Shift+P | Command palette (every command and its key) |
| Ctrl+B / Ctrl+J | Side panel / output panel |
| Ctrl+K Ctrl+T | Switch theme |

On macOS, Ctrl is Cmd.

## Tests

```bash
cargo test --workspace
```

Tests that need a real server are skipped unless an environment variable points at one, for example
`OLV_TEST_PG=postgres://user:password@localhost:5432/postgres` for PostgreSQL. The variable for each
engine is at the top of its test module.

## Layout

```
crates/
  olvanthe/     the app: window, views, theme, shortcuts
  olv-core/     connections, environments, settings, keychain secrets
  olv-drivers/  one Session trait, a driver per engine (streaming, cancel, TLS)
  olv-sql/      statement splitter, autocomplete, danger checks, formatting
  olv-grid/     result sets, cell text, export formats
  olv-ssh/      SSH sessions, jump hosts, tunnels
  olv-term/     terminal emulation
  olv-macro/    Rhai macros
vendor/         two database drivers with small patches (see the PATCH notes inside)
```

## Built with Claude

Olvanthe is developed together with [Claude](https://claude.com/claude-code), Anthropic's AI: much
of the code, the tests and the design work were written with it as a pair programmer, then reviewed
and tried by a person. Commits it helped with say so.

## Disclaimer

**Use it at your own risk.** Olvanthe runs the statements you give it against real databases and
servers, and those can change or delete data. Keep backups and try new things on a copy first. The
authors are not responsible for any data loss, damage or downtime that comes from using it.

## License

Olvanthe is free software: you can redistribute it and/or modify it under the terms of the
GNU General Public License as published by the Free Software Foundation, either version 3 of
the License, or (at your option) any later version. See [LICENSE](LICENSE).

It is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even
the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.
