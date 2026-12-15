//! Startup timing for the budget check (`tools/budget.ps1`): with
//! `OLVANTHE_STARTUP_LOG=<file>` set, the time from `main` to the first
//! drawn frame is written there in milliseconds. Nothing happens otherwise.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

static STARTED: OnceLock<Instant> = OnceLock::new();
static LOGGED: AtomicBool = AtomicBool::new(false);

pub fn mark_start() {
    let _ = STARTED.set(Instant::now());
}

/// Called from the window's render: only the first call writes.
pub fn first_frame() {
    if LOGGED.swap(true, Ordering::Relaxed) {
        return;
    }
    let (Some(start), Some(path)) = (STARTED.get(), std::env::var_os("OLVANTHE_STARTUP_LOG"))
    else {
        return;
    };
    let _ = std::fs::write(path, start.elapsed().as_millis().to_string());
}
