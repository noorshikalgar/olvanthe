//! Lucide icons (https://lucide.dev, ISC licence), embedded by
//! `gpui_kit::assets::AllAssets`. Each icon takes the current text colour.

use gpui_kit::component::Icon;

fn lucide(name: &str) -> Icon {
    Icon::empty().path(format!("icons/{name}.svg"))
}

/// A menu item's icon: muted like the design's text-3, with room before
/// the label (the kit leaves only 4 px).
pub fn in_menu(icon: Icon) -> Icon {
    use gpui_kit::{px, Styled};
    icon.text_color(crate::colors::text_muted()).mr(px(4.))
}

macro_rules! icons {
    ($($fn_name:ident => $file:literal),* $(,)?) => {
        $(pub fn $fn_name() -> Icon { lucide($file) })*
    };
}

icons! {
    // Activity bar
    database => "database",
    terminal => "square-terminal",
    tunnels => "cable",
    macros => "zap",
    history => "clock",
    settings => "settings",
    // Tree
    plus => "plus",
    chevron_down => "chevron-down",
    chevron_right => "chevron-right",
    chevron_up => "chevron-up",
    key => "key-round",
    link => "link",
    table => "table-2",
    view => "eye",
    // Toolbar
    play => "play",
    run_script => "file-play",
    stop => "square",
    commit => "check",
    rollback => "undo-2",
    commit_mode => "git-commit-horizontal",
    lock => "lock",
    // Output panel
    results => "rows-3",
    // Status
    plug => "plug",
    warning => "triangle-alert",
    error => "circle-x",
    ok_mark => "circle-check",
    pin => "pin",
    superuser => "shield-alert",
    export => "download",
    folder => "folder-open",
    wrap => "wrap-text",
    value => "panel-right-open",
    pin_off => "pin-off",
    reopen => "rotate-ccw",
    close_others => "copy-x",
    close_right => "arrow-right-to-line",
    search => "search",
    spinner => "loader-circle",
    locate => "locate",
    sun => "sun",
    sql_file => "file-code",
    close => "x",
    copy => "copy",
    unplug => "unplug",
    reconnect => "refresh-cw",
    moon => "moon",
    server => "server",
    sqlite_file => "hard-drive",
    edit => "pencil",
    delete => "trash",
    arrow_right => "arrow-right",
    switcher => "chevrons-up-down",
    workspace => "layers",
    ok_check => "check",
    generate => "wand-sparkles",
    insert => "text-cursor-input",
    more => "ellipsis",
}
