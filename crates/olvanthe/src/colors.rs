//! Colour tokens from the PRD (section 6.8), for the dark and light themes.

use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{rgb, rgba, App, Rgba};
use olv_core::Environment;

static LIGHT: AtomicBool = AtomicBool::new(false);

pub fn is_light() -> bool {
    LIGHT.load(Ordering::Relaxed)
}

/// Switches every token and the component theme, and repaints all windows.
pub fn apply(light: bool, cx: &mut App) {
    LIGHT.store(light, Ordering::Relaxed);
    Theme::change(
        if light {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        },
        None,
        cx,
    );
    Theme::update(cx, apply_to_theme);
}

macro_rules! tokens {
    ($($name:ident => $dark:literal, $light:literal;)*) => {
        $(pub fn $name() -> Rgba {
            if is_light() { rgb($light) } else { rgb($dark) }
        })*
    };
}

tokens! {
    bg_base => 0x0F1115, 0xFFFFFF;
    bg_panel => 0x161921, 0xF5F6F8;
    bg_elevated => 0x1E222C, 0xFFFFFF;
    bg_selected => 0x262B37, 0xE6E8F0;
    border => 0x2A2F3A, 0xE1E4EA;
    text => 0xE6E8EE, 0x1A1D24;
    text_muted => 0x8B93A5, 0x5F6675;
    text_soft => 0xB8BFCE, 0x3D4350;
    accent => 0x8B7CF6, 0x6D5AE6;
    ok_text => 0x7FE0AE, 0x1E8E56;
    warn => 0xF2A93B, 0xB97600;
    warn_soft => 0x3D2E12, 0xFDF1DC;
    error => 0xF0524F, 0xD1302D;
    error_text => 0xFF8A87, 0xB42320;
    error_soft => 0x2A1517, 0xFDECEC;
}

/// The environment's colour: tab strip, dot and badge.
pub fn env(e: Environment) -> Rgba {
    let (dark, light) = match e {
        Environment::Local => (0x3FB97A, 0x1E8E56),
        Environment::Dev => (0x4C9AFF, 0x1F6FD1),
        Environment::Staging => (0xF2A93B, 0xB97600),
        Environment::Prod => (0xF0524F, 0xD1302D),
    };
    rgb(if is_light() { light } else { dark })
}

/// 8% Prod tint behind the editor toolbar.
pub fn prod_tint() -> Rgba {
    if is_light() {
        rgba(0xD1302D14)
    } else {
        rgba(0xF0524F14)
    }
}

/// Points the component theme at our tokens, so primary buttons, focus
/// rings, selections and panel backgrounds match.
pub fn apply_to_theme(theme: &mut Theme) {
    let light = is_light();
    let c = &mut theme.colors;
    c.primary = accent().into();
    c.primary_hover = rgb(if light { 0x5B48D6 } else { 0x9A8DF8 }).into();
    c.primary_active = rgb(if light { 0x4E3CC4 } else { 0x7A6AE8 }).into();
    c.primary_foreground = rgb(if light { 0xFFFFFF } else { 0x0F1115 }).into();
    c.button_primary = c.primary;
    c.button_primary_hover = c.primary_hover;
    c.button_primary_active = c.primary_active;
    c.button_primary_foreground = c.primary_foreground;
    c.background = bg_base().into();
    c.border = border().into();
}
