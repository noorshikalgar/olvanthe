//! Olvanthe desktop app.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod actions;
mod colors;
mod demo;
mod grid;
mod icons;
mod io;
mod runtime;
mod workspace;

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::*;

fn main() {
    runtime::init();
    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);
            Theme::update(cx, colors::apply_to_theme);
            actions::bind_keys(cx);

            let options = WindowOptions {
                window_bounds: Some(WindowBounds::centered(size(px(1440.), px(900.)), cx)),
                titlebar: Some(gpui_kit::component::TitleBar::title_bar_options()),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| workspace::Workspace::new(window, cx))
            })
            .expect("failed to open the Olvanthe window");
            cx.activate(true);
        });
}
