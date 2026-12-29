//! Olvanthe desktop app.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod actions;
mod alter;
mod brand;
mod cli;
mod colors;
mod completion;
mod conn_url;
mod demo;
mod diagram;
mod fonts;
mod grid;
mod grid_edit;
mod icons;
mod io;
mod memory;
mod menu_state;
mod plain_errors;
mod runtime;
mod ssh;
mod startup;
mod terminal_view;
mod value_view;
mod workspace;

use gpui_kit::*;
use olv_core::Settings;

fn main() {
    startup::mark_start();
    runtime::init();
    let settings = olv_core::config_dir()
        .and_then(|dir| Settings::load(&dir.join("settings.toml")))
        .unwrap_or_default();
    gpui_kit::application()
        .with_assets(brand::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            fonts::load(cx);
            colors::apply(settings.theme, cx);
            actions::bind_keys(cx);
            workspace::install_tooltip_timing(cx);

            let options = WindowOptions {
                window_bounds: Some(WindowBounds::centered(size(px(1440.), px(900.)), cx)),
                // The kit leaves the title empty: Alt+Tab, the taskbar and
                // screen readers then had no name for the window.
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some("Olvanthe".into()),
                    ..gpui_kit::component::TitleBar::title_bar_options()
                }),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| workspace::Workspace::new(window, cx))
            })
            .expect("failed to open the Olvanthe window");
            cx.activate(true);
        });
}
