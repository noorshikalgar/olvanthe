//! The Olvanthe mark: a ring broken at the top right, with a short dash and
//! a dot in the break. The ring takes the text colour and the dash and dot
//! the focus blue, so the mark follows the theme. The same shape is the
//! window and taskbar icon (assets/brand/olvanthe.ico, linked by build.rs);
//! tools/make_icon.py draws all of them.

use std::borrow::Cow;

use gpui_kit::*;

const INK: &str = "brand/mark-ink.svg";
const ACCENT: &str = "brand/mark-accent.svg";

/// The kit's bundle (Lucide icons and its own) plus the mark's two layers.
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        match path {
            INK => Ok(Some(Cow::Borrowed(include_bytes!("../assets/brand/mark-ink.svg")))),
            ACCENT => Ok(Some(Cow::Borrowed(include_bytes!("../assets/brand/mark-accent.svg")))),
            _ => gpui_kit::assets::AllAssets.load(path),
        }
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        let mut names = gpui_kit::assets::AllAssets.list(path)?;
        names.extend([INK, ACCENT].into_iter().filter(|n| n.starts_with(path)).map(SharedString::from));
        Ok(names)
    }
}

/// The mark at `size` px: two one-colour layers stacked.
pub fn mark(size: f32) -> impl IntoElement {
    div()
        .relative()
        .flex_none()
        .size(px(size))
        .child(svg().path(INK).absolute().size_full().text_color(crate::colors::text()))
        .child(svg().path(ACCENT).absolute().size_full().text_color(crate::colors::focus()))
}

#[cfg(test)]
mod tests {
    // Not `super::*`: the kit's glob brings its own `test` attribute.
    use super::{Assets, ACCENT, INK};
    use gpui_kit::AssetSource as _;

    #[test]
    fn the_mark_and_the_kit_icons_both_load() {
        assert!(matches!(Assets.load(INK), Ok(Some(_))));
        assert!(matches!(Assets.load(ACCENT), Ok(Some(_))));
        assert!(matches!(Assets.load("icons/database.svg"), Ok(Some(_))));
    }
}
