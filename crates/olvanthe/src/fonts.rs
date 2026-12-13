//! The app's two typefaces: Inter for the interface (bundled, SIL Open Font
//! License, see assets/fonts/Inter-LICENSE.txt) and one monospace face for
//! SQL, grid cells and values, picked from what the system has.

use std::borrow::Cow;
use std::sync::OnceLock;

use gpui_kit::{App, SharedString};

pub const UI: &str = "Inter";

/// Monospace faces in order of preference. Cascadia Mono ships with
/// Windows 11; the rest cover older Windows, macOS and Linux.
const MONO_CHOICES: &[&str] = &[
    "Cascadia Mono",
    "JetBrains Mono",
    "SF Mono",
    "Menlo",
    "Consolas",
    "DejaVu Sans Mono",
];

static MONO: OnceLock<SharedString> = OnceLock::new();

/// Registers the bundled faces and settles the monospace one. Call once,
/// before the first window.
pub fn load(cx: &mut App) {
    let inter: &'static [u8] = include_bytes!("../assets/fonts/InterVariable.ttf");
    if let Err(e) = cx.text_system().add_fonts(vec![Cow::Borrowed(inter)]) {
        eprintln!("olvanthe: could not load Inter: {e}");
    }
    let installed = cx.text_system().all_font_names();
    let pick = MONO_CHOICES
        .iter()
        .find(|f| installed.iter().any(|n| n == *f))
        .copied()
        .unwrap_or("Consolas");
    let _ = MONO.set(pick.into());
}

/// The monospace family for code and data.
pub fn mono() -> SharedString {
    MONO.get().cloned().unwrap_or_else(|| "Consolas".into())
}
