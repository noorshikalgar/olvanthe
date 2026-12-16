//! Terminal emulation for Olvanthe's terminal tabs.
//!
//! [`Terminal`] runs a program on a PTY (ConPTY on Windows) and feeds its
//! output through `alacritty_terminal`'s parser. The UI reads a
//! [`Snapshot`]: each screen line as runs of same-styled text, ready to draw,
//! plus the cursor. [`keys::key_bytes`] turns key presses into the bytes a
//! terminal program expects.

pub mod keys;
mod palette;
mod snapshot;
mod terminal;

pub use palette::Palette;
pub use snapshot::{Cursor, CursorShape, Run, Snapshot};
pub use terminal::{
    default_shell, RemoteFeed, RemoteInput, SelectKind, SpawnOptions, Tap, TermError, TermEvent,
    Terminal,
};
