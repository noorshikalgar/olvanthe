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

/// Font sizes (design rules: nothing below 12.5 px).
pub mod type_scale {
    /// Captions, footers, badges, hints: the smallest text allowed.
    pub const SMALL: f32 = 12.5;
    /// Body text, lists, buttons.
    pub const BODY: f32 = 13.0;
}

macro_rules! tokens {
    ($($name:ident => $dark:literal, $light:literal;)*) => {
        $(pub fn $name() -> Rgba {
            if is_light() { rgb($light) } else { rgb($dark) }
        })*

        /// Every token as (name, dark, light), for the contrast test.
        #[cfg(test)]
        pub(crate) const TOKENS: &[(&str, u32, u32)] = &[$((stringify!($name), $dark, $light)),*];
    };
}

tokens! {
    bg_base => 0x0F1115, 0xFFFFFF;
    bg_panel => 0x161921, 0xF5F6F8;
    bg_elevated => 0x1E222C, 0xFFFFFF;
    bg_selected => 0x262B37, 0xE6E8F0;
    border => 0x2A2F3A, 0xE1E4EA;
    text => 0xE6E8EE, 0x1A1D24;
    text_muted => 0x9AA2B3, 0x555C6A;
    text_soft => 0xB8BFCE, 0x3D4350;
    accent => 0x8B7CF6, 0x6D5AE6;
    ok_text => 0x7FE0AE, 0x146B42;
    warn => 0xF2A93B, 0x8A5300;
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

#[cfg(test)]
mod tests {
    use super::TOKENS;

    fn luminance(c: u32) -> f64 {
        let ch = |v: u32| {
            let s = v as f64 / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * ch((c >> 16) & 0xFF) + 0.7152 * ch((c >> 8) & 0xFF) + 0.0722 * ch(c & 0xFF)
    }

    /// WCAG contrast ratio.
    fn contrast(a: u32, b: u32) -> f64 {
        let (la, lb) = (luminance(a), luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    fn token(name: &str, light: bool) -> u32 {
        let t = TOKENS
            .iter()
            .find(|t| t.0 == name)
            .unwrap_or_else(|| panic!("no token {name}"));
        if light {
            t.2
        } else {
            t.1
        }
    }

    /// Design rules: even the dimmest text is at least 5:1 on every surface.
    #[test]
    fn text_tokens_meet_contrast_on_every_surface() {
        let mut failures = Vec::new();
        for light in [false, true] {
            for fg in ["text", "text_soft", "text_muted", "ok_text", "error_text"] {
                for bg in ["bg_base", "bg_panel", "bg_elevated", "bg_selected"] {
                    let r = contrast(token(fg, light), token(bg, light));
                    if r < 5.0 {
                        failures.push(format!(
                            "{} {fg} on {bg}: {r:.2}",
                            if light { "light" } else { "dark" }
                        ));
                    }
                }
            }
            // Warning text sits on its soft background.
            let r = contrast(token("warn", light), token("warn_soft", light));
            if r < 5.0 {
                failures.push(format!(
                    "{} warn on warn_soft: {r:.2}",
                    if light { "light" } else { "dark" }
                ));
            }
        }
        assert!(failures.is_empty(), "below 5:1:\n{}", failures.join("\n"));
    }

    /// Borders and lines that carry meaning: at least 3:1 against the base.
    #[test]
    fn accent_and_status_marks_meet_3_to_1() {
        for light in [false, true] {
            for mark in ["accent", "error", "warn"] {
                let r = contrast(token(mark, light), token("bg_base", light));
                assert!(
                    r >= 3.0,
                    "{} {mark}: {r:.2}",
                    if light { "light" } else { "dark" }
                );
            }
        }
    }
}
