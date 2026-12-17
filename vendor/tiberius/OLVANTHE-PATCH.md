# tiberius 0.13.0, patched for Olvanthe

Upstream: https://crates.io/crates/tiberius (MIT OR Apache-2.0, licences in this folder).
Wired in by `[patch.crates-io]` in the workspace `Cargo.toml`.

## The patch (search for `OLVANTHE PATCH`)

`flush_done_attention` (src/tds/stream/token.rs) and a helper `expect_next_message`
(src/client/connection.rs).

`Client::cancel_query` sends a TDS Attention and drains until the acknowledging
`DONE` (with `DONE_ATTN`). SQL Server 2022 ends the interrupted response with its
own end of message and sends the acknowledgement as a separate message. 0.13.0
stopped at the first end of message, returned "Never got a DONE token
acknowledging the Attention signal", and left the acknowledgement on the wire:
the next query read it as its own empty answer, and every later query got the
answer of the one before. The patch reads on into the next message (at most 4).

Reproduced with `waitfor delay` + cancel, then `select 7`, `select 8`:
unpatched gives `[]`, `[7]`, `[8]`.

Drop this folder and the `[patch]` entry when upstream fixes it.

## Patch 2: a caller-built rustls config (search for `OLVANTHE PATCH`)

`Config::rustls_client_config(Arc<ClientConfig>)` (src/client/config.rs) and its use at
the top of `TlsStream::new` (src/client/tls_stream/rustls_tls_stream.rs).

Olvanthe checks certificates the same way for every engine (Security: Prefer, Require,
Verify CA, Verify full; a CA file *replaces* this PC's store rather than adding to it).
tiberius can neither check the CA while ignoring the name, nor trust only a given CA.
With this hook Olvanthe hands over its own rustls config; the name checked is
`hostname_in_certificate` (or the host), and handshake errors come back unchanged.
