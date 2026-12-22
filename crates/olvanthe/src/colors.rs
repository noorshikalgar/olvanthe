//! Colour tokens for the three studio themes (Dark, Light, Black Metal (Bathory)).
//!
//! Every colour in the UI comes from here. Each token has one value per
//! theme; the contrast tests below hold every theme to the design rules.

use std::sync::atomic::{AtomicU8, Ordering};

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{rgb, rgba, App, Rgba};
use olv_core::{Environment, ThemeChoice};

/// The themes, in the order Ctrl+K Ctrl+T cycles through them.
pub const THEMES: [ThemeChoice; 3] = [ThemeChoice::Dark, ThemeChoice::Light, ThemeChoice::Bathory];

static CURRENT: AtomicU8 = AtomicU8::new(0);

fn index(t: ThemeChoice) -> usize {
    match t {
        // Older files: Graphite was the grey default; it is Dark now.
        ThemeChoice::Dark | ThemeChoice::Graphite => 0,
        ThemeChoice::Light => 1,
        ThemeChoice::Bathory => 2,
    }
}

pub fn current() -> ThemeChoice {
    THEMES[CURRENT.load(Ordering::Relaxed) as usize % THEMES.len()]
}

pub fn is_light() -> bool {
    current() == ThemeChoice::Light
}

/// Display name of a theme.
pub fn name(t: ThemeChoice) -> &'static str {
    match t {
        ThemeChoice::Dark | ThemeChoice::Graphite => "Dark",
        ThemeChoice::Light => "Light",
        ThemeChoice::Bathory => "Black Metal (Bathory)",
    }
}

pub fn next(t: ThemeChoice) -> ThemeChoice {
    THEMES[(index(t) + 1) % THEMES.len()]
}

/// Switches every token and the component theme, and repaints all windows.
pub fn apply(theme: ThemeChoice, cx: &mut App) {
    CURRENT.store(index(theme) as u8, Ordering::Relaxed);
    let mode = if theme == ThemeChoice::Light {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    };
    Theme::change(mode, None, cx);
    Theme::update(cx, apply_to_theme);
}

/// Font sizes (design rules: nothing below 12.5 px).
pub mod type_scale {
    /// Captions, footers, badges, hints, shortcut labels.
    pub const SMALL: f32 = 13.0;
    /// Body text, lists, buttons: the same size the kit draws its
    /// buttons, menus and inputs at, so nothing looks heavier than the rest.
    pub const BODY: f32 = 14.0;
    /// SQL, grid cells, values: monospace reads large, so one step down.
    pub const MONO: f32 = 13.0;
    /// Dialog and panel titles.
    pub const TITLE: f32 = 16.0;
}

macro_rules! tokens {
    ($($name:ident => $dark:literal, $light:literal, $bathory:literal;)*) => {
        $(pub fn $name() -> Rgba {
            rgb([$dark, $light, $bathory][index(current())])
        })*

        /// Every token as (name, [dark, light, bathory]), for the tests.
        #[cfg(test)]
        pub(crate) const TOKENS: &[(&str, [u32; 3])] = &[$((stringify!($name), [$dark, $light, $bathory])),*];
    };
}

