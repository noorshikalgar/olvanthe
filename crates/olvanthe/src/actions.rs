//! Actions and their default shortcuts (PRD section 6.7).

use gpui_kit::{actions, App, KeyBinding};

actions!(
    olvanthe,
    [
        RunStatement,
        RunScript,
        PreviewAffectedRows,
        FormatSql,
        ExplainQuery,
        SplitRight,
        SaveGridEdits,
        FocusSideFind,
        CancelQuery,
        Commit,
        Rollback,
        ToggleCommitMode,
        ToggleSidePanel,
        ToggleOutputPanel,
        NewConnection,
        FocusEditor,
        ToggleTheme,
        ThemeDusk,
        ThemeLight,
        ThemeBathory,
        NewTerminal,
        NewSqlEditor,
        CloseTab,
        ReopenClosedTab,
        NextTab,
        OpenInTerminal,
        Reconnect,
        Disconnect,
        CopyConnectionUrl,
        EditConnection,
        ConfirmDanger,
        CancelDanger,
        ShowHistory,
        ShowValue,
        FilterResults,
        CopyCell,
        CopyRow,
        ExportCsv,
        ExportJson,
        ExportSql,
        ExportTsv,
        ExportNdjson,
        ExportMarkdown,
        SaveMacro,
        PickMacro,
        NewMacro,
        ShowMacros,
        OpenCommandPalette,
        PaletteUp,
        PaletteDown,
        PaletteRun,
        PaletteClose,
        StructCellNext,
        StructCellPrev,
        ConnDialogClose,
        ConnDialogSubmit,
        ToggleDetails,
        ToggleFocus,
        OpenSettings,
    ]
);

/// Runs a macro by its name (palette, a macro's own shortcut).
#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = olvanthe, no_json)]
pub struct RunMacro {
    pub name: String,
}

/// Lists a macro's steps without running them.
#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = olvanthe, no_json)]
pub struct DryRunMacro {
    pub name: String,
}

