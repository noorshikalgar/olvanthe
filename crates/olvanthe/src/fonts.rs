//! The app's two typefaces, both bundled under the SIL Open Font License:
//! Inter for the interface and JetBrains Mono (2.211) for SQL, grid cells and
//! values. Licences in assets/fonts/. If the bundled mono face cannot load,
//! the best one the system has is used.

use std::borrow::Cow;
use std::sync::OnceLock;

use gpui_kit::{App, SharedString};

pub const UI: &str = "Inter";

/// Inter's weight for ordinary text: a touch above Regular (400), which
/// reads thin on Windows. Medium (500) and up stay as they are.
pub const UI_WEIGHT: f32 = 450.;

/// Monospace faces in order of preference: JetBrains Mono (bundled, so it is
/// always there); the rest only if it somehow failed to load.
const MONO_CHOICES: &[&str] = &[
    "JetBrains Mono",
    "Cascadia Mono",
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
    let mono: &'static [u8] = include_bytes!("../assets/fonts/JetBrainsMono.ttf");
    if let Err(e) = cx.text_system().add_fonts(vec![Cow::Borrowed(mono)]) {
        eprintln!("olvanthe: could not load JetBrains Mono: {e}");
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

#[cfg(test)]
mod tests {
    /// The bundled mono face is JetBrains Mono, it is first in line, and its
    /// licence ships next to it.
    #[test]
    fn the_bundled_mono_face_is_jetbrains_mono() {
        let font: &[u8] = include_bytes!("../assets/fonts/JetBrainsMono.ttf");
        let name: Vec<u8> = "JetBrains Mono".encode_utf16().flat_map(u16::to_be_bytes).collect();
        assert!(font.windows(name.len()).any(|w| w == name.as_slice()));
        assert_eq!(super::MONO_CHOICES[0], "JetBrains Mono");
        let licence = include_str!("../assets/fonts/JetBrainsMono-LICENSE.txt");
        assert!(licence.contains("JetBrains Mono Project Authors"));
        assert!(licence.contains("SIL OPEN FONT LICENSE Version 1.1"));
    }
}