tokens! {
    //            Dark       Light      Bathory
    // Quiet frame, warm neutrals: one flat window colour that the title bar,
    // sidebar and status bar share; only the work area is a panel on it
    // (darker in the dark themes, lighter in Light). Light is never pure
    // white. Bathory follows the "Black Metal (Bathory)" base16 scheme by
    // metalelf0 (MIT); its comment grey #333333 is too dim to read, so #969696.
    canvas      => 0x221F1E, 0xECE7E2, 0x101010;
    bg_base     => 0x1C1A19, 0xFBF8F5, 0x000000;
    bg_panel    => 0x211F1E, 0xF5F0EB, 0x101010;
    bg_elevated => 0x282523, 0xFAF6F2, 0x161616;
    bg_selected => 0x332E2B, 0xEDE4DC, 0x242424;
    border      => 0x38332F, 0xE0D6CD, 0x2A2A2A;
    text        => 0xEFE9E4, 0x1F1A17, 0xC1C1C1;
    text_muted  => 0xAEA399, 0x67584C, 0x969696;
    text_soft   => 0xC4BAB1, 0x4F4238, 0xA8A8A8;
    accent      => 0xF0915A, 0xA2440F, 0xE78A53;
    // The accent laid over bg_base at 10-14 %: tinted buttons, selected rows.
    accent_soft => 0x3A2A20, 0xF9E4D6, 0x2A1A10;
    ok_text     => 0xA3E2BB, 0x1D6440, 0x9FCB9F;
    warn        => 0xF2C35A, 0x8A5300, 0xFBCB97;
    warn_soft   => 0x3D3115, 0xF6EAD0, 0x2A2116;
    error       => 0xF06A62, 0xC0302C, 0xE0645A;
    error_text  => 0xFF9A92, 0xA2221F, 0xF0948C;
    error_soft  => 0x33201F, 0xF6E3E2, 0x2A1414;
    term_bg     => 0x181615, 0xF8F4F0, 0x000000;
    // SQL syntax (all >= 5:1 on bg_base).
    syn_keyword  => 0xF0915A, 0xA34612, 0x5F8787;
    syn_function => 0xE8C77A, 0x6F5200, 0xE78A53;
    syn_number   => 0x7CC4D8, 0x0B6E99, 0xAAAAAA;
    syn_string   => 0x9CCF8A, 0x2F6B2F, 0xFBCB97;
    syn_comment  => 0xA0958B, 0x6A5B4F, 0x969696;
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
    theme.font_family = crate::fonts::UI.into();
    theme.mono_font_family = crate::fonts::mono();
    theme.mono_font_size = gpui_kit::px(type_scale::MONO);
    let accent_now: gpui_kit::Hsla = accent().into();
    // Soft studio corners: 8 on controls, 12 on islands and dialogs.
    theme.radius = gpui_kit::px(8.);
    theme.radius_lg = gpui_kit::px(12.);
    let c = &mut theme.colors;
    c.primary = accent_now;
    c.primary_hover = accent_now.opacity(0.88);
    c.primary_active = accent_now.opacity(0.76);
    // Text on a filled accent: the page colour, so no theme has pure white.
    c.primary_foreground = bg_base().into();
    c.button_primary = c.primary;
    c.button_primary_hover = c.primary_hover;
    c.button_primary_active = c.primary_active;
    c.button_primary_foreground = c.primary_foreground;
    c.background = canvas().into();
    c.border = border().into();
    // Every surface the kit draws (editor, grid, menus, inputs) follows the
    // theme too, so nothing stays on the kit's own black or white.
    c.foreground = text().into();
    c.muted_foreground = text_muted().into();
    c.popover = bg_elevated().into();
    c.popover_foreground = text().into();
    c.input = border().into();
    c.list = bg_base().into();
    c.list_even = bg_panel().into();
    c.list_hover = bg_selected().into();
    c.table = bg_base().into();
    c.table_even = bg_panel().into();
    c.table_head = bg_panel().into();
    c.table_head_foreground = text_muted().into();
    c.table_hover = bg_selected().into();
    c.table_row_border = border().into();
    // See-through: the title bar sits on the frame's glow.
    c.title_bar = gpui_kit::transparent_black();
    c.title_bar_border = gpui_kit::transparent_black();
    // Editor selection: one soft accent block across the lines.
    c.selection = accent_now.opacity(if is_light() { 0.22 } else { 0.32 });
    c.secondary = bg_elevated().into();
    c.secondary_hover = bg_selected().into();
    c.secondary_foreground = text().into();
    c.button_secondary = bg_elevated().into();
    c.button_secondary_hover = bg_selected().into();
    c.button_secondary_foreground = text().into();
    c.muted = bg_panel().into();
    // Hover and keyboard highlight in menus and lists: one step lighter than
    // the menu (darker in Daylight), never the kit's own near-black.
    c.accent = bg_selected().into();
    c.accent_foreground = text().into();
    // The SQL editor takes its background from the highlight theme.
    let mut highlight = (*theme.highlight_theme).clone();
    highlight.style.editor_background = Some(bg_base().into());
    highlight.style.editor_foreground = Some(text().into());
    // The kit only builds syntax styles from JSON (Zed theme format).
    let hex = |c: Rgba| {
        let [r, g, b] = [c.r, c.g, c.b].map(|v| (v * 255.0).round() as u8);
        format!("#{r:02x}{g:02x}{b:02x}")
    };
    let syntax = serde_json::json!({
        "keyword": { "color": hex(syn_keyword()) },
        "function": { "color": hex(syn_function()) },
        "number": { "color": hex(syn_number()) },
        "boolean": { "color": hex(syn_number()) },
        "string": { "color": hex(syn_string()) },
        "comment": { "color": hex(syn_comment()) },
        "operator": { "color": hex(text_soft()) },
        "type": { "color": hex(syn_keyword()) },
        "variable": { "color": hex(text()) },
        "property": { "color": hex(text()) },
        "punctuation": { "color": hex(text_soft()) },
    });
    if let Ok(colors) = serde_json::from_value(syntax) {
        highlight.style.syntax = colors;
    }
    theme.highlight_theme = std::sync::Arc::new(highlight);
}