/// The editor binds Ctrl+Enter and Ctrl+. itself, so our bindings are also
/// registered in its "Input" context. Bindings added later win.
pub fn bind_keys(cx: &mut App) {
    // Keystrokes must be 'static; `m!` picks Cmd on macOS and Ctrl elsewhere.
    #[cfg(target_os = "macos")]
    macro_rules! m {
        ($k:literal) => {
            concat!("cmd-", $k)
        };
        ($a:literal, $b:literal) => {
            concat!("cmd-", $a, " cmd-", $b)
        };
    }
    #[cfg(not(target_os = "macos"))]
    macro_rules! m {
        ($k:literal) => {
            concat!("ctrl-", $k)
        };
        ($a:literal, $b:literal) => {
            concat!("ctrl-", $a, " ctrl-", $b)
        };
    }
    for ctx in [None, Some("Input")] {
        cx.bind_keys([
            KeyBinding::new(m!("enter"), RunStatement, ctx),
            KeyBinding::new(m!("shift-enter"), RunScript, ctx),
            KeyBinding::new(m!("."), CancelQuery, ctx),
            KeyBinding::new(m!("alt-enter"), Commit, ctx),
            KeyBinding::new("alt-enter", PreviewAffectedRows, ctx),
            KeyBinding::new("shift-alt-f", FormatSql, ctx),
            KeyBinding::new(m!("e"), ExplainQuery, ctx),
            KeyBinding::new(m!("\\"), SplitRight, ctx),
            KeyBinding::new(m!("s"), SaveGridEdits, ctx),
            KeyBinding::new(m!("alt-backspace"), Rollback, ctx),
            KeyBinding::new(m!("alt-a"), ToggleCommitMode, ctx),
            KeyBinding::new(m!("b"), ToggleSidePanel, ctx),
            KeyBinding::new(m!("j"), ToggleOutputPanel, ctx),
            KeyBinding::new(m!("i"), ToggleDetails, ctx),
            KeyBinding::new(m!("k", "z"), ToggleFocus, ctx),
            KeyBinding::new(m!("n"), NewConnection, ctx),
            KeyBinding::new(m!("1"), FocusEditor, ctx),
            KeyBinding::new(m!("k", "t"), ToggleTheme, ctx),
            KeyBinding::new(m!(","), OpenSettings, ctx),
            KeyBinding::new(m!("shift-`"), NewTerminal, ctx),
            KeyBinding::new(m!("t"), NewSqlEditor, ctx),
            KeyBinding::new(m!("w"), CloseTab, ctx),
            KeyBinding::new(m!("shift-w"), CloseTab, ctx),
            KeyBinding::new(m!("alt-t"), ReopenClosedTab, ctx),
            KeyBinding::new("ctrl-tab", NextTab, ctx),
            KeyBinding::new(m!("shift-t"), OpenInTerminal, ctx),
            KeyBinding::new(m!("r"), Reconnect, ctx),
            KeyBinding::new(m!("shift-d"), Disconnect, ctx),
            KeyBinding::new(m!("alt-c"), CopyConnectionUrl, ctx),
            KeyBinding::new(m!("shift-p"), OpenCommandPalette, ctx),
            KeyBinding::new("f1", OpenCommandPalette, ctx),
            KeyBinding::new(m!("shift-h"), ShowHistory, ctx),
            KeyBinding::new(m!("shift-r"), PickMacro, ctx),
        ]);
    }

    // The results grid: copy what is selected.
    {
        let ctx = Some("DataTable");
        cx.bind_keys([
            KeyBinding::new(m!("c"), CopyCell, ctx),
            KeyBinding::new(m!("shift-c"), CopyRow, ctx),
            KeyBinding::new(m!("f"), FilterResults, ctx),
        ]);
    }

    // "/" jumps to the side's find field, but never while typing: not in a
    // text field or editor, not in a terminal.
    cx.bind_keys([KeyBinding::new(
        "/",
        FocusSideFind,
        Some("Workspace && !Input && !Terminal && !Diagram"),
    )]);

    // A macro tab: Ctrl+S saves the file.
    cx.bind_keys([
        KeyBinding::new(m!("s"), SaveMacro, Some("MacroView")),
        KeyBinding::new(m!("s"), SaveMacro, Some("MacroView > Input")),
    ]);

    // The danger guard: Enter and Esc, also while typing the name (the
    // name field's own Enter binding is deeper, so ours names it too).
    cx.bind_keys([
        // Suggestions on demand, also where typing does not open them.
        KeyBinding::new(
            "ctrl-space",
            gpui_kit::component::input::ShowCompletions,
            Some("Input"),
        ),
        KeyBinding::new("enter", ConfirmDanger, Some("DangerGuard")),
        KeyBinding::new("escape", CancelDanger, Some("DangerGuard")),
        KeyBinding::new("alt-enter", PreviewAffectedRows, Some("DangerGuard")),
        KeyBinding::new(
            "alt-enter",
            PreviewAffectedRows,
            Some("DangerGuard > Input"),
        ),
        KeyBinding::new("enter", ConfirmDanger, Some("DangerGuard > Input")),
        KeyBinding::new("escape", CancelDanger, Some("DangerGuard > Input")),
    ]);

    // The command palette: arrows pick, Enter runs, Esc closes; also while
    // typing in its search field (whose own bindings are deeper).
    for ctx in [
        "CommandPalette",
        "CommandPalette > Input",
        "Switcher",
        "Switcher > Input",
        "CellEditor",
        "CellEditor > Input",
    ] {
        cx.bind_keys([
            KeyBinding::new("up", PaletteUp, Some(ctx)),
            KeyBinding::new("down", PaletteDown, Some(ctx)),
            KeyBinding::new("enter", PaletteRun, Some(ctx)),
            KeyBinding::new("escape", PaletteClose, Some(ctx)),
        ]);
    }

    // The connection dialog: Esc closes, Enter saves and connects, also
    // from inside its fields.
    cx.bind_keys([
        KeyBinding::new("escape", PaletteClose, Some("SchemaFilter > Input")),
        KeyBinding::new("escape", PaletteClose, Some("Peek")),
        // A Details cell being changed: Esc cancels, Tab walks on.
        KeyBinding::new("escape", PaletteClose, Some("StructCell > Input")),
        KeyBinding::new("tab", StructCellNext, Some("StructCell > Input")),
        KeyBinding::new("shift-tab", StructCellPrev, Some("StructCell > Input")),
    ]);

    for ctx in [
        "ConnectionDialog",
        "ConnectionDialog > Input",
        "TunnelDialog",
        "TunnelDialog > Input",
        "ConfirmDialog",
        "WorkspaceDialog",
        "WorkspaceDialog > Input",
        "SettingsDialog",
    ] {
        cx.bind_keys([
            KeyBinding::new("enter", ConnDialogSubmit, Some(ctx)),
            KeyBinding::new("escape", ConnDialogClose, Some(ctx)),
        ]);
    }

    // Inside a terminal these Ctrl keys belong to the shell (bash and zsh use
    // Ctrl+W, Ctrl+B, Ctrl+N, Ctrl+K…), so the app's bindings step aside.
    // On macOS the app uses Cmd, which shells never see, so nothing clashes.
    #[cfg(not(target_os = "macos"))]
    cx.bind_keys([
        KeyBinding::new("ctrl-enter", gpui_kit::NoAction, Some("Terminal")),
        KeyBinding::new("ctrl-.", gpui_kit::NoAction, Some("Terminal")),
        KeyBinding::new("ctrl-b", gpui_kit::NoAction, Some("Terminal")),
        KeyBinding::new("ctrl-j", gpui_kit::NoAction, Some("Terminal")),
        KeyBinding::new("ctrl-n", gpui_kit::NoAction, Some("Terminal")),
        KeyBinding::new("ctrl-w", gpui_kit::NoAction, Some("Terminal")),
        KeyBinding::new("ctrl-r", gpui_kit::NoAction, Some("Terminal")),
        KeyBinding::new("ctrl-k ctrl-t", gpui_kit::NoAction, Some("Terminal")),
    ]);
}

/// "Ctrl" on Windows and Linux, "Cmd" on macOS, for shortcut hints.
pub fn mod_key() -> &'static str {
    if cfg!(target_os = "macos") {
        "Cmd"
    } else {
        "Ctrl"
    }
}
