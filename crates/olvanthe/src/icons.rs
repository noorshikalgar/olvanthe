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

        /// Every file the app asks for, so a test can check the bundle has it.
        #[cfg(test)]
        pub(crate) const ALL_FILES: &[&str] = &[$($file),*];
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
    more_rows => "chevrons-down",
    key => "key-round",
    link => "link",
    table => "table-2",
    view => "eye",
    // Toolbar
    play => "play",
    run_script => "list-video",
    format => "text-align-start",
    explain => "list-tree",
    split_right => "columns-2",
    stop => "square",
    commit => "check",
    rollback => "undo-2",
    commit_mode => "git-commit-horizontal",
    lock => "lock",
    lock_open => "lock-open",
    // Output panel
    results => "rows-3",
    // Status
    plug => "plug",
    warning => "triangle-alert",
    error => "circle-x",
    stopped => "octagon-x",
    ok_mark => "circle-check",
    pin => "pin",
    superuser => "shield-alert",
    export => "download",
    folder => "folder-open",
    wrap => "text-wrap",
    value => "panel-right-open",
    pin_off => "pin-off",
    reopen => "rotate-ccw",
    close_others => "copy-x",
    close_right => "arrow-right-to-line",
    search => "search",
    spinner => "loader-circle",
    locate => "locate",
    sun => "sun",
    palette => "palette",
    keyboard => "keyboard",
    sql_file => "file-code",
    close => "x",
    copy => "copy",
    unplug => "unplug",
    reconnect => "refresh-cw",
    moon => "moon",
    server => "server",
    server_cog => "server-cog",
    warehouse => "warehouse",
    sqlite_file => "hard-drive",
    edit => "pencil",
    delete => "trash",
    set_null => "circle-slash",
    keep_row => "undo-2",
    arrow_right => "arrow-right",
    arrow_left => "arrow-left",
    info => "info",
    open_tab => "square-arrow-out-up-right",
    workspace => "layers",
    ok_check => "check",
    generate => "wand-sparkles",
    insert => "text-cursor-input",
    more => "ellipsis",
    copy_row => "rows-2",
    copy_column => "columns-3",
    column_name => "heading",
    sort_up => "arrow-up",
    sort_down => "arrow-down",
    filter => "funnel",
    filter_off => "funnel-x",
    panel_left => "panel-left",
    index => "hash",
    schema => "folder",
    column => "columns-2",
    // ER diagram
    network => "network",
    fit => "scan",
    minus => "minus",
    tidy => "layout-dashboard",
    index_order => "arrow-down-wide-narrow",
    move_tables => "move",
    leave_focus => "locate-off",
    function => "square-function",
    roles => "users",
}

#[cfg(test)]
mod tests {
    use gpui_kit::AssetSource as _;

    /// A name the bundle lacks draws nothing at all (seen: "wrap-text" was
    /// renamed "text-wrap" upstream and the wrap button went blank).
    #[test]
    fn every_icon_is_in_the_bundle() {
        let assets = gpui_kit::assets::AllAssets;
        for name in super::ALL_FILES {
            let path = format!("icons/{name}.svg");
            assert!(
                matches!(assets.load(&path), Ok(Some(_))),
                "{path} is not in the icon bundle"
            );
        }
    }
}
