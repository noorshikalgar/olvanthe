<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/logo-dark.svg">
    <img src=".github/logo-light.svg" width="112" height="112" alt="Olvanthe logo: a ring with a blue arc and dot">
  </picture>
</p>

<h1 align="center">Olvanthe</h1>

<p align="center">
  <b>A database client and an SSH terminal in one fast, native window.</b><br>
  Written in Rust, drawn on the GPU. Careful with production by design.
</p>

<p align="center">
  <a href="https://github.com/noorshikalgar/olvanthe/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/noorshikalgar/olvanthe?include_prereleases&label=release&color=2B59C3"></a>
  <img alt="Windows 10 and 11" src="https://img.shields.io/badge/Windows-10%20%7C%2011-2B59C3">
  <img alt="macOS and Linux coming soon" src="https://img.shields.io/badge/macOS%20%26%20Linux-coming%20soon-6e7781">
  <a href="LICENSE"><img alt="Licence GPL-3.0-or-later" src="https://img.shields.io/badge/licence-GPL--3.0-2B59C3"></a>
  <img alt="Built with Claude" src="https://img.shields.io/badge/built%20with-Claude-D97757">
</p>

<p align="center">
  <a href="https://noorshikalgar.github.io/olvanthe/"><b>Website</b></a> ·
  <a href="https://github.com/noorshikalgar/olvanthe/releases/latest"><b>Download</b></a> ·
  <a href="#what-it-does">Features</a> ·
  <a href="#build-it">Build from source</a> ·
  <a href="#disclaimer">Disclaimer</a>
</p>

<p align="center">
  <img src=".github/demo.gif" width="900" alt="A 50-second tour: a query runs, autocomplete picks a column through its alias, the ER diagram of 205 tables, a tab switched to Prod turns red and refuses a DELETE, split view, and the Light theme from the command palette">
</p>

## Download

Get **Olvanthe-Setup.exe** from the [latest release](https://github.com/noorshikalgar/olvanthe/releases/latest)
(Windows 10 and 11, 64-bit). Setup installs for your user only, no administrator needed, and the uninstaller
is in Windows Settings → Apps.

**Not signed yet.** Windows SmartScreen warns the first time: choose *More info*, then *Run anyway*,
after checking the file's SHA-256 against the one on the release page. macOS and Linux builds are coming.

## What it does

![Olvanthe: a query on a Dev database with its results](.github/screenshot.webp)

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
