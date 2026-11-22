//! Colour tokens from the PRD (section 6.8), dark theme.

use gpui_kit::{rgb, rgba, Rgba};
use olv_core::Environment;

pub fn bg_base() -> Rgba {
    rgb(0x0F1115)
}
pub fn bg_panel() -> Rgba {
    rgb(0x161921)
}
pub fn bg_elevated() -> Rgba {
    rgb(0x1E222C)
}
pub fn bg_selected() -> Rgba {
    rgb(0x262B37)
}
pub fn border() -> Rgba {
    rgb(0x2A2F3A)
}
pub fn text() -> Rgba {
    rgb(0xE6E8EE)
}
pub fn text_muted() -> Rgba {
    rgb(0x8B93A5)
}
pub fn text_soft() -> Rgba {
    rgb(0xB8BFCE)
}
pub fn accent() -> Rgba {
    rgb(0x8B7CF6)
}
pub fn ok_text() -> Rgba {
    rgb(0x7FE0AE)
}
pub fn warn() -> Rgba {
    rgb(0xF2A93B)
}
pub fn warn_soft() -> Rgba {
    rgb(0x3D2E12)
}
pub fn error() -> Rgba {
    rgb(0xF0524F)
}
pub fn error_text() -> Rgba {
    rgb(0xFF8A87)
}
pub fn error_soft() -> Rgba {
    rgb(0x2A1517)
}

/// The environment's colour: tab strip, dot and badge.
pub fn env(e: Environment) -> Rgba {
    match e {
        Environment::Local => rgb(0x3FB97A),
        Environment::Dev => rgb(0x4C9AFF),
        Environment::Staging => rgb(0xF2A93B),
        Environment::Prod => rgb(0xF0524F),
    }
}

/// Points the component theme's primary colours at our accent, so primary
/// buttons, focus rings and selections use it.
pub fn apply_to_theme(theme: &mut gpui_kit::component::Theme) {
    let c = &mut theme.colors;
    c.primary = rgb(0x8B7CF6).into();
    c.primary_hover = rgb(0x9A8DF8).into();
    c.primary_active = rgb(0x7A6AE8).into();
    c.primary_foreground = rgb(0x0F1115).into();
    c.button_primary = c.primary;
    c.button_primary_hover = c.primary_hover;
    c.button_primary_active = c.primary_active;
    c.button_primary_foreground = c.primary_foreground;
    c.background = bg_base().into();
    c.border = border().into();
}

/// 8% Prod tint behind the editor toolbar.
pub fn prod_tint() -> Rgba {
    rgba(0xF0524F14)
}