#[cfg(test)]
mod tests {
    use super::{name, next, THEMES, TOKENS};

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

    fn token(name: &str, theme: usize) -> u32 {
        TOKENS
            .iter()
            .find(|t| t.0 == name)
            .unwrap_or_else(|| panic!("no token {name}"))
            .1[theme]
    }

    const NAMES: [&str; 3] = ["Dark", "Light", "Bathory"];

    /// Design rules: even the dimmest text is at least 5:1 on every surface.
    #[test]
    fn text_tokens_meet_contrast_on_every_surface() {
        let mut failures = Vec::new();
        for (theme, name) in NAMES.iter().enumerate() {
            for fg in ["text", "text_soft", "text_muted", "ok_text", "error_text"] {
                for bg in [
                    "canvas",
                    "bg_base",
                    "bg_panel",
                    "bg_elevated",
                    "bg_selected",
                    "accent_soft",
                ] {
                    let r = contrast(token(fg, theme), token(bg, theme));
                    if r < 5.0 {
                        failures.push(format!("{} {fg} on {bg}: {r:.2}", name));
                    }
                }
            }
            for syn in [
                "syn_keyword",
                "syn_function",
                "syn_number",
                "syn_string",
                "syn_comment",
            ] {
                let r = contrast(token(syn, theme), token("bg_base", theme));
                if r < 5.0 {
                    failures.push(format!("{} {syn} on bg_base: {r:.2}", name));
                }
            }
            let r = contrast(token("warn", theme), token("warn_soft", theme));
            if r < 5.0 {
                failures.push(format!("{} warn on warn_soft: {r:.2}", name));
            }
            // The connection banner: its title, its plain line and its icon.
            for fg in ["text", "text_soft", "error_text"] {
                let r = contrast(token(fg, theme), token("error_soft", theme));
                if r < 5.0 {
                    failures.push(format!("{} {fg} on error_soft: {r:.2}", name));
                }
            }
        }
        assert!(failures.is_empty(), "below 5:1:\n{}", failures.join("\n"));
    }

    /// Borders and marks that carry meaning: at least 3:1 against the base.
    #[test]
    fn accent_and_status_marks_meet_3_to_1() {
        for (theme, name) in NAMES.iter().enumerate() {
            for mark in ["accent", "error", "warn"] {
                let r = contrast(token(mark, theme), token("bg_base", theme));
                assert!(r >= 3.0, "{} {mark}: {r:.2}", name);
            }
            // Accent text on its own tint (selected items) stays readable.
            let r = contrast(token("accent", theme), token("accent_soft", theme));
            assert!(r >= 4.5, "{} accent on accent_soft: {r:.2}", name);
            // Page colour on a filled accent (Run, primary buttons).
            let r = contrast(token("bg_base", theme), token("accent", theme));
            assert!(r >= 4.5, "{} bg_base on accent: {r:.2}", name);
        }
    }

    /// The light theme is soft: no surface is pure white.
    #[test]
    fn light_avoids_pure_white() {
        for bg in [
            "canvas",
            "bg_base",
            "bg_panel",
            "bg_elevated",
            "bg_selected",
        ] {
            assert_ne!(token(bg, 1), 0xFFFFFF, "{bg}");
            assert!(luminance(token(bg, 1)) < 0.95, "{bg} is too bright");
        }
    }

    #[test]
    fn themes_cycle_in_order() {
        assert_eq!(THEMES.map(name), ["Dark", "Light", "Black Metal (Bathory)"]);
        assert_eq!(next(THEMES[2]), THEMES[0]);
    }
}
