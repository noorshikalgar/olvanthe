//! Headless UI tests: a real Workspace in a test window, driven by key
//! presses, against a temporary SQLite database.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{Entity, TestAppContext, VisualTestContext};
use olv_core::{CommitMode, ConnectionConfig, ConnectionStore, Environment, MemorySecrets};

// Explicit imports: a glob from the parent would bring GPUI's `test` macro
// into scope and shadow the built-in `#[test]` that `#[gpui::test]` emits.
use super::{run_target, ConnState, ConnTest, Level, RunState, RunTarget, Workspace};

struct Fixture {
    ws: Entity<Workspace>,
    cx: VisualTestContext,
    db: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

fn setup(cx: &mut TestAppContext, env: Environment) -> Fixture {
    crate::runtime::init();
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::bind_keys(cx);
        super::install_tooltip_timing(cx);
    });

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("t.sqlite");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "create table items (id integer primary key, name text);
         insert into items (name) values ('a'), ('b'), ('c');",
    )
    .unwrap();
    drop(conn);

    let mut store = ConnectionStore::load(dir.path().join("connections.toml")).unwrap();
    let mut c = ConnectionConfig::sqlite("test-db", db.to_string_lossy());
    c.environment = env;
    c.read_only = Some(false);
    store.upsert(c).unwrap();

    let (ws, vcx) = cx.add_window_view(|window, cx| {
        Workspace::with_store(store, Arc::new(MemorySecrets::default()), window, cx)
    });
    let mut f = Fixture {
        ws,
        cx: vcx.clone(),
        db,
        _dir: dir,
    };
    wait(&mut f, "connected", |w| {
        matches!(w.doc.conn, ConnState::Connected { .. })
    });
    f
}

/// Runs the UI until `done` holds, letting the Tokio runtime work in between.
fn wait(f: &mut Fixture, what: &str, done: impl Fn(&Workspace) -> bool) {
    // Real time, not a count: with every test running at once a worker
    // thread can take a while to get the CPU.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        // The UI checks Tokio's results on a timer, and test timers run on a
        // fake clock: move it one tick, then let the UI catch up.
        f.cx.executor().advance_clock(crate::io::TICK);
        f.cx.run_until_parked();
        if f.ws.read_with(&f.cx, |w, _| done(w)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for: {what}");
}

fn set_sql(f: &mut Fixture, sql: &str) {
    let editor = f.ws.read_with(&f.cx, |w, _| w.doc.editor.clone());
    f.cx.update(|window, cx| {
        editor.update(cx, |e, cx| e.set_value(sql.to_owned(), window, cx));
    });
    // Ctrl+1 focuses the editor, so the keys below go through its "Input" context.
    f.cx.simulate_keystrokes("ctrl-1");
}

fn finished(w: &Workspace) -> bool {
    matches!(w.doc.run, RunState::Done(_) | RunState::Failed(_))
}

fn rows(f: &Fixture) -> usize {
    f.ws.read_with(&f.cx, |w, cx| {
        w.doc.table.read(cx).delegate().result.rows.len()
    })
}

fn count_items(f: &Fixture) -> i64 {
    let conn = rusqlite::Connection::open(&f.db).unwrap();
    conn.query_row("select count(*) from items", [], |r| r.get(0))
        .unwrap()
}

#[gpui::test]
fn ctrl_enter_runs_the_statement_in_the_editor(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    set_sql(&mut f, "select * from items order by id");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "query finished", finished);
    assert_eq!(rows(&f), 3);
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.doc.log.len(), 1);
        assert!(w.doc.log[0].ok);
    });
}

#[gpui::test]
fn ctrl_shift_enter_runs_the_whole_script(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    set_sql(
        &mut f,
        "insert into items (name) values ('d');\nselect * from items;",
    );
    f.cx.simulate_keystrokes("ctrl-shift-enter");
    wait(&mut f, "script finished", |w| {
        w.doc.log.len() == 2 && finished(w)
    });
    assert_eq!(rows(&f), 4);
    assert_eq!(count_items(&f), 4);
}

#[gpui::test]
fn errors_go_to_messages(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    set_sql(&mut f, "select * from missing_table");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "query failed", |w| {
        matches!(w.doc.run, RunState::Failed(_))
    });
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w
            .doc
            .messages
            .iter()
            .any(|m| m.level == Level::Error && m.text.contains("missing_table")));
    });
}

#[gpui::test]
fn danger_guard_stops_delete_without_where(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    set_sql(&mut f, "delete from items");
    f.cx.simulate_keystrokes("ctrl-enter");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        let p = w
            .doc
            .pending
            .as_ref()
            .expect("danger guard should be showing");
        assert!(p.message.contains("DELETE without WHERE"));
        assert!(p.confirm.is_none(), "Local needs a click, not a typed name");
    });
    assert_eq!(count_items(&f), 3, "nothing may run before confirming");
}

#[gpui::test]
fn prod_danger_guard_asks_for_the_name(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Prod);
    set_sql(&mut f, "delete from items");
    f.cx.simulate_keystrokes("ctrl-enter");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w
            .doc
            .pending
            .as_ref()
            .and_then(|p| p.confirm.as_ref())
            .is_some());
    });
    assert_eq!(count_items(&f), 3);
}

#[gpui::test]
fn manual_commit_and_rollback_shortcuts(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    f.cx.simulate_keystrokes("ctrl-alt-a"); // switch to manual commit
    assert!(f
        .ws
        .read_with(&f.cx, |w, _| w.doc.commit_mode == CommitMode::Manual));

    set_sql(&mut f, "insert into items (name) values ('x')");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "insert finished", |w| finished(w) && w.doc.tx_open);
    f.cx.simulate_keystrokes("ctrl-alt-backspace");
    wait(&mut f, "rolled back", |w| !w.doc.tx_open);
    assert_eq!(count_items(&f), 3);

    set_sql(&mut f, "insert into items (name) values ('y')");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "insert finished", |w| {
        w.doc.tx_open && w.doc.log.len() == 2
    });
    f.cx.simulate_keystrokes("ctrl-alt-enter");
    wait(&mut f, "committed", |w| !w.doc.tx_open);
    assert_eq!(count_items(&f), 4);
}

#[gpui::test]
fn panel_toggles(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    f.cx.simulate_keystrokes("ctrl-1 ctrl-j ctrl-b");
    f.ws.read_with(&f.cx, |w, _| {
        assert!(!w.show_output);
        assert!(!w.show_side);
    });
}

#[gpui::test]
fn theme_toggle_switches_and_saves(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let start = crate::colors::current();
    f.cx.simulate_keystrokes("ctrl-k ctrl-t");
    let second = crate::colors::current();
    assert_eq!(second, crate::colors::next(start));
    let path = f.ws.read_with(&f.cx, |w, _| w.settings_path.clone());
    assert_eq!(olv_core::Settings::load(&path).unwrap().theme, second);
    // Cycle through the rest and back to where it started.
    f.cx.simulate_keystrokes("ctrl-k ctrl-t ctrl-k ctrl-t");
    assert_eq!(crate::colors::current(), start);
}

/// The quiet frame: the sidebar sits on the window, the work area is the
/// one panel, and the sidebar starts at the mockup's 260 px, wide enough
/// for the find field's whole hint.
#[gpui::test]
fn the_frame_is_islands_with_a_slim_sidebar(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    assert!(on_screen(&mut f, "side-frame"));
    assert!(on_screen(&mut f, "work-sheet"));
    assert_eq!(
        f.ws.read_with(&f.cx, |w, _| w.layout),
        olv_core::LayoutStyle::Islands
    );
    let side = f.cx.debug_bounds("side-frame").unwrap();
    assert!(
        side.size.width <= gpui_kit::px(260.),
        "sidebar: {:?}",
        side.size.width
    );
    // A second tab draws an inactive pill next to the active one.
    f.cx.simulate_keystrokes("ctrl-t");
    assert!(on_screen(&mut f, "tab-0") && on_screen(&mut f, "tab-1"));

    click(&mut f, "conn-picker");
    let list = f.cx.debug_bounds("switcher").expect("list open");
    assert!(
        list.size.width >= gpui_kit::px(340.),
        "{:?}",
        list.size.width
    );
}

/// Many tabs scroll inside the tab row; they never push the sheet (and the
/// Run button) past the window's right edge.
#[gpui::test]
fn many_tabs_keep_the_sheet_inside_the_window(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let window = f.cx.update(|w, _| w.viewport_size());
    for _ in 0..20 {
        f.cx.simulate_keystrokes("ctrl-t");
    }
    let inside = |f: &mut Fixture, width: gpui::Pixels| {
        f.cx.run_until_parked();
        for sel in ["work-sheet", "run", "run-script", "commit-mode"] {
            let b =
                f.cx.debug_bounds(sel)
                    .unwrap_or_else(|| panic!("{sel} is not on screen"));
            assert!(
                b.right() <= width,
                "{sel} ends at {:?}, past the window ({width:?})",
                b.right()
            );
        }
    };
    inside(&mut f, window.width);
    // The newest tab is the active one: scrolled fully into view, left of
    // the count button that lists all of them.
    f.cx.run_until_parked();
    let active = f.ws.read_with(&f.cx, |w, _| w.active_tab);
    assert_eq!(active, 20);
    let tab = f.cx.debug_bounds("tab-20").expect("active tab drawn");
    let all = f.cx.debug_bounds("all-tabs").expect("count button");
    assert!(
        tab.right() <= all.left(),
        "active tab {tab:?} hides under {all:?}"
    );
    // Going back to the first tab scrolls it into view too.
    click(&mut f, "all-tabs");
    f.cx.simulate_keystrokes("down enter");
    f.cx.run_until_parked();
    let first = f.cx.debug_bounds("tab-0").unwrap();
    let side = f.cx.debug_bounds("side-frame").unwrap();
    assert!(
        first.left() >= side.right(),
        "first tab {first:?} under the sidebar"
    );
    // A small window: the toolbar wraps, nothing is cut off.
    f.cx.simulate_resize(gpui::size(gpui::px(900.), gpui::px(640.)));
    inside(&mut f, gpui::px(900.));
}

/// Bug report 2026-12-15: after adding an SSH host, Ctrl+T opened a SQL
/// editor "on" the SSH host. SQL tabs only ever take database connections.
#[gpui::test]
fn ssh_hosts_never_become_a_sql_tabs_connection(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let db = f.ws.read_with(&f.cx, |w, _| w.doc.active.or(w.doc.want));
    assert!(db.is_some(), "the fixture's tab is on the local database");
    let ssh = ConnectionConfig::ssh("root@lab", "192.0.2.1", "root");
    let ssh_id = ssh.id;
    f.ws.update(&mut f.cx, |w, _| w.store.upsert(ssh).unwrap());

    // Saving the host used to point the front SQL tab at it.
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.connect(ssh_id, window, cx)));
    f.cx.run_until_parked();
    assert_eq!(f.ws.read_with(&f.cx, |w, _| w.doc.active), db);

    // A new editor takes the database, never the host.
    f.cx.simulate_keystrokes("ctrl-t");
    f.cx.run_until_parked();
    assert_eq!(
        f.ws.read_with(&f.cx, |w, _| w.doc.active.or(w.doc.want)),
        db
    );

    // Even when an old session left the host on the front tab.
    f.ws.update(&mut f.cx, |w, _| {
        w.doc.active = None;
        w.doc.want = Some(ssh_id);
    });
    f.cx.simulate_keystrokes("ctrl-t");
    f.cx.run_until_parked();
    assert_eq!(
        f.ws.read_with(&f.cx, |w, _| w.doc.active.or(w.doc.want)),
        None
    );
}

/// The rail opens each page; clicking the open one hides the sidebar.
#[gpui::test]
fn rail_pages_open_and_toggle(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    for (rail, inside) in [
        ("act-terminal", "term-local"),
        ("act-tunnels", "tunnel-add"),
    ] {
        click(&mut f, rail);
        assert!(on_screen(&mut f, inside), "{rail} shows {inside}");
        click(&mut f, rail);
        assert!(!on_screen(&mut f, inside), "{rail} again hides it");
        assert!(!f.ws.read_with(&f.cx, |w, _| w.show_side));
    }
}

/// Settings is a dialog, like New connection: the gear, the palette and
/// Ctrl+, open it; a theme applies at once and is saved; Esc closes it and
/// the sidebar never changes.
#[gpui::test]
fn settings_open_as_a_dialog(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let side_before = f.ws.read_with(&f.cx, |w, _| (w.show_side, w.side_view));
    click(&mut f, "act-settings");
    assert!(on_screen(&mut f, "settings-dialog"));
    assert_eq!(
        f.ws.read_with(&f.cx, |w, _| (w.show_side, w.side_view)),
        side_before,
        "the sidebar stays as it was"
    );

    // Appearance first: the three studio themes. (The theme is one value for
    // the whole process and other tests cycle it, so this clicks the current
    // one: it must still be saved. Switching is tested with Ctrl+K Ctrl+T.)
    for t in [
        "set-theme-Dusk",
        "set-theme-Light",
        "set-theme-Black Metal (Bathory)",
    ] {
        assert!(on_screen(&mut f, t), "{t}");
    }
    let now = crate::colors::current();
    let sel: &'static str =
        Box::leak(format!("set-theme-{}", crate::colors::name(now)).into_boxed_str());
    click(&mut f, sel);
    let path = f.ws.read_with(&f.cx, |w, _| w.settings_path.clone());
    assert_eq!(olv_core::Settings::load(&path).unwrap().theme, now);

    // The sections on the left switch the body.
    click(&mut f, "settings-nav-data");
    assert!(on_screen(&mut f, "open-data-dir"));
    assert!(!on_screen(&mut f, "set-theme-Dusk"));

    // Esc closes it.
    f.cx.simulate_keystrokes("escape");
    f.cx.run_until_parked();
    assert!(!on_screen(&mut f, "settings-dialog"));

    // Ctrl+, opens it again.
    f.cx.simulate_keystrokes("ctrl-,");
    f.cx.run_until_parked();
    assert!(on_screen(&mut f, "settings-dialog"));
    click(&mut f, "settings-close");
    assert!(!on_screen(&mut f, "settings-dialog"));
}

/// Terminal page: a local shell starts from it and is listed as open;
/// clicking the row goes back to it from another tab.
#[gpui::test]
fn terminal_page_starts_and_lists_sessions(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    click(&mut f, "act-terminal");
    let before = f.ws.read_with(&f.cx, |w, _| w.tabs.len());
    click(&mut f, "term-local");
    let (tabs, active) = f.ws.read_with(&f.cx, |w, _| (w.tabs.len(), w.active_tab));
    assert_eq!(tabs, before + 1);
    assert!(on_screen(&mut f, "term-open-1"), "the new shell is listed");
    click(&mut f, "tab-0");
    click(&mut f, "term-open-1");
    assert_eq!(f.ws.read_with(&f.cx, |w, _| w.active_tab), active);
}

fn set_input(
    f: &mut Fixture,
    pick: impl Fn(&super::pages::TunnelForm) -> Entity<gpui_kit::component::input::InputState>,
    text: &str,
) {
    let input =
        f.ws.read_with(&f.cx, |w, _| pick(w.tunnel_form.as_ref().unwrap()));
    f.cx.update(|window, cx| input.update(cx, |s, cx| s.set_value(text.to_owned(), window, cx)));
    f.cx.run_until_parked();
}

/// Tunnels: add one through the form (mistakes are explained, not saved),
/// see it listed as stopped, edit it, and delete it. Starting one whose SSH
/// host is gone says so instead of hanging.
#[gpui::test]
fn tunnels_page_adds_edits_and_explains_failures(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let host = ConnectionConfig::ssh("bastion", "192.0.2.1", "ops");
    let host_id = host.id;
    f.ws.update(&mut f.cx, |w, _| w.store.upsert(host).unwrap());

    click(&mut f, "act-tunnels");
    click(&mut f, "tunnel-add");
    // A dialog like New connection, not a form squeezed into the sidebar.
    assert!(on_screen(&mut f, "tunnel-dialog"));
    // The only SSH host is picked already; no port yet: explained, not saved.
    set_input(&mut f, |t| t.name.clone(), "prod db");
    set_input(&mut f, |t| t.remote_host.clone(), "db.internal");
    click(&mut f, "tunnel-save");
    let err = f.ws.read_with(&f.cx, |w, _| {
        w.tunnel_form.as_ref().and_then(|t| t.error.clone())
    });
    assert!(err.unwrap().contains("port"));
    assert!(f.ws.read_with(&f.cx, |w, _| w.store.tunnels().is_empty()));

    set_input(&mut f, |t| t.remote_port.clone(), "5432");
    set_input(&mut f, |t| t.local_port.clone(), "15432");
    click(&mut f, "tunnel-save");
    assert!(!on_screen(&mut f, "tunnel-dialog"));
    let saved = f.ws.read_with(&f.cx, |w, _| w.store.tunnels().to_vec());
    assert_eq!(saved.len(), 1);
    assert_eq!(
        (saved[0].via, saved[0].local_port, saved[0].remote()),
        (host_id, 15432, "db.internal:5432".into())
    );
    assert!(on_screen(&mut f, "tunnel-prod db"));

    // Edit: the form comes back filled; a new port is saved on the same tunnel.
    let id = saved[0].id;
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.open_tunnel_form(Some(id), window, cx)));
    f.cx.run_until_parked();
    let port = f.ws.read_with(&f.cx, |w, cx| {
        w.tunnel_form
            .as_ref()
            .unwrap()
            .remote_port
            .read(cx)
            .value()
            .to_string()
    });
    assert_eq!(port, "5432");
    set_input(&mut f, |t| t.remote_port.clone(), "6432");
    // Enter saves, as in every dialog.
    f.cx.simulate_keystrokes("enter");
    f.cx.run_until_parked();
    assert!(!on_screen(&mut f, "tunnel-dialog"));
    let saved = f.ws.read_with(&f.cx, |w, _| w.store.tunnels().to_vec());
    assert_eq!(
        (saved.len(), saved[0].id, saved[0].remote_port),
        (1, id, 6432)
    );

    // The host is deleted: starting explains why it cannot.
    f.ws.update(&mut f.cx, |w, _| w.store.remove(host_id).unwrap());
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.start_tunnel(id, window, cx)));
    f.cx.run_until_parked();
    let failed = f.ws.read_with(&f.cx, |w, _| match w.tunnel_runs.get(&id) {
        Some(super::pages::TunnelRun::Failed(e)) => e.clone(),
        _ => String::new(),
    });
    assert!(failed.contains("SSH host was deleted"), "{failed}");

    // Esc closes the dialog without saving.
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.open_tunnel_form(None, window, cx)));
    f.cx.simulate_keystrokes("escape");
    assert!(!on_screen(&mut f, "tunnel-dialog"));

    // Delete asks first.
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.ask_delete_tunnel(id, window, cx)));
    assert!(on_screen(&mut f, "confirm-dialog"));
    click(&mut f, "confirm-yes");
    assert!(f.ws.read_with(&f.cx, |w, _| w.store.tunnels().is_empty()));
    assert!(!on_screen(&mut f, "tunnel-prod db"));
}

/// The command field in the top bar opens the command palette.
#[gpui::test]
fn command_field_opens_the_palette(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    click(&mut f, "command-field");
    assert!(f.ws.read_with(&f.cx, |w, _| w.palette.is_some()));
}

// ---- terminal tabs ----------------------------------------------------------

fn open_cmd(f: &mut Fixture) -> gpui_kit::Entity<crate::terminal_view::TerminalView> {
    let opts = if cfg!(windows) {
        olv_term::SpawnOptions::new("cmd.exe", vec!["/Q".into(), "/K".into()])
    } else {
        olv_term::SpawnOptions::new("/bin/sh", vec![])
    };
    let ws = f.ws.clone();
    f.cx.update(|window, cx| {
        ws.update(cx, |w, cx| w.open_terminal("cmd".into(), opts, window, cx));
    });
    f.ws.read_with(&f.cx, |w, _| match w.tabs.last() {
        Some(super::MainTab::Terminal(t)) => t.clone(),
        _ => panic!("terminal tab missing"),
    })
}

fn terminal_text(f: &Fixture, t: &gpui_kit::Entity<crate::terminal_view::TerminalView>) -> String {
    t.read_with(&f.cx, |t, _| t.snapshot().text())
}

#[gpui::test]
fn new_terminal_shortcut_opens_a_tab(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    f.cx.simulate_keystrokes("ctrl-shift-`");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.tabs.len(), 2);
        assert_eq!(w.active_tab, 1);
    });
}

#[gpui::test]
fn typing_in_a_terminal_reaches_the_shell(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let t = open_cmd(&mut f);
    f.cx.simulate_keystrokes("e c h o space u i - o k enter");
    let t2 = t.clone();
    for _ in 0..600 {
        f.cx.executor().advance_clock(crate::io::TICK);
        f.cx.run_until_parked();
        if terminal_text(&f, &t2).matches("ui-ok").count() >= 2 {
            break; // the echoed command line and its output
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let text = terminal_text(&f, &t);
    assert!(text.matches("ui-ok").count() >= 2, "screen was:\n{text}");
}

#[gpui::test]
fn shell_keys_do_not_trigger_app_shortcuts(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let _t = open_cmd(&mut f);
    f.cx.simulate_keystrokes("ctrl-b ctrl-j");
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w.show_side, "Ctrl+B belongs to the shell inside a terminal");
        assert!(
            w.show_output,
            "Ctrl+J belongs to the shell inside a terminal"
        );
    });
}

#[gpui::test]
fn close_terminal_tab(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let _t = open_cmd(&mut f);
    f.cx.simulate_keystrokes("ctrl-shift-w");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.tabs.len(), 1);
        assert_eq!(w.active_tab, 0);
    });
}

// ---- connection actions -----------------------------------------------------

#[gpui::test]
fn disconnect_and_reconnect_shortcuts(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    f.cx.simulate_keystrokes("ctrl-shift-d");
    assert!(f
        .ws
        .read_with(&f.cx, |w, _| matches!(w.doc.conn, ConnState::Disconnected)));
    f.cx.simulate_keystrokes("ctrl-r");
    wait(&mut f, "reconnected", |w| {
        matches!(w.doc.conn, ConnState::Connected { .. })
    });
}

#[gpui::test]
fn copy_connection_url_shortcut(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    f.cx.simulate_keystrokes("ctrl-alt-c");
    let copied =
        f.cx.read_from_clipboard()
            .and_then(|c| c.text())
            .unwrap_or_default();
    assert!(copied.starts_with("sqlite:///"), "clipboard had {copied:?}");
    assert!(copied.ends_with("t.sqlite"));
}

#[gpui::test]
fn open_in_terminal_runs_the_cli_or_explains(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    f.cx.simulate_keystrokes("ctrl-shift-t");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        if crate::cli::find_on_path("sqlite3").is_some() {
            assert_eq!(
                w.tabs.len(),
                2,
                "sqlite3 is installed, so a tab should open"
            );
        } else {
            assert_eq!(w.tabs.len(), 1);
            assert!(w
                .doc
                .messages
                .iter()
                .any(|m| m.text.contains("sqlite3 is not installed")));
        }
    });
}

// ---- default schema / database (PostgreSQL needs OLV_TEST_PG) -------------

/// SQLite has no schemas to pick: no picker.
#[gpui::test]
fn sqlite_has_no_schema_picker(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    assert!(!on_screen(&mut f, "namespace-picker"));
}

/// Pick a schema in the toolbar, then a name without one finds its table.
/// Reconnecting keeps the pick.
#[gpui::test]
fn the_schema_picker_sets_where_names_resolve(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    if connect_lab_pg(&mut f).is_none() {
        return;
    }
    assert!(on_screen(&mut f, "namespace-picker"));
    schema_pick_journey(&mut f);
}

/// Adds the OLV_TEST_PG database as a connection and connects the tab.
/// `None` (and a note) when the variable is not set.
fn connect_lab_pg(f: &mut Fixture) -> Option<uuid::Uuid> {
    let Ok(url) = std::env::var("OLV_TEST_PG") else {
        eprintln!("OLV_TEST_PG not set; skipping");
        return None;
    };
    let rest = url.strip_prefix("postgres://").unwrap();
    let (auth, hostpart) = rest.split_once('@').unwrap();
    let (user, pass) = auth
        .split_once(':')
        .map_or((auth, None), |(u, p)| (u, Some(p)));
    let (hostport, db) = hostpart.split_once('/').unwrap_or((hostpart, "postgres"));
    let (host, port) = hostport.split_once(':').unwrap_or((hostport, "5432"));

    let mut cfg = ConnectionConfig::new("lab pg", olv_core::Engine::Postgres);
    cfg.host = Some(host.into());
    cfg.port = port.parse().ok();
    cfg.user = Some(user.into());
    cfg.database = Some(db.into());
    cfg.read_only = Some(false);
    let id = cfg.id;
    let secrets = Arc::new(MemorySecrets::default());
    if let Some(pass) = pass {
        olv_core::SecretStore::set(&*secrets, id, pass).unwrap();
    }
    f.ws.update(&mut f.cx, |w, _| {
        w.store.upsert(cfg).unwrap();
        w.secrets = secrets;
    });
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.connect(id, window, cx)));
    wait(f, "lab connected", |w| {
        w.doc.active == Some(id) && matches!(w.doc.conn, ConnState::Connected { .. })
    });
    Some(id)
}

/// Connects to the local Docker SQL Server named by `OLV_TEST_MSSQL`
/// (`mssql://sa:…@127.0.0.1:51433/master`).
fn connect_lab_mssql(f: &mut Fixture) -> Option<uuid::Uuid> {
    let Ok(url) = std::env::var("OLV_TEST_MSSQL") else {
        eprintln!("OLV_TEST_MSSQL not set; skipping");
        return None;
    };
    let rest = url.strip_prefix("mssql://").unwrap();
    let (auth, hostpart) = rest.rsplit_once('@').unwrap();
    let (user, pass) = auth.split_once(':').unwrap();
    let (hostport, db) = hostpart.split_once('/').unwrap_or((hostpart, "master"));
    let (host, port) = hostport.split_once(':').unwrap_or((hostport, "1433"));
    let mut cfg = ConnectionConfig::new("lab mssql", olv_core::Engine::SqlServer);
    cfg.host = Some(host.into());
    cfg.port = port.parse().ok();
    cfg.user = Some(user.into());
    cfg.database = Some(db.into());
    cfg.read_only = Some(false);
    let id = cfg.id;
    let secrets = Arc::new(MemorySecrets::default());
    olv_core::SecretStore::set(&*secrets, id, pass).unwrap();
    f.ws.update(&mut f.cx, |w, _| {
        w.store.upsert(cfg).unwrap();
        w.secrets = secrets;
    });
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.connect(id, window, cx)));
    wait(f, "sql server connected", |w| {
        w.doc.active == Some(id) && matches!(w.doc.conn, ConnState::Connected { .. })
    });
    Some(id)
}

/// Connects to the local Docker ClickHouse named by `OLV_TEST_CH`
/// (`clickhouse://olv:…@127.0.0.1:58123/default`).
fn connect_lab_ch(f: &mut Fixture, env: Environment) -> Option<uuid::Uuid> {
    let Ok(url) = std::env::var("OLV_TEST_CH") else {
        eprintln!("OLV_TEST_CH not set; skipping");
        return None;
    };
    let rest = url.strip_prefix("clickhouse://").unwrap();
    let (auth, hostpart) = rest.rsplit_once('@').unwrap();
    let (user, pass) = auth.split_once(':').unwrap();
    let (hostport, db) = hostpart.split_once('/').unwrap_or((hostpart, "default"));
    let (host, port) = hostport.split_once(':').unwrap();
    let mut cfg = ConnectionConfig::new("lab ch", olv_core::Engine::ClickHouse);
    cfg.host = Some(host.into());
    cfg.port = port.parse().ok();
    cfg.user = Some(user.into());
    cfg.database = Some(db.into());
    cfg.environment = env;
    let id = cfg.id;
    let secrets = Arc::new(MemorySecrets::default());
    olv_core::SecretStore::set(&*secrets, id, pass).unwrap();
    f.ws.update(&mut f.cx, |w, _| {
        w.store.upsert(cfg).unwrap();
        w.secrets = secrets;
    });
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.connect(id, window, cx)));
    wait(f, "clickhouse connected", |w| {
        w.doc.active == Some(id) && matches!(w.doc.conn, ConnState::Connected { .. })
    });
    Some(id)
}

/// ClickHouse in the app (D3): a script with SET keeps its session state; a
/// preview says LIMIT; commit mode stays Auto (no transactions) and says
/// why; Cancel stops a long count and the next query answers for itself.
#[gpui::test]
fn clickhouse_scripts_previews_and_cancel(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    if connect_lab_ch(&mut f, Environment::Local).is_none() {
        return;
    }
    set_sql(
        &mut f,
        "drop table if exists olv_journey;\ncreate table olv_journey (id UInt32, name String) engine = MergeTree order by id;\ninsert into olv_journey values (1, 'a\u{e4}'), (2, 'b');\nset max_threads = 2;\nselect getSetting('max_threads'), count() from olv_journey;",
    );
    f.cx.simulate_keystrokes("ctrl-shift-enter");
    // The DROP pauses behind the risk banner first.
    f.cx.run_until_parked();
    f.cx.simulate_keystrokes("enter");
    wait(&mut f, "script ran", |w| {
        w.doc
            .messages
            .iter()
            .any(|m| m.text.starts_with("Ran 5 statements"))
    });
    f.ws.read_with(&f.cx, |w, cx| {
        let r = &w.doc.table.read(cx).delegate().result.rows;
        assert_eq!(
            r[0][0].to_string(),
            "2",
            "SET lasted for the next statement"
        );
        assert_eq!(r[0][1].to_string(), "2");
    });

    // No transactions: Auto stays Auto, with the reason.
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.doc.commit_mode, CommitMode::Auto)
    });
    f.cx.simulate_keystrokes("ctrl-alt-a");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.doc.commit_mode, CommitMode::Auto);
        assert!(w
            .doc
            .messages
            .iter()
            .any(|m| m.text.starts_with("ClickHouse has no transactions")));
    });

    let t = olv_drivers::TableRef {
        schema: None,
        name: "olv_journey".into(),
        kind: olv_drivers::TableKind::Table,
    };
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.preview_table(&t, window, cx)));
    wait(&mut f, "preview ran", finished);
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(
            w.doc.result_sql.as_deref(),
            Some("select * from olv_journey limit 100")
        );
        let r = &w.doc.table.read(cx).delegate().result.rows;
        assert_eq!(r.len(), 2);
        assert_eq!(r[0][1].to_string(), "a\u{e4}");
    });

    set_sql(&mut f, "select count() from numbers(100000000000)");
    click(&mut f, "run");
    wait(&mut f, "running", |w| {
        matches!(w.doc.run, RunState::Running { .. })
    });
    click(&mut f, "cancel");
    wait(&mut f, "stopped", finished);
    set_sql(&mut f, "select 4243");
    click(&mut f, "run");
    wait(&mut f, "ran after cancel", finished);
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(
            w.doc.table.read(cx).delegate().result.rows[0][0].to_string(),
            "4243"
        );
    });
    set_sql(&mut f, "drop table olv_journey");
    f.cx.simulate_keystrokes("ctrl-enter");
    f.cx.run_until_parked();
    f.cx.simulate_keystrokes("enter");
    wait(&mut f, "dropped", finished);
}

/// A prod ClickHouse connection reads, and refuses anything that is not a
/// plain read before sending it (`SYSTEM` too). Behind that the session runs
/// with `readonly=2`, so the server would refuse as well (driver test
/// `prod_refuses_writes_on_the_server`).
#[gpui::test]
fn prod_clickhouse_reads_and_refuses_writes(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    if connect_lab_ch(&mut f, Environment::Prod).is_none() {
        return;
    }
    set_sql(&mut f, "select 41 + 1");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "read ran", finished);
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(
            w.doc.table.read(cx).delegate().result.rows[0][0].to_string(),
            "42"
        );
    });
    for sql in [
        "create table olv_prod_try (a UInt8) engine = Memory",
        "system flush logs",
    ] {
        set_sql(&mut f, sql);
        f.cx.simulate_keystrokes("ctrl-enter");
        f.cx.run_until_parked();
        f.ws.read_with(&f.cx, |w, _| {
            let last = w.doc.messages.last().unwrap();
            assert_eq!(
                last.text,
                format!("lab ch is read-only, so this was not run: {sql}")
            );
        });
    }
}

/// SQL Server in the app (D2): an SSMS-style script with `GO` lines runs
/// batch by batch and `#temp` tables last; a later `DELETE` in a batch with
/// no `;` still gets the guard; a preview says `TOP`; Cancel stops a wait and
/// the next query answers for itself.
#[gpui::test]
fn sql_server_scripts_previews_and_cancel(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    if connect_lab_mssql(&mut f).is_none() {
        return;
    }
    set_sql(
        &mut f,
        "create table #j (id int primary key, name nvarchar(20))\ninsert into #j values (1, N'\u{e4}'), (2, N'b')\nGO\nselect * from #j order by id\n",
    );
    f.cx.simulate_keystrokes("ctrl-shift-enter");
    wait(&mut f, "script ran", |w| {
        w.doc
            .messages
            .iter()
            .any(|m| m.text.starts_with("Ran 2 statements"))
    });
    assert_eq!(rows(&f), 2);
    f.ws.read_with(&f.cx, |w, cx| {
        let r = &w.doc.table.read(cx).delegate().result.rows;
        assert_eq!(r[0][1].to_string(), "\u{e4}");
    });

    // The DELETE is the second statement of the batch: still guarded.
    set_sql(&mut f, "select 1\ndelete from #j");
    f.cx.simulate_keystrokes("ctrl-enter");
    f.cx.run_until_parked();
    assert!(
        f.ws.read_with(&f.cx, |w, _| w.doc.pending.is_some()),
        "guarded"
    );
    f.cx.simulate_keystrokes("escape");

    // Preview of a real table reads TOP, not LIMIT.
    set_sql(
        &mut f,
        "if object_id('dbo.olv_journey') is null create table dbo.olv_journey (id int)",
    );
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "table made", finished);
    let t = olv_drivers::TableRef {
        schema: Some("dbo".into()),
        name: "olv_journey".into(),
        kind: olv_drivers::TableKind::Table,
    };
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.preview_table(&t, window, cx)));
    wait(&mut f, "preview ran", finished);
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(
            w.doc.result_sql.as_deref(),
            Some("select top (100) * from olv_journey")
        );
        assert!(matches!(w.doc.run, RunState::Done(_)), "the preview ran");
    });

    // Cancel a wait; the next query gets its own answer.
    set_sql(&mut f, "waitfor delay '00:00:30'");
    click(&mut f, "run");
    wait(&mut f, "running", |w| {
        matches!(w.doc.run, RunState::Running { .. })
    });
    click(&mut f, "cancel");
    wait(&mut f, "stopped", finished);
    set_sql(&mut f, "select 4242");
    click(&mut f, "run");
    wait(&mut f, "ran after cancel", finished);
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(
            w.doc.table.read(cx).delegate().result.rows[0][0].to_string(),
            "4242"
        );
    });
}

/// A host that takes the socket and never answers keeps the tab on
/// "Connecting…"; picking another connection meanwhile works at once, and
/// the stuck one cannot land on the tab later.
#[gpui::test]
fn a_hanging_connect_does_not_trap_the_tab(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for s in listener.incoming() {
            held.push(s);
        }
    });
    let mut cfg = ConnectionConfig::new("silent", olv_core::Engine::Postgres);
    cfg.host = Some("127.0.0.1".into());
    cfg.port = Some(port);
    cfg.user = Some("x".into());
    let silent = cfg.id;
    let sqlite = f.ws.read_with(&f.cx, |w, _| w.doc.active.unwrap());
    f.ws.update(&mut f.cx, |w, _| w.store.upsert(cfg).unwrap());
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.connect(silent, window, cx)));
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        assert!(matches!(w.doc.conn, ConnState::Connecting));
    });
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.connect(sqlite, window, cx)));
    wait(&mut f, "back on the SQLite file", |w| {
        w.doc.active == Some(sqlite) && matches!(w.doc.conn, ConnState::Connected { .. })
    });
    set_sql(&mut f, "select * from items;");
    click(&mut f, "run");
    wait(&mut f, "ran", finished);
    assert_eq!(rows(&f), 3);
}

/// A table's comment and CHECK constraints show in its Details tab, and
/// Checks is a group under the table in the tree.
#[gpui::test]
fn checks_and_comments_show_in_the_explorer(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    if connect_lab_pg(&mut f).is_none() {
        return;
    }
    let t = format!("olv_ui_chk_{}", std::process::id());
    run_all_confirmed(
        &mut f,
        &format!(
            "drop table if exists {t}; \
             create table {t} (id int primary key, amount numeric \
               constraint amount_positive check (amount > 0)); \
             comment on table {t} is 'Money in'; \
             comment on column {t}.amount is 'In rupees';"
        ),
    );
    let name = t.clone();
    wait(&mut f, "tree has it", move |w| {
        w.doc.tables.iter().any(|x| x.name == name)
    });
    // Found the way a user finds it in a database with many schemas.
    let ws = f.ws.clone();
    let find = t.clone();
    f.cx.update(|window, cx| {
        ws.update(cx, |w, cx| {
            w.schema_filter.update(cx, |s, cx| s.set_value(&find, window, cx))
        })
    });
    click(&mut f, Box::leak(format!("tbl-{t}").into_boxed_str()));
    let q = t.clone();
    wait(&mut f, "described", move |w| {
        w.doc
            .expanded
            .iter()
            .any(|((_, n), d)| *n == q && matches!(d, super::Detail::Ready(_)))
    });
    // Its Details tab has a Checks tab with the condition.
    f.cx.simulate_keystrokes("ctrl-i");
    wait_drawn(&mut f, "details-columns");
    click(&mut f, "details-sub-Checks");
    assert!(on_screen(&mut f, "dchk-amount_positive"));
    // Back to the SQL tab (it runs the clean-up below).
    f.cx.simulate_keystrokes("ctrl-w");
    let q = t.clone();
    let group = f.ws.read_with(&f.cx, move |w, _| {
        w.doc.expanded.iter().any(|((_, n), d)| {
            *n == q
                && matches!(d, super::Detail::Ready(d) if d.checks.len() == 1
                && d.comment.as_deref() == Some("Money in")
                && d.columns.iter().any(|c| c.comment.as_deref() == Some("In rupees")))
        })
    });
    assert!(group, "the detail carries the check and both comments");
    click(&mut f, Box::leak(format!("tbl-open-{t}").into_boxed_str()));
    assert!(
        on_screen(&mut f, Box::leak(format!("chk-{t}").into_boxed_str())),
        "Checks group in the tree"
    );

    run_all_confirmed(&mut f, &format!("drop table {t};"));
}

/// Runs every statement of `sql`, says yes to the risky-statement banner
/// when it asks, and waits for this run (not an earlier one) to end.
fn run_all_confirmed(f: &mut Fixture, sql: &str) {
    let before = f.ws.read_with(&f.cx, |w, _| w.doc.log.len());
    set_sql(f, sql);
    f.cx.simulate_keystrokes("ctrl-shift-enter");
    f.cx.run_until_parked();
    if f.ws.read_with(&f.cx, |w, _| w.doc.pending.is_some()) {
        f.cx.simulate_keystrokes("enter");
    }
    wait(f, "the run ended", move |w| {
        w.doc.log.len() > before && !matches!(w.doc.run, RunState::Running { .. })
    });
    f.ws.read_with(&f.cx, |w, _| {
        assert!(matches!(w.doc.run, RunState::Done(_)), "{sql} failed");
    });
}

/// T6 bench (ignored; needs OLV_BENCH_PG, the tools/bench database):
/// exports every row of `orders` through the app's export path, for each
/// format, and prints rows/s, file size and the app's memory.
/// `cargo test --release -p olvanthe -- --ignored export_bench --nocapture`
#[gpui::test]
#[ignore]
fn export_bench(cx: &mut TestAppContext) {
    use super::{ExportKind, ExportState};
    let Ok(url) = std::env::var("OLV_BENCH_PG") else {
        eprintln!("OLV_BENCH_PG not set; skipping");
        return;
    };
    std::env::set_var("OLV_TEST_PG", &url);
    let mut f = setup(cx, Environment::Local);
    connect_lab_pg(&mut f).unwrap();
    let rows: u64 = std::env::var("OLV_BENCH_EXPORT_ROWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2_000_000);
    set_sql(&mut f, &format!("select * from orders limit {rows};"));
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "first page", finished);
    let dir = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
    for (kind, ext) in [
        (ExportKind::Csv, "csv"),
        (ExportKind::Json, "json"),
        (ExportKind::Sql, "sql"),
    ] {
        let out = dir.path().join(format!("orders.{ext}"));
        let path = out.clone();
        let before = crate::memory::resident_bytes().unwrap_or(0);
        let mut peak = before;
        let t = std::time::Instant::now();
        f.cx.update(|window, cx| {
            f.ws.update(cx, |w, cx| {
                w.export_job = None;
                w.start_export(kind, path, window, cx)
            })
        });
        loop {
            f.cx.executor().advance_clock(crate::io::TICK);
            f.cx.run_until_parked();
            peak = peak.max(crate::memory::resident_bytes().unwrap_or(0));
            if f.ws.read_with(&f.cx, |w, _| export_done(w)) {
                break;
            }
            assert!(t.elapsed() < Duration::from_secs(900), "export too slow");
            std::thread::sleep(Duration::from_millis(20));
        }
        let secs = t.elapsed().as_secs_f64();
        let done =
            f.ws.read_with(&f.cx, |w, _| match &w.export_job.as_ref().unwrap().state {
                ExportState::Done { rows, .. } => *rows,
                ExportState::Failed(e) => panic!("{ext}: {e}"),
                ExportState::Running => unreachable!(),
            });
        let size = std::fs::metadata(&out).unwrap().len();
        println!(
            "| Export {done} rows to {ext} | {secs:.1} s | {:.0}k rows/s, {} MB file, app +{} MB peak |",
            done as f64 / secs / 1000.0,
            size / (1024 * 1024),
            peak.saturating_sub(before) / (1024 * 1024)
        );
        std::fs::remove_file(&out).unwrap();
    }
}

/// Two tabs on one connection are two sessions: a long query in one does
/// not hold up the other, a setting made in one stays there, and cancelling
/// one leaves the other alone.
#[gpui::test]
fn tabs_on_one_connection_run_independently(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    if connect_lab_pg(&mut f).is_none() {
        return;
    }
    // Tab 1: a setting only this session has, then a long query.
    run_all_confirmed(&mut f, "set application_name = 'olv tab one';");
    set_sql(&mut f, "select pg_sleep(30);");
    click(&mut f, "run");
    wait(&mut f, "tab 1 running", |w| {
        matches!(w.doc.run, RunState::Running { .. })
    });
    let first = f.ws.read_with(&f.cx, |w, _| w.doc.id());

    // Tab 2 on the same connection: its own session, so it runs at once.
    f.cx.simulate_keystrokes("ctrl-t");
    wait(&mut f, "tab 2 connected", |w| {
        w.doc.id() != first && matches!(w.doc.conn, ConnState::Connected { .. })
    });
    set_sql(&mut f, "select current_setting('application_name');");
    click(&mut f, "run");
    wait(&mut f, "tab 2 ran while tab 1 waits", finished);
    f.ws.read_with(&f.cx, |w, cx| {
        let name = w.doc.table.read(cx).delegate().result.rows[0][0].to_string();
        assert_ne!(name, "olv tab one", "the setting stayed in tab 1");
        let other = w.doc_ref(first).unwrap();
        assert!(
            matches!(other.run, RunState::Running { .. }),
            "tab 1 still running"
        );
    });

    // Back to tab 1 and cancel it: tab 2 keeps its result.
    click(&mut f, "tab-0");
    wait(&mut f, "tab 1 in front", move |w| w.doc.id() == first);
    click(&mut f, "cancel");
    wait(&mut f, "tab 1 stopped", finished);
    click(&mut f, "tab-1");
    f.ws.read_with(&f.cx, |w, cx| {
        assert!(matches!(w.doc.run, RunState::Done(_)));
        assert_eq!(w.doc.table.read(cx).delegate().result.rows.len(), 1);
    });
}

/// The connection drops while a manual-commit transaction is open: the app
/// reconnects and says the server rolled the work back (it must not look
/// committed), and the row really is not there.
#[gpui::test]
fn a_drop_mid_transaction_says_it_was_rolled_back(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let Some(id) = connect_lab_pg(&mut f) else {
        return;
    };
    let t = format!("olv_tx_{}", std::process::id());
    run_all_confirmed(&mut f, &format!("create table {t} (n int);"));
    click(&mut f, "commit-mode");
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.doc.commit_mode, CommitMode::Manual)
    });
    run_all_confirmed(&mut f, &format!("insert into {t} values (1);"));
    f.ws.read_with(&f.cx, |w, _| assert!(w.doc.tx_open));
    set_sql(&mut f, "select pg_backend_pid()");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "pid", finished);
    let pid = f.ws.read_with(&f.cx, |w, cx| {
        w.doc.table.read(cx).delegate().result.rows[0][0].to_string()
    });
    let (cfg, secrets) = f.ws.read_with(&f.cx, |w, _| {
        (w.store.get(id).unwrap().clone(), w.secrets.clone())
    });
    crate::runtime::rt().block_on(async {
        let mut admin = olv_drivers::connect(&cfg, &*secrets).await.unwrap();
        admin
            .execute(
                &format!("select pg_terminate_backend({pid})"),
                &mut olv_drivers::CollectSink::default(),
            )
            .await
            .unwrap();
    });
    set_sql(&mut f, &format!("select count(*) from {t}"));
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "told and reconnected", |w| {
        w.doc
            .messages
            .iter()
            .any(|m| m.text.contains("rolled it back"))
            && matches!(w.doc.conn, ConnState::Connected { .. })
    });
    f.ws.read_with(&f.cx, |w, _| {
        assert!(!w.doc.tx_open);
        assert_eq!(
            w.doc.commit_mode,
            CommitMode::Manual,
            "the reconnect kept the tab's manual commit"
        );
    });
    click(&mut f, "run-again");
    wait(&mut f, "counted", finished);
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(
            w.doc.table.read(cx).delegate().result.rows[0][0],
            olv_drivers::Value::Int(0),
            "the insert did not survive"
        );
    });
    click(&mut f, "commit-mode");
    run_all_confirmed(&mut f, &format!("drop table {t};"));
}

/// A statement the role may not run shows the server's own words and its
/// code (42501), in the Results panel, and the session carries on.
#[gpui::test]
fn permission_denied_reads_plainly(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    if connect_lab_pg(&mut f).is_none() {
        return;
    }
    let n = std::process::id();
    let (t, r) = (format!("olv_perm_{n}"), format!("olv_noperm_{n}"));
    run_all_confirmed(
        &mut f,
        &format!("create table {t} (n int); create role {r} nologin; set role {r};"),
    );
    set_sql(&mut f, &format!("select * from {t}"));
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "refused", finished);
    f.ws.read_with(&f.cx, |w, _| match &w.doc.run {
        RunState::Failed(e) => {
            assert_eq!(e.code.as_deref(), Some("42501"));
            assert!(e.message.contains("permission denied"), "{}", e.message);
        }
        _ => panic!("expected a permission error"),
    });
    assert!(on_screen(&mut f, "editor"));
    run_all_confirmed(
        &mut f,
        &format!("reset role; drop table {t}; drop role {r};"),
    );
}

/// A cancel the user asked for reads "Stopped" in amber, not "Error".
#[gpui::test]
fn a_cancelled_query_reads_stopped_not_error(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    if connect_lab_pg(&mut f).is_none() {
        return;
    }
    set_sql(&mut f, "select pg_sleep(60);");
    click(&mut f, "run");
    wait(&mut f, "running", |w| {
        matches!(w.doc.run, RunState::Running { .. })
    });
    click(&mut f, "cancel");
    wait(&mut f, "stopped", finished);
    assert!(on_screen(&mut f, "run-stopped"));
}

fn schema_pick_journey(f: &mut Fixture) {
    let schema = format!("olv_pick_{}", std::process::id());
    set_sql(
        f,
        &format!("create schema {schema}; create table {schema}.olv_pick_t as select 7 as n;"),
    );
    f.cx.simulate_keystrokes("ctrl-shift-enter");
    wait(f, "created", finished);
    // DDL reloads the tree, and the picker's list with it.
    wait(f, "the new schema is offered", |w| {
        w.doc
            .namespaces
            .as_ref()
            .is_some_and(|n| n.all.contains(&schema))
    });
    let ix = f.ws.read_with(&f.cx, |w, _| {
        w.doc
            .namespaces
            .as_ref()
            .unwrap()
            .all
            .iter()
            .position(|s| *s == schema)
            .unwrap()
    });
    click(f, "namespace-picker");
    let keys = vec!["down"; ix + 1].join(" ") + " enter";
    f.cx.simulate_keystrokes(&keys);
    wait(f, "switched", |w| {
        w.doc.namespaces.as_ref().and_then(|n| n.current.clone()) == Some(schema.clone())
    });

    set_sql(f, "select n from olv_pick_t;");
    click(f, "run");
    wait(f, "ran", finished);
    f.ws.read_with(&f.cx, |w, cx| {
        assert!(
            matches!(w.doc.run, RunState::Done(_)),
            "the unqualified name resolved"
        );
        assert_eq!(
            w.doc.table.read(cx).delegate().result.rows[0][0],
            olv_drivers::Value::Int(7)
        );
    });

    run_all_confirmed(f, &format!("drop schema {schema} cascade;"));
}

// ---- SSH hosts (needs OLV_TEST_SSH=user:pass@host:port) ---------------------

#[gpui::test]
fn ssh_host_opens_a_shell_after_trusting_the_key(cx: &mut TestAppContext) {
    let Ok(spec) = std::env::var("OLV_TEST_SSH") else {
        eprintln!("OLV_TEST_SSH not set; skipping");
        return;
    };
    let (auth, hostport) = spec.split_once('@').unwrap();
    let (user, password) = auth.split_once(':').unwrap();
    let (host, port) = hostport.split_once(':').unwrap();

    let mut f = setup(cx, Environment::Local);
    let mut cfg = ConnectionConfig::ssh("test-ssh", host, user);
    cfg.port = port.parse().ok();
    let id = cfg.id;
    let kh = f._dir.path().join("known_hosts");
    let secrets = Arc::new(MemorySecrets::default());
    olv_core::SecretStore::set(&*secrets, id, password).unwrap();
    f.ws.update(&mut f.cx, |w, _| {
        w.store.upsert(cfg).unwrap();
        w.known_hosts = kh.clone();
        w.secrets = secrets;
    });
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.open_ssh_terminal(id, window, cx)));
    let t = f.ws.read_with(&f.cx, |w, _| match w.tabs.last() {
        Some(super::MainTab::Terminal(t)) => t.clone(),
        _ => panic!("no terminal tab"),
    });

    let wait_text = |f: &mut Fixture, needle: &str| {
        for _ in 0..800 {
            f.cx.executor().advance_clock(crate::io::TICK);
            f.cx.run_until_parked();
            if terminal_text(f, &t).contains(needle) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("never saw {needle:?}; screen:\n{}", terminal_text(f, &t));
    };
    wait_text(&mut f, "[y/N]");
    f.cx.simulate_keystrokes("y enter");
    wait_text(&mut f, "Connected.");
    f.cx.simulate_keystrokes("e c h o space s s h - u i - o k enter");
    // The output line itself, not the echoed command line.
    wait_text(&mut f, "\nssh-ui-ok\n");
    assert!(
        std::fs::read_to_string(&kh).unwrap().len() > 20,
        "key saved to known_hosts"
    );
}

/// The key-file journey: "SSH hosts +" on the Terminal page, Key file with
/// a path and no passphrase, save, click the host, trust its key, shell.
/// No password is asked for. Needs OLV_TEST_SSH (for host, port and user)
/// and OLV_TEST_SSH_KEY, a private key the server accepts.
#[gpui::test]
fn ssh_host_signs_in_with_a_key_file(cx: &mut TestAppContext) {
    let (Ok(spec), Ok(key)) = (
        std::env::var("OLV_TEST_SSH"),
        std::env::var("OLV_TEST_SSH_KEY"),
    ) else {
        eprintln!("OLV_TEST_SSH / OLV_TEST_SSH_KEY not set; skipping");
        return;
    };
    let (auth, hostport) = spec.split_once('@').unwrap();
    let user = auth.split_once(':').map_or(auth, |(u, _)| u);
    let (host, port) = hostport.split_once(':').unwrap();

    let mut f = setup(cx, Environment::Local);
    let kh = f._dir.path().join("known_hosts");
    f.ws.update(&mut f.cx, |w, cx| {
        w.known_hosts = kh.clone();
        w.secrets = Arc::new(MemorySecrets::default());
        w.side_view = super::SideView::Terminal;
        cx.notify();
    });
    click(&mut f, "term-add-host");
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(
            w.form.as_ref().expect("form open").engine,
            olv_core::Engine::Ssh
        )
    });
    let fill =
        |f: &mut Fixture,
         pick: fn(&super::ConnectionForm) -> Entity<gpui_kit::component::input::InputState>,
         text: &str| {
            let input = f.ws.read_with(&f.cx, |w, _| pick(w.form.as_ref().unwrap()));
            f.cx.update(|window, cx| {
                input.update(cx, |s, cx| s.set_value(text.to_owned(), window, cx))
            });
            f.cx.run_until_parked();
        };
    fill(&mut f, |x| x.name.clone(), "key host");
    fill(&mut f, |x| x.host.clone(), host);
    fill(&mut f, |x| x.port.clone(), port);
    fill(&mut f, |x| x.user.clone(), user);
    click(&mut f, "auth-key");
    // A wrong path is said on Save, not later in the terminal.
    fill(&mut f, |x| x.path.clone(), "~/.ssh/no_such_key");
    click(&mut f, "form-save");
    let err =
        f.ws.read_with(&f.cx, |w, _| w.form.as_ref().and_then(|x| x.error.clone()));
    assert_eq!(
        err.as_deref(),
        Some("There is no key file at ~/.ssh/no_such_key.")
    );
    fill(&mut f, |x| x.path.clone(), &key);
    click(&mut f, "form-save");
    let id = f.ws.read_with(&f.cx, |w, _| {
        assert!(w.form.is_none(), "saved and closed");
        let c = w
            .store
            .all()
            .iter()
            .find(|c| c.name == "key host")
            .expect("the host is saved")
            .clone();
        assert_eq!(
            c.ssh_auth,
            Some(olv_core::SshAuth::Key { path: key.clone() })
        );
        c.id
    });
    assert!(
        f.ws.read_with(&f.cx, |w, _| w.secrets.get(id).unwrap().is_none()),
        "no passphrase saved"
    );

    click(&mut f, "term-host-key host");
    let t =
        f.ws.read_with(&f.cx, |w, _| match w.tabs.get(w.active_tab) {
            Some(super::MainTab::Terminal(t)) => t.clone(),
            _ => panic!("no terminal tab in front"),
        });
    let wait_text = |f: &mut Fixture, needle: &str| {
        for _ in 0..800 {
            f.cx.executor().advance_clock(crate::io::TICK);
            f.cx.run_until_parked();
            let text = terminal_text(f, &t);
            assert!(!text.contains("password:"), "asked for a password:\n{text}");
            if text.contains(needle) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("never saw {needle:?}; screen:\n{}", terminal_text(f, &t));
    };
    wait_text(&mut f, "[y/N]");
    f.cx.simulate_keystrokes("y enter");
    wait_text(&mut f, "Connected.");
    f.cx.simulate_keystrokes("e c h o space k e y - o k enter");
    wait_text(&mut f, "\nkey-ok\n");
}

// ---- tunnels (v0.2 gate) ----------------------------------------------------
// Needs OLV_TEST_SSH and OLV_TEST_TUNNEL_PG=<pg host as seen from the SSH
// server>, e.g. olv-test-pg on a private Docker network with no published port.

#[gpui::test]
fn postgres_behind_a_bastion_in_one_click(cx: &mut TestAppContext) {
    let (Ok(spec), Ok(pg_host)) = (
        std::env::var("OLV_TEST_SSH"),
        std::env::var("OLV_TEST_TUNNEL_PG"),
    ) else {
        eprintln!("OLV_TEST_SSH / OLV_TEST_TUNNEL_PG not set; skipping");
        return;
    };
    let (auth, hostport) = spec.split_once('@').unwrap();
    let (user, password) = auth.split_once(':').unwrap();
    let (host, port) = hostport.split_once(':').unwrap();

    let mut f = setup(cx, Environment::Local);
    let kh = f._dir.path().join("known_hosts");
    let secrets = Arc::new(MemorySecrets::default());

    // The bastion, already trusted (as after opening it once from the tree).
    let mut bastion = ConnectionConfig::ssh("bastion", host, user);
    bastion.port = port.parse().ok();
    olv_core::SecretStore::set(&*secrets, bastion.id, password).unwrap();
    let target = olv_ssh::SshTarget::new(host, bastion.port.unwrap(), user);
    crate::runtime::rt().block_on(async {
        let err = olv_ssh::SshSession::connect(
            target.clone(),
            olv_ssh::Auth::Password(password.into()),
            olv_ssh::HostKeyPolicy::KnownHosts(kh.clone()),
        )
        .await
        .err()
        .unwrap();
        let olv_ssh::SshError::HostKeyUnknown { fingerprint, .. } = err else {
            panic!("{err}")
        };
        olv_ssh::SshSession::connect(
            target,
            olv_ssh::Auth::Password(password.into()),
            olv_ssh::HostKeyPolicy::TrustFingerprint {
                known_hosts: kh.clone(),
                fingerprint,
            },
        )
        .await
        .unwrap()
        .close()
        .await;
    });

    // The database, reachable only from the bastion.
    let mut pg = ConnectionConfig::new("private-pg", olv_core::Engine::Postgres);
    pg.host = Some(pg_host);
    pg.user = Some("postgres".into());
    pg.database = Some("postgres".into());
    pg.via = Some(bastion.id);
    olv_core::SecretStore::set(&*secrets, pg.id, "olvtest").unwrap();
    let pg_id = pg.id;

    f.ws.update(&mut f.cx, |w, _| {
        w.store.upsert(bastion).unwrap();
        w.store.upsert(pg).unwrap();
        w.known_hosts = kh.clone();
        w.secrets = secrets;
    });
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.open_connection(pg_id, window, cx)));
    wait(&mut f, "connected through the tunnel", |w| {
        matches!(
            &w.doc.conn,
            ConnState::Connected {
                tunnel: Some(_),
                ..
            }
        ) || matches!(w.doc.conn, ConnState::Failed(_))
    });
    f.ws.read_with(&f.cx, |w, _| {
        if let ConnState::Failed(e) = &w.doc.conn {
            panic!("tunnel connect failed: {e}");
        }
    });
    set_sql(&mut f, "select 40 + 2 as answer, current_user");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "query finished", finished);
    f.ws.read_with(&f.cx, |w, cx| {
        let r = &w.doc.table.read(cx).delegate().result;
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.rows[0][0], olv_drivers::Value::Int(42));
    });
}

// ---- SSH jump chains (needs the jump lab: tools/jump-lab.sh) -----------------

/// Bastion A (published) and B (only reachable from A), both signing in
/// with the lab key; B goes through A. Their host keys are trusted into
/// `kh` first, as after opening each once from the Terminal page.
fn jump_lab(kh: &std::path::Path) -> Option<(ConnectionConfig, ConnectionConfig)> {
    let spec = std::env::var("OLV_TEST_JUMP").ok()?;
    let key = std::env::var("OLV_TEST_JUMP_KEY").ok()?;
    let (auth, hostport) = spec.split_once('@')?;
    let user = auth.split_once(':').map_or(auth, |(u, _)| u);
    let (host, port) = hostport.split_once(':')?;
    let mut a = ConnectionConfig::ssh("bastion", host, user);
    a.port = port.parse().ok();
    a.ssh_auth = Some(olv_core::SshAuth::Key { path: key.clone() });
    let mut b = ConnectionConfig::ssh("app-1", "olv-jump-b", user);
    b.port = Some(2222);
    b.ssh_auth = Some(olv_core::SshAuth::Key { path: key.clone() });
    b.via = Some(a.id);
    let auth = || olv_ssh::Auth::Key {
        path: key.clone().into(),
        passphrase: None,
    };
    crate::runtime::rt().block_on(async {
        let trust = |via: Option<olv_ssh::SshSession>, t: olv_ssh::SshTarget| {
            let auth = auth();
            async move {
                let go = |policy| {
                    let (t, auth, via) = (t.clone(), auth.clone(), via.clone());
                    async move {
                        match &via {
                            Some(j) => olv_ssh::SshSession::connect_via(j, t, auth, policy).await,
                            None => olv_ssh::SshSession::connect(t, auth, policy).await,
                        }
                    }
                };
                match go(olv_ssh::HostKeyPolicy::KnownHosts(kh.into())).await {
                    Ok(s) => s,
                    Err(olv_ssh::SshError::HostKeyUnknown { fingerprint, .. }) => {
                        go(olv_ssh::HostKeyPolicy::TrustFingerprint {
                            known_hosts: kh.into(),
                            fingerprint,
                        })
                        .await
                        .unwrap()
                    }
                    Err(e) => panic!("{e}"),
                }
            }
        };
        let sa = trust(None, olv_ssh::SshTarget::new(host, a.port.unwrap(), user)).await;
        trust(Some(sa), olv_ssh::SshTarget::new("olv-jump-b", 2222, user)).await;
    });
    Some((a, b))
}

/// A database behind two SSH hosts: one click connects through bastion
/// then app-1; the status bar names the chain; a query runs.
#[gpui::test]
fn a_database_through_a_jump_chain(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let kh = f._dir.path().join("known_hosts");
    let Some((a, b)) = jump_lab(&kh) else {
        eprintln!("OLV_TEST_JUMP not set; skipping");
        return;
    };
    let Ok(url) = std::env::var("OLV_TEST_PG_TLS") else {
        return;
    };
    let (mut pg, password) = pg_config(&url);
    // As seen from app-1, on the lab's private network.
    pg.name = "orders behind app-1".into();
    pg.host = Some("olv-tls-pg".into());
    pg.port = Some(5432);
    pg.via = Some(b.id);
    let secrets = Arc::new(MemorySecrets::default());
    olv_core::SecretStore::set(&*secrets, pg.id, &password).unwrap();
    let id = pg.id;
    f.ws.update(&mut f.cx, |w, _| {
        w.store.upsert(a).unwrap();
        w.store.upsert(b).unwrap();
        w.store.upsert(pg).unwrap();
        w.known_hosts = kh.clone();
        w.secrets = secrets;
    });
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.open_connection(id, window, cx)));
    wait(&mut f, "connected through the chain", |w| {
        matches!(
            w.doc.conn,
            ConnState::Connected { .. } | ConnState::Failed(_)
        )
    });
    f.ws.read_with(&f.cx, |w, _| match &w.doc.conn {
        ConnState::Connected {
            tunnel: Some(t), ..
        } => assert_eq!(t.host, "bastion → app-1"),
        ConnState::Failed(e) => panic!("{e}"),
        _ => panic!("no tunnel"),
    });
    set_sql(
        &mut f,
        "select inet_client_addr() is not null as remote, 40 + 2",
    );
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "query finished", finished);
    f.ws.read_with(&f.cx, |w, cx| {
        let r = &w.doc.table.read(cx).delegate().result;
        assert_eq!(r.rows[0][1], olv_drivers::Value::Int(42));
    });
}

/// An SSH terminal on a host behind a bastion: the tab signs in to both,
/// saying which one it is at, and the shell runs on the far host.
#[gpui::test]
fn an_ssh_terminal_through_a_jump_host(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let kh = f._dir.path().join("known_hosts");
    let Some((a, b)) = jump_lab(&kh) else { return };
    let id = b.id;
    f.ws.update(&mut f.cx, |w, _| {
        w.store.upsert(a).unwrap();
        w.store.upsert(b).unwrap();
        w.known_hosts = kh.clone();
        w.secrets = Arc::new(MemorySecrets::default());
    });
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.open_ssh_terminal(id, window, cx)));
    let t = f.ws.read_with(&f.cx, |w, _| match w.tabs.last() {
        Some(super::MainTab::Terminal(t)) => t.clone(),
        _ => panic!("no terminal tab"),
    });
    let wait_text = |f: &mut Fixture, needle: &str| {
        for _ in 0..800 {
            f.cx.executor().advance_clock(crate::io::TICK);
            f.cx.run_until_parked();
            if terminal_text(f, &t).contains(needle) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("never saw {needle:?}; screen:\n{}", terminal_text(f, &t));
    };
    wait_text(
        &mut f,
        "Connecting to app-1 (olv@olv-jump-b:2222) through bastion, step 2 of 2…",
    );
    f.cx.simulate_keystrokes("h o s t n a m e enter");
    wait_text(&mut f, "\nolv-jump-b\n");
    // Both hops are pooled: a tunnel through app-1 needs no new sign-in.
    let pool = f.ws.read_with(&f.cx, |w, _| w.ssh_pool.clone());
    assert_eq!(crate::runtime::rt().block_on(pool.len()), 2);
}

/// The dialog offers SSH hosts to go through, never the host itself or
/// one that already goes through it, and names each chain. A loop forced
/// in anyway is refused on Save.
#[gpui::test]
fn the_dialog_offers_jump_hosts_without_loops(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let a = ConnectionConfig::ssh("bastion", "bastion.lan", "me");
    let mut b = ConnectionConfig::ssh("app-1", "app-1.internal", "me");
    b.via = Some(a.id);
    let (a_id, b_id) = (a.id, b.id);
    f.ws.update(&mut f.cx, |w, _| {
        w.store.upsert(a).unwrap();
        w.store.upsert(b).unwrap();
    });
    let ws = f.ws.clone();
    let chips = |f: &mut Fixture| {
        f.ws.read_with(&f.cx, |w, _| {
            w.store.all().iter().map(|c| c.id).collect::<Vec<_>>()
        })
        .into_iter()
        .filter(|id| {
            f.cx.debug_bounds(Box::leak(format!("via-{id}").into_boxed_str()))
                .is_some()
        })
        .collect::<Vec<_>>()
    };
    // A new SSH host may go through either.
    f.cx.update(|window, cx| {
        ws.update(cx, |w, cx| {
            w.open_form(&crate::actions::NewConnection, window, cx);
            w.pick_engine(olv_core::Engine::Ssh, window, cx);
        })
    });
    f.cx.run_until_parked();
    assert_eq!(chips(&mut f).len(), 2);
    click(&mut f, "form-cancel");

    // Editing the bastion: app-1 goes through it, so it is not offered.
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.edit_connection(a_id, window, cx)));
    f.cx.run_until_parked();
    assert!(chips(&mut f).is_empty(), "neither itself nor app-1");
    assert!(!on_screen(&mut f, "via-direct"), "one choice is no choice");
    // Forced anyway (an old file, say): Save says why and keeps the dialog.
    f.ws.update(&mut f.cx, |w, _| w.form.as_mut().unwrap().via = Some(b_id));
    click(&mut f, "form-save");
    f.ws.read_with(&f.cx, |w, _| {
        let e = w.form.as_ref().expect("still open").error.clone().unwrap();
        assert!(e.contains("go round in a circle"), "{e}");
    });
}

// ---- intent audit -----------------------------------------------------------

fn editor_text(f: &Fixture) -> String {
    f.ws.read_with(&f.cx, |w, cx| w.doc.editor.read(cx).value().to_string())
}

#[gpui::test]
fn schema_preview_keeps_the_users_sql(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    set_sql(&mut f, "-- my careful work\nselect 1");
    let ws = f.ws.clone();
    f.cx.update(|window, cx| {
        ws.update(cx, |w, cx| {
            w.preview("select * from items limit 100;".into(), window, cx)
        })
    });
    wait(&mut f, "preview finished", finished);
    assert_eq!(rows(&f), 3);
    assert_eq!(editor_text(&f), "-- my careful work\nselect 1");
}

#[gpui::test]
fn danger_guard_enter_runs_and_escape_cancels(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    set_sql(&mut f, "delete from items");
    f.cx.simulate_keystrokes("ctrl-enter");
    f.cx.run_until_parked();
    f.cx.simulate_keystrokes("escape");
    assert!(f.ws.read_with(&f.cx, |w, _| w.doc.pending.is_none()));
    assert_eq!(count_items(&f), 3, "Esc must not run it");

    f.cx.simulate_keystrokes("ctrl-enter");
    f.cx.run_until_parked();
    f.cx.simulate_keystrokes("enter");
    wait(&mut f, "delete finished", finished);
    assert_eq!(count_items(&f), 0, "Enter confirms");
}

/// DX-1: Alt+Enter on a DELETE shows the rows it would delete and deletes
/// nothing; the risk banner offers the same; anything else says why not.
#[gpui::test]
fn preview_shows_the_rows_a_change_would_touch(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let last = |f: &mut Fixture| {
        f.ws.read_with(&f.cx, |w, _| {
            w.doc
                .messages
                .last()
                .map(|m| m.text.clone())
                .unwrap_or_default()
        })
    };
    set_sql(&mut f, "delete from items where id > 1;");
    f.cx.simulate_keystrokes("alt-enter");
    wait(&mut f, "preview ran", finished);
    assert_eq!(rows(&f), 2);
    assert_eq!(count_items(&f), 3, "nothing deleted");
    assert!(last(&mut f).starts_with("Preview: the rows this statement would delete"));
    assert!(
        on_screen(&mut f, "preview-chip"),
        "results say it is a preview"
    );
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(
            w.doc.result_sql.as_deref(),
            Some("select * from items where id > 1")
        );
    });

    // From the risk banner: the button, then the key.
    set_sql(&mut f, "update items set name = 'x'");
    f.cx.simulate_keystrokes("ctrl-enter");
    f.cx.run_until_parked();
    assert!(on_screen(&mut f, "danger-preview"));
    click(&mut f, "danger-preview");
    wait(&mut f, "preview from banner", finished);
    assert!(
        f.ws.read_with(&f.cx, |w, _| w.doc.pending.is_none()),
        "banner closed"
    );
    assert_eq!(rows(&f), 3);
    assert!(last(&mut f).starts_with("Preview: the rows this statement would change"));
    f.cx.simulate_keystrokes("ctrl-enter");
    f.cx.run_until_parked();
    f.cx.simulate_keystrokes("alt-enter");
    wait(&mut f, "preview by key", finished);
    assert!(f.ws.read_with(&f.cx, |w, _| w.doc.pending.is_none()));
    let names = f.ws.read_with(&f.cx, |w, cx| {
        let r = &w.doc.table.read(cx).delegate().result.rows;
        r.iter().map(|row| row[1].to_string()).collect::<Vec<_>>()
    });
    assert_eq!(names, ["a", "b", "c"], "nothing changed");

    // A real run of anything else: the chip goes.
    set_sql(&mut f, "select * from items");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "real run", finished);
    assert!(!on_screen(&mut f, "preview-chip"));

    // A DROP has nothing to preview: no button, and the key says why.
    set_sql(&mut f, "drop table items");
    f.cx.simulate_keystrokes("ctrl-enter");
    f.cx.run_until_parked();
    assert!(!on_screen(&mut f, "danger-preview"));
    f.cx.simulate_keystrokes("escape");
    set_sql(&mut f, "select 1");
    f.cx.simulate_keystrokes("alt-enter");
    f.cx.run_until_parked();
    assert!(last(&mut f).starts_with("Preview works on UPDATE and DELETE"));
    assert_eq!(count_items(&f), 3);
}

#[gpui::test]
fn prod_guard_enter_needs_the_typed_name(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Prod);
    // Prod opens read-only; switch it off for this test.
    f.ws.update(&mut f.cx, |w, _| {
        let id = w.doc.active.unwrap();
        let mut c = w.store.get(id).unwrap().clone();
        c.read_only = Some(false);
        w.store.upsert(c).unwrap();
    });
    // The open session is still read-only: reconnect to pick up the change.
    f.cx.simulate_keystrokes("ctrl-r");
    wait(&mut f, "reconnected", |w| {
        matches!(w.doc.conn, ConnState::Connected { .. })
    });
    set_sql(&mut f, "delete from items");
    f.cx.simulate_keystrokes("ctrl-enter");
    f.cx.run_until_parked();
    f.cx.simulate_keystrokes("enter");
    f.cx.run_until_parked();
    assert!(
        f.ws.read_with(&f.cx, |w, _| w.doc.pending.is_some()),
        "Enter with no name does nothing"
    );
    f.cx.simulate_input("test-db");
    f.cx.simulate_keystrokes("enter");
    wait(&mut f, "delete finished", |w| finished(w) && w.doc.tx_open);
    // Prod uses manual commit: nothing is gone until the user commits.
    assert_eq!(count_items(&f), 3);
    f.cx.simulate_keystrokes("ctrl-alt-enter");
    wait(&mut f, "committed", |w| !w.doc.tx_open);
    assert_eq!(count_items(&f), 0);
}

#[gpui::test]
fn sql_errors_jump_to_their_position(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    // SQLite reports no position; set one by hand the way PostgreSQL would.
    set_sql(&mut f, "select 1;\nselect nope from items;");
    let ws = f.ws.clone();
    f.cx.update(|window, cx| {
        ws.update(cx, |w, cx| {
            w.doc.run_origins = vec![Some(10)];
            w.doc.run_index = 0;
            w.on_run_event(
                super::RunEvent::StatementDone {
                    sql: "select nope from items".into(),
                    result: Err({
                        let mut e =
                            olv_drivers::DriverError::query("column \"nope\" does not exist");
                        e.position = Some(7);
                        e
                    }),
                    wrote: false,
                },
                window,
                cx,
            );
        })
    });
    let at =
        f.ws.read_with(&f.cx, |w, _| w.doc.error_at)
            .expect("error located");
    assert_eq!(at, 17, "byte offset of `nope` in the editor");
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.jump_to(at, window, cx)));
    let cursor =
        f.ws.read_with(&f.cx, |w, cx| w.doc.editor.read(cx).cursor());
    assert_eq!(cursor, 17);
}

/// The error's hover box goes with the error: a stale "syntax error at or
/// near" box stayed over the editor after the text was fixed and run.
#[gpui::test]
fn an_error_popup_goes_with_its_error(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let ws = f.ws.clone();
    let shown = |f: &mut Fixture| {
        f.ws.read_with(&f.cx, |w, cx| {
            w.doc.editor.read(cx).diagnostic_popover().is_some()
        })
    };
    let hover_the_error = |f: &mut Fixture| {
        let ws = f.ws.clone();
        f.cx.update(|_, cx| {
            ws.update(cx, |w, cx| {
                w.mark_error(7..11, "column \"nope\" does not exist".into(), cx);
                w.doc.editor.update(cx, |e, cx| {
                    let entry = e
                        .diagnostics_mut()
                        .and_then(|d| d.iter().next().cloned())
                        .expect("marked");
                    // What the mouse resting on the squiggle does.
                    e.present_diagnostic(entry, cx);
                });
            })
        });
        f.cx.run_until_parked();
        assert!(shown(f), "the hover box is up");
    };

    // Run again (here: the marks cleared as a run starts).
    set_sql(&mut f, "select nope from items");
    hover_the_error(&mut f);
    f.cx.update(|_, cx| ws.update(cx, |w, cx| w.clear_error_marks(cx)));
    f.cx.run_until_parked();
    assert!(!shown(&mut f), "a new run takes the old box away");

    // Type in the editor: it drops the squiggle, and the box goes with it.
    hover_the_error(&mut f);
    f.cx.simulate_keystrokes("end space");
    f.cx.run_until_parked();
    assert!(!shown(&mut f), "an edit takes the box away");
}

#[gpui::test]
fn tooltips_warm_up_while_exploring(cx: &mut TestAppContext) {
    let _f = setup(cx, Environment::Local);
    cx.update(|cx| {
        let t = gpui_kit::base::TooltipDefaults::global(cx);
        assert_eq!(t.show_delay(), super::TIP_DELAY);
        // Long enough to move the pointer across the gap to the next button.
        assert_eq!(t.grace_period(), super::TIP_GRACE);
    });
}

/// Selection wins; otherwise the statement under the cursor; ranges trimmed.
#[test]
fn run_target_prefers_the_selection() {
    let sql = "select 1;
  select 2 ;
select 3;";
    let second = sql.find("select 2").unwrap();
    assert_eq!(
        run_target(sql, second + 3, second..second),
        Some((RunTarget::Statement, second..second + 8))
    );
    // A selection with spaces around it runs just the text.
    assert_eq!(
        run_target(sql, 0, second - 2..second + 9),
        Some((RunTarget::Selection, second..second + 8))
    );
    // Selecting only blanks falls back to nothing, not to an empty query.
    assert_eq!(run_target(sql, 0, 9..12), None);
}

/// The gutter mark and the Run label follow the cursor and the selection.
#[gpui::test]
fn run_target_follows_cursor_and_selection(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let sql = "select 1;
select name from items where id < 3;";
    set_sql(&mut f, sql);
    let editor = f.ws.read_with(&f.cx, |w, _| w.doc.editor.clone());
    let second = sql.find("select name").unwrap();
    f.cx.update(|_, cx| {
        editor.update(cx, |e, cx| e.set_selected_range(second + 2..second + 2, cx))
    });
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(
            w.doc.target,
            Some((RunTarget::Statement, second..sql.len() - 1))
        );
        assert_eq!(
            w.doc.target_mark.get_ranges(cx),
            vec![second..sql.len() - 1]
        );
    });
    f.cx.update(|_, cx| editor.update(cx, |e, cx| e.set_selected_range(second..second + 22, cx)));
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(
            w.doc.target,
            Some((RunTarget::Selection, second..second + 22))
        );
    });
    // Only the selected part runs: all 3 rows, not the 2 the full statement gives.
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "selection ran", finished);
    assert_eq!(rows(&f), 3);
}

/// What ran flashes, then fades.
#[gpui::test]
fn the_executed_statement_flashes(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let sql = "select 1;
select name from items;";
    set_sql(&mut f, sql);
    // The cursor starts at the top, so the first statement runs.
    f.cx.simulate_keystrokes("ctrl-enter");
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(w.doc.flash_mark.get_ranges(cx), vec![0..8]);
    });
    f.cx.executor().advance_clock(super::FLASH);
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, cx| {
        assert!(w.doc.flash_mark.get_ranges(cx).is_empty())
    });
    // Run all flashes every statement.
    f.cx.simulate_keystrokes("ctrl-shift-enter");
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(w.doc.flash_mark.get_ranges(cx).len(), 2)
    });
}

/// A failed statement gets a red squiggle under the bad word; the next run clears it.
#[gpui::test]
fn errors_are_underlined_in_the_editor(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let sql = "select 1;\nselect nope from items;";
    set_sql(&mut f, sql);
    let editor = f.ws.read_with(&f.cx, |w, _| w.doc.editor.clone());
    f.cx.simulate_keystrokes("ctrl-shift-enter");
    wait(&mut f, "script failed", |w| {
        matches!(w.doc.run, RunState::Failed(_))
    });
    let nope = sql.find("nope").unwrap();
    f.cx.read(|cx| {
        let d: Vec<_> = editor
            .read(cx)
            .diagnostics()
            .unwrap()
            .iter()
            .cloned()
            .collect();
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].range, nope..nope + 4);
        assert!(d[0].diagnostic.message.contains("nope"));
    });
    set_sql(&mut f, "select 1");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "ok run", finished);
    f.cx.read(|cx| assert!(editor.read(cx).diagnostics().unwrap().is_empty()));
}

#[test]
fn word_end_covers_the_name() {
    assert_eq!(super::word_end("select nope from t", 7), 11);
    assert_eq!(super::word_end("select o.nope, 1", 7), 13);
    assert_eq!(super::word_end("select (", 7), 8);
}

/// Typing opens suggestions from the live schema; Enter inserts the pick.
#[gpui::test]
fn typing_suggests_columns_of_the_query_table(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "schema loaded", |w| {
        !w.doc.schema.borrow().tables.is_empty()
    });
    let sql = "select * from items where ";
    set_sql(&mut f, sql);
    let editor = f.ws.read_with(&f.cx, |w, _| w.doc.editor.clone());
    f.cx.update(|_, cx| editor.update(cx, |e, cx| e.set_selected_range(sql.len()..sql.len(), cx)));
    f.cx.simulate_input("na");
    f.cx.run_until_parked();
    f.cx.read(|cx| {
        let menu = editor.read(cx).completion_menu_state();
        assert!(menu.open, "menu opens while typing");
        assert_eq!(menu.items[0].label, "name");
    });
    f.cx.simulate_keystrokes("enter");
    f.cx.run_until_parked();
    f.cx.read(|cx| {
        // The test harness also delivers Enter as typed text (a newline);
        // the real window does not (checked in the app).
        assert_eq!(
            editor.read(cx).value().to_string().trim_end(),
            "select * from items where name"
        );
    });
}

/// Autocomplete the way a person uses it: these drive the real editor with
/// keys. (The test harness also delivers Enter as a typed newline; the real
/// window does not, so values are compared with trailing space trimmed.)
mod autocomplete_by_hand {
    use super::*;
    use gpui_kit::component::input::EditorState as InputState;

    fn ready(cx: &mut TestAppContext, sql: &str) -> (Fixture, Entity<InputState>) {
        let mut f = setup(cx, Environment::Local);
        wait(&mut f, "schema loaded", |w| {
            !w.doc.schema.borrow().tables.is_empty()
        });
        set_sql(&mut f, sql);
        let editor = f.ws.read_with(&f.cx, |w, _| w.doc.editor.clone());
        let end = sql.len();
        f.cx.update(|_, cx| editor.update(cx, |e, cx| e.set_selected_range(end..end, cx)));
        (f, editor)
    }

    fn menu(f: &mut Fixture, editor: &Entity<InputState>) -> (bool, Vec<String>) {
        f.cx.run_until_parked();
        f.cx.read(|cx| {
            let m = editor.read(cx).completion_menu_state();
            (m.open, m.items.iter().map(|i| i.label.clone()).collect())
        })
    }

    /// Enter as the real window sends it: the action only. (Simulated
    /// keystrokes also type a newline first, which the window does not.)
    fn enter(f: &mut Fixture) {
        f.cx.dispatch_action(gpui_kit::component::input::Enter {
            secondary: false,
            shift: false,
        });
        f.cx.run_until_parked();
    }

    fn text(f: &mut Fixture, editor: &Entity<InputState>) -> String {
        f.cx.read(|cx| editor.read(cx).value().to_string().trim_end().to_string())
    }

    /// Ctrl+Space opens the menu where typing alone would not.
    #[gpui::test]
    fn ctrl_space_asks_for_suggestions(cx: &mut TestAppContext) {
        let (mut f, ed) = ready(cx, "select * from items where ");
        assert!(!menu(&mut f, &ed).0, "nothing typed yet, nothing open");
        f.cx.simulate_keystrokes("ctrl-space");
        let (open, items) = menu(&mut f, &ed);
        assert!(open, "Ctrl+Space opens it");
        assert_eq!(items[..2], ["id", "name"]);
    }

    /// Esc closes the menu and leaves the text as typed.
    #[gpui::test]
    fn escape_closes_and_keeps_the_text(cx: &mut TestAppContext) {
        let (mut f, ed) = ready(cx, "select * from items where ");
        f.cx.simulate_input("na");
        assert!(menu(&mut f, &ed).0);
        f.cx.simulate_keystrokes("escape");
        assert!(!menu(&mut f, &ed).0, "Esc closes it");
        assert_eq!(text(&mut f, &ed), "select * from items where na");
    }

    /// Down moves the pick; Enter takes the highlighted one.
    #[gpui::test]
    fn arrows_choose_and_enter_takes_it(cx: &mut TestAppContext) {
        let (mut f, ed) = ready(cx, "select * from items where ");
        f.cx.simulate_keystrokes("ctrl-space");
        let (_, items) = menu(&mut f, &ed);
        f.cx.simulate_keystrokes("down");
        enter(&mut f);
        f.cx.run_until_parked();
        assert_eq!(
            text(&mut f, &ed),
            format!("select * from items where {}", items[1])
        );
    }

    /// Backspace narrows or widens the list; deleting the whole word
    /// leaves no stale menu behind.
    #[gpui::test]
    fn backspace_keeps_the_menu_honest(cx: &mut TestAppContext) {
        let (mut f, ed) = ready(cx, "select * from items where ");
        f.cx.simulate_input("nam");
        assert_eq!(menu(&mut f, &ed).1[0], "name");
        f.cx.simulate_keystrokes("backspace backspace backspace");
        let (open, items) = menu(&mut f, &ed);
        assert!(
            !open || !items.iter().any(|i| i == "name") || items[0] != "name",
            "after deleting the word the old 'name' pick must not be the one Enter takes: {items:?}"
        );
        enter(&mut f);
        f.cx.run_until_parked();
        assert_eq!(text(&mut f, &ed), "select * from items where");
    }

    /// Typing an alias and pressing Enter starts a new line; no keyword
    /// sneaks in (before the fix: `items i` + Enter wrote `items in`).
    #[gpui::test]
    fn an_alias_then_enter_is_just_a_new_line(cx: &mut TestAppContext) {
        let (mut f, ed) = ready(cx, "select * from items ");
        f.cx.simulate_input("i");
        assert!(!menu(&mut f, &ed).0, "no menu while typing a new name");
        enter(&mut f);
        f.cx.run_until_parked();
        assert_eq!(text(&mut f, &ed), "select * from items i");
        // And the alias then works.
        f.cx.simulate_input("where i.");
        let (open, items) = menu(&mut f, &ed);
        assert!(open);
        assert_eq!(items, ["id", "name"]);
    }

    /// Accepting with the caret inside a word replaces the whole word.
    #[gpui::test]
    fn picking_inside_a_word_replaces_it(cx: &mut TestAppContext) {
        let (mut f, ed) = ready(cx, "select nme from items");
        // Caret after "n", then type "a": "na|me".
        f.cx.update(|_, cx| ed.update(cx, |e, cx| e.set_selected_range(8..8, cx)));
        f.cx.simulate_input("a");
        let (open, items) = menu(&mut f, &ed);
        assert!(open, "{items:?}");
        assert_eq!(items[0], "name");
        enter(&mut f);
        f.cx.run_until_parked();
        assert_eq!(text(&mut f, &ed), "select name from items");
    }

    /// Pasting a whole statement does not pop a menu over it.
    #[gpui::test]
    fn paste_opens_nothing(cx: &mut TestAppContext) {
        let (mut f, ed) = ready(cx, "");
        f.cx.update(|_, cx| {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                "select * from items where name".into(),
            ))
        });
        f.cx.simulate_keystrokes("ctrl-v");
        let (open, items) = menu(&mut f, &ed);
        assert!(!open, "paste must not open suggestions: {items:?}");
    }

    /// Moving the caret away (arrow keys, a click elsewhere) closes the menu,
    /// so Enter afterwards is a plain new line.
    #[gpui::test]
    fn moving_away_closes_the_menu(cx: &mut TestAppContext) {
        let (mut f, ed) = ready(cx, "select * from items where ");
        f.cx.simulate_input("na");
        assert!(menu(&mut f, &ed).0);
        f.cx.simulate_keystrokes("home");
        assert!(
            !menu(&mut f, &ed).0,
            "Home moved the caret away; the menu must close"
        );
        f.cx.simulate_keystrokes("end");
        f.cx.simulate_input("m");
        assert!(menu(&mut f, &ed).0);
        f.cx.simulate_keystrokes("left");
        let (open, _) = menu(&mut f, &ed);
        assert!(!open, "Left moved off the word end; the menu must close");
    }

    /// Typing in a string or a comment never opens it.
    #[gpui::test]
    fn quiet_in_strings(cx: &mut TestAppContext) {
        let (mut f, ed) = ready(cx, "select * from items where name = '");
        f.cx.simulate_input("na");
        assert!(!menu(&mut f, &ed).0);
    }

    #[gpui::test]
    fn quiet_in_comments(cx: &mut TestAppContext) {
        let (mut f, ed) = ready(cx, "-- ");
        f.cx.simulate_input("select na");
        assert!(!menu(&mut f, &ed).0);
    }
}

/// Bottom left of the status bar: how many databases are connected; a
/// click opens the Databases side.
#[gpui::test]
fn status_bar_counts_connected_databases(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    assert!(on_screen(&mut f, "status-connected"));
    assert!(!on_screen(&mut f, "status-cant-connect"));
    f.cx.simulate_keystrokes("ctrl-b");
    f.ws.read_with(&f.cx, |w, _| assert!(!w.show_side));
    click(&mut f, "status-connected");
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w.show_side);
        assert!(w.side_view == super::SideView::Connections);
    });
}

/// Moving a tab onto Prod asks once; Enter keeps the tab where it was,
/// the button switches it.
#[gpui::test]
fn switching_a_tab_to_prod_asks_first(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Dev);
    let (dev, prod) = f.ws.update(&mut f.cx, |w, _| {
        let mut c = ConnectionConfig::sqlite("test-prod", f.db.to_string_lossy());
        c.environment = Environment::Prod;
        c.read_only = Some(false);
        let id = c.id;
        w.store.upsert(c).unwrap();
        (w.doc.active.unwrap(), id)
    });
    f.cx.update(|window, cx| f.ws.update(cx, |w, cx| w.pick_connection(prod, window, cx)));
    f.ws.read_with(&f.cx, |w, _| {
        assert!(matches!(
            w.confirm.as_ref().map(|c| &c.action),
            Some(super::ConfirmAction::SwitchToProd(_))
        ));
        assert_eq!(w.doc.active, Some(dev));
    });
    f.cx.simulate_keystrokes("enter");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w.confirm.is_none(), "Enter closes the question");
        assert_eq!(w.doc.active, Some(dev), "Enter does not switch to Prod");
    });
    f.cx.update(|window, cx| f.ws.update(cx, |w, cx| w.pick_connection(prod, window, cx)));
    click(&mut f, "confirm-yes");
    wait(&mut f, "on prod", |w| {
        w.doc.active == Some(prod) && matches!(w.doc.conn, ConnState::Connected { .. })
    });
}

// ---- dropped connections (needs OLV_TEST_PG) ----------------------------------

/// `postgres://user:password@host:port/db` → a saved connection + its secret.
fn pg_config(url: &str) -> (ConnectionConfig, String) {
    let rest = url.trim_start_matches("postgres://");
    let (auth, hostpart) = rest.split_once('@').unwrap();
    let (user, password) = auth.split_once(':').unwrap();
    let (hostport, db) = hostpart.split_once('/').unwrap_or((hostpart, "postgres"));
    let (host, port) = hostport.split_once(':').unwrap_or((hostport, "5432"));
    let mut c = ConnectionConfig::new("lab-pg", olv_core::Engine::Postgres);
    c.host = Some(host.into());
    c.port = port.parse().ok();
    c.user = Some(user.into());
    c.database = Some(db.into());
    (c, password.into())
}

/// The server kills our session: the app reconnects by itself and offers
/// "Run again" for what did not run, and that rerun works.
#[gpui::test]
fn dropped_connection_reconnects_and_offers_run_again(cx: &mut TestAppContext) {
    let Ok(url) = std::env::var("OLV_TEST_PG") else {
        eprintln!("OLV_TEST_PG not set; skipping");
        return;
    };
    let mut f = setup(cx, Environment::Local);
    let (pg, password) = pg_config(&url);
    let secrets = Arc::new(MemorySecrets::default());
    olv_core::SecretStore::set(&*secrets, pg.id, &password).unwrap();
    let id = pg.id;
    f.ws.update(&mut f.cx, |w, _| {
        w.store.upsert(pg.clone()).unwrap();
        w.secrets = secrets.clone();
    });
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.open_connection(id, window, cx)));
    wait(&mut f, "connected", |w| {
        w.doc.active == Some(id) && matches!(w.doc.conn, ConnState::Connected { .. })
    });

    // Learn our backend's pid, then end it from a second session.
    set_sql(&mut f, "select pg_backend_pid()");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "pid", finished);
    let pid = f.ws.read_with(&f.cx, |w, cx| {
        w.doc.table.read(cx).delegate().result.rows[0][0].to_string()
    });
    crate::runtime::rt().block_on(async {
        let mut admin = olv_drivers::connect(&pg, &*secrets).await.unwrap();
        admin
            .execute(
                &format!("select pg_terminate_backend({pid})"),
                &mut olv_drivers::CollectSink::default(),
            )
            .await
            .unwrap();
    });

    set_sql(&mut f, "select 40 + 2");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "reconnected with a rerun offer", |w| {
        matches!(w.doc.conn, ConnState::Connected { .. })
            && w.doc.lost_run.as_deref() == Some(&["select 40 + 2".to_string()][..])
    });
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w
            .doc
            .messages
            .iter()
            .any(|m| m.text.contains("Connection lost")));
    });
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.run_again(window, cx)));
    wait(&mut f, "rerun finished", |w| {
        matches!(w.doc.run, RunState::Done(_))
    });
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(
            w.doc.table.read(cx).delegate().result.rows[0][0],
            olv_drivers::Value::Int(42)
        );
        assert!(w.doc.lost_run.is_none());
    });
}

/// Text, caret, panels and the connection come back after a restart.
#[gpui::test]
fn the_session_is_restored_after_a_restart(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    // A second connection, made active, so "last" differs from "first".
    let mut other = ConnectionConfig::sqlite("second-db", f.db.to_string_lossy());
    other.read_only = Some(false);
    let other_id = other.id;
    f.ws.update(&mut f.cx, |w, _| w.store.upsert(other).unwrap());
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.open_connection(other_id, window, cx)));
    wait(&mut f, "second connected", |w| {
        w.doc.active == Some(other_id) && matches!(w.doc.conn, ConnState::Connected { .. })
    });

    set_sql(&mut f, "select 1;");
    let editor = f.ws.read_with(&f.cx, |w, _| w.doc.editor.clone());
    f.cx.update(|_, cx| editor.update(cx, |e, cx| e.set_selected_range(9..9, cx)));
    f.cx.simulate_input("\nselect name from items");
    f.cx.simulate_keystrokes("ctrl-j"); // hide the output panel
    f.cx.executor().advance_clock(super::AUTOSAVE);
    f.cx.run_until_parked();

    let store = ConnectionStore::load(f._dir.path().join("connections.toml")).unwrap();
    let (again, vcx) = cx.add_window_view(|window, cx| {
        Workspace::with_store(store, Arc::new(MemorySecrets::default()), window, cx)
    });
    vcx.read(|cx| {
        let w = again.read(cx);
        assert_eq!(
            w.doc.editor.read(cx).value().to_string(),
            "select 1;\nselect name from items"
        );
        assert_eq!(
            w.doc.editor.read(cx).cursor(),
            "select 1;\nselect name from items".len()
        );
        assert!(!w.show_output);
        assert_eq!(w.doc.active, Some(other_id));
    });
}

// ---- schema browser -------------------------------------------------------------

fn detail_columns(w: &Workspace) -> Option<Vec<(String, bool)>> {
    match w.doc.expanded.get(&(None, "items".to_string()))? {
        super::Detail::Ready(d) => Some(
            d.columns
                .iter()
                .map(|c| (c.name.clone(), c.primary_key))
                .collect(),
        ),
        _ => None,
    }
}

/// Opening a table in the tree loads its columns; a DDL change reloads the
/// open table; opening it again closes it.
#[gpui::test]
fn tree_opens_a_table_to_its_columns(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "tables", |w| !w.doc.tables.is_empty());
    let items = f.ws.read_with(&f.cx, |w, _| {
        w.doc
            .tables
            .iter()
            .find(|t| t.name == "items")
            .cloned()
            .unwrap()
    });
    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| w.toggle_table(items.clone(), window, cx))
    });
    wait(&mut f, "columns", |w| detail_columns(w).is_some());
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(
            detail_columns(w).unwrap(),
            [("id".to_string(), true), ("name".to_string(), false)]
        );
    });

    set_sql(&mut f, "alter table items add column price real;");
    f.cx.simulate_keystrokes("ctrl-enter");
    f.cx.run_until_parked();
    // ALTER passes the danger guard first: Enter confirms.
    assert!(f.ws.read_with(&f.cx, |w, _| w.doc.pending.is_some()));
    f.cx.simulate_keystrokes("enter");
    wait(&mut f, "reloaded", |w| {
        detail_columns(w).is_some_and(|c| c.len() == 3)
    });

    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| w.toggle_table(items.clone(), window, cx))
    });
    f.ws.read_with(&f.cx, |w, _| assert!(w.doc.open_tables.is_empty()));
}

// ---- query history ---------------------------------------------------------------

/// What ran is kept (also on disk), searchable; a past statement opens at the
/// end of the editor without losing what is there, and runs again in place.
#[gpui::test]
fn history_keeps_what_ran(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "connected", |w| {
        matches!(w.doc.conn, ConnState::Connected { .. })
    });
    set_sql(&mut f, "select name from items;");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "select finished", finished);
    set_sql(&mut f, "select nope from items;");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "error finished", finished);

    let path = f.ws.read_with(&f.cx, |w, _| {
        let e = w.history.entries();
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].sql, "select name from items");
        assert!(e[0].ok);
        assert_eq!(e[0].rows, Some(3));
        assert_eq!(e[0].connection_name, "test-db");
        assert!(!e[1].ok, "failures are kept too");
        w.history.path().to_owned()
    });
    assert_eq!(olv_core::History::load(&path).entries().len(), 2);

    f.cx.update(|window, cx| f.ws.update(cx, |w, cx| w.show_history(window, cx)));
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w.show_side);
        assert_eq!(w.side_view, super::SideView::History);
    });

    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| {
            w.rerun_from_history("select name from items".into(), window, cx)
        })
    });
    wait(&mut f, "rerun finished", finished);
    f.ws.read_with(&f.cx, |w, _| {
        let e = w.history.entries();
        assert_eq!(e.len(), 3, "a rerun after another statement is a new entry");
        assert_eq!(e[2].sql, "select name from items");
    });

    // A second History click closes the panel.
    f.cx.update(|window, cx| f.ws.update(cx, |w, cx| w.show_history(window, cx)));
    f.ws.read_with(&f.cx, |w, _| assert!(!w.show_side));
}

// ---- tabs ---------------------------------------------------------------------------

fn tab_ids(f: &Fixture) -> Vec<Option<gpui::EntityId>> {
    f.ws.read_with(&f.cx, |w, _| {
        (0..w.tabs.len()).map(|i| w.tab_id(i)).collect()
    })
}

/// Every tab works the same: pinned ones move to the front and survive
/// "close others / to the right"; any closed tab comes back with Reopen
/// (Ctrl+Alt+T), a SQL tab with its text and connection.
#[gpui::test]
fn tabs_pin_close_others_and_reopen(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let q = f.ws.read_with(&f.cx, |w, _| w.doc.id());
    let sql = editor_text(&f);
    let t1 = open_cmd(&mut f).entity_id();
    let t2 = open_cmd(&mut f).entity_id();
    let t3 = open_cmd(&mut f).entity_id();
    assert_eq!(tab_ids(&f), [Some(q), Some(t1), Some(t2), Some(t3)]);

    f.cx.update(|_, cx| f.ws.update(cx, |w, cx| w.toggle_pin(t3, cx)));
    assert_eq!(tab_ids(&f), [Some(t3), Some(q), Some(t1), Some(t2)]);
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w.is_pinned(0));
        assert_eq!(
            w.tab_id(w.active_tab),
            Some(t3),
            "the active tab moves with its pin"
        );
    });

    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| w.close_other_tabs(Some(t1), window, cx))
    });
    assert_eq!(tab_ids(&f), [Some(t3), Some(t1)], "pinned tabs stay");
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.closed_tabs.len(), 2);
        assert_eq!(w.tab_id(w.active_tab), Some(t1));
    });

    // Reopen twice: the last terminal, then the SQL tab with its text.
    f.cx.simulate_keystrokes("ctrl-alt-t");
    f.cx.simulate_keystrokes("ctrl-alt-t");
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.tabs.len(), 4);
        assert!(w.closed_tabs.is_empty());
        assert!(w.front_is_query(), "the reopened SQL tab is in front");
        assert_eq!(w.doc.title, "Query 1");
    });
    assert_eq!(editor_text(&f), sql, "its SQL came back");
    wait(&mut f, "reconnected", |w| {
        matches!(w.doc.conn, ConnState::Connected { .. })
    });

    // From the first tab, "close to the right" leaves only pinned tabs... and
    // the tab it was asked from.
    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| w.close_tabs_to_right(Some(t3), window, cx))
    });
    assert_eq!(tab_ids(&f), [Some(t3)]);
    f.cx.update(|_, cx| f.ws.update(cx, |w, cx| w.toggle_pin(t3, cx)));
    f.ws.read_with(&f.cx, |w, _| assert!(!w.is_pinned(0)));
}

// ---- command palette ---------------------------------------------------------------

fn names(hits: Vec<usize>) -> Vec<&'static str> {
    let all = super::commands();
    hits.into_iter().map(|i| all[i].0).collect()
}

#[test]
fn palette_matches_every_word_in_any_order() {
    assert_eq!(super::palette_matches("").len(), super::commands().len());
    assert_eq!(
        names(super::palette_matches("theme")),
        ["Theme: Dusk", "Theme: Light", "Theme: Black Metal (Bathory)", "Next theme"]
    );
    assert_eq!(
        names(super::palette_matches("TAB close")),
        ["Close tab", "Reopen closed tab"]
    );
    // A name that starts with the query beats one that only contains it.
    assert_eq!(names(super::palette_matches("new"))[0], "New connection");
    assert!(super::palette_matches("zzz").is_empty());
}

fn palette_type(f: &mut Fixture, text: &str) {
    let input =
        f.ws.read_with(&f.cx, |w, _| w.palette.as_ref().unwrap().input.clone());
    f.cx.update(|window, cx| input.update(cx, |s, cx| s.set_value(text.to_owned(), window, cx)));
    f.cx.run_until_parked();
}

/// "Edit connection" in the palette opens the dialog on the active one.
#[gpui::test]
fn palette_edits_the_active_connection(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let active =
        f.ws.read_with(&f.cx, |w, _| w.doc.active)
            .expect("one is active");
    f.cx.simulate_keystrokes("ctrl-shift-p");
    palette_type(&mut f, "edit conn");
    f.cx.simulate_keystrokes("enter");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w.palette.is_none());
        assert_eq!(w.form.as_ref().expect("dialog open").editing, Some(active));
    });
}

/// Ctrl+Shift+P opens it; Enter runs the picked command where focus was;
/// Esc closes it.
#[gpui::test]
fn palette_runs_commands(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "connected", |w| {
        matches!(w.doc.conn, ConnState::Connected { .. })
    });
    set_sql(&mut f, "select name from items;");

    f.cx.simulate_keystrokes("ctrl-shift-p");
    assert!(f.ws.read_with(&f.cx, |w, _| w.palette.is_some()));
    palette_type(&mut f, "run statement");
    f.cx.simulate_keystrokes("enter");
    f.cx.run_until_parked();
    assert!(f.ws.read_with(&f.cx, |w, _| w.palette.is_none()));
    wait(&mut f, "ran from the palette", finished);
    assert_eq!(rows(&f), 3);

    // Arrows move the pick; Esc closes without running anything.
    f.cx.simulate_keystrokes("ctrl-shift-p");
    f.cx.run_until_parked();
    assert!(f.ws.read_with(&f.cx, |w, _| w.palette.is_some()));
    palette_type(&mut f, "tab");
    f.cx.simulate_keystrokes("down");
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.palette.as_ref().unwrap().selected, 1)
    });
    f.cx.simulate_keystrokes("escape");
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w.palette.is_none());
        assert_eq!(w.tabs.len(), 1);
    });
    // Focus goes back where it was, so shortcuts keep working.
    let editor = f.ws.read_with(&f.cx, |w, _| w.doc.editor.clone());
    f.cx.update(|window, cx| {
        assert!(gpui::Focusable::focus_handle(editor.read(cx), cx).is_focused(window))
    });

    f.cx.simulate_keystrokes("f1");
    palette_type(&mut f, "history");
    f.cx.simulate_keystrokes("enter");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.side_view, super::SideView::History);
        assert!(w.show_side);
    });
}

// ---- value viewer ------------------------------------------------------------------

fn emit(f: &mut Fixture, ev: gpui_kit::component::table::TableEvent) {
    let table = f.ws.read_with(&f.cx, |w, _| w.doc.table.clone());
    f.cx.update(|_, cx| table.update(cx, |_, cx| cx.emit(ev)));
    f.cx.run_until_parked();
}

/// Double-click opens a cell in full; the viewer follows the selection,
/// picks JSON for JSON, and Copy takes the whole value.
#[gpui::test]
fn value_viewer_shows_a_cell_in_full(cx: &mut TestAppContext) {
    use crate::value_view::Mode;
    use gpui_kit::component::table::TableEvent;
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "connected", |w| {
        matches!(w.doc.conn, ConnState::Connected { .. })
    });
    set_sql(
        &mut f,
        r#"select name, '{"tags":["a","b"],"n":1}' as meta from items order by id;"#,
    );
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "rows", finished);

    emit(
        &mut f,
        TableEvent::DoubleClickedCell(1, crate::grid::grid_col(0)),
    );
    f.ws.read_with(&f.cx, |w, _| {
        let p = w.doc.value_panel.as_ref().expect("viewer open");
        assert_eq!((p.row, p.col, p.mode), (1, 0, Mode::Text));
    });

    emit(&mut f, TableEvent::SelectCell(2, crate::grid::grid_col(1)));
    f.ws.read_with(&f.cx, |w, _| {
        let p = w.doc.value_panel.as_ref().unwrap();
        assert_eq!((p.row, p.col, p.mode), (2, 1, Mode::Json));
    });

    f.cx.update(|_, cx| f.ws.update(cx, |w, cx| w.copy_value(cx)));
    let copied =
        f.cx.update(|_, cx| cx.read_from_clipboard().and_then(|c| c.text()));
    assert_eq!(
        copied.as_deref(),
        Some("{\n  \"tags\": [\n    \"a\",\n    \"b\"\n  ],\n  \"n\": 1\n}")
    );

    // The palette command closes it again.
    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| {
            w.show_value(&crate::actions::ShowValue, window, cx)
        })
    });
    assert!(f.ws.read_with(&f.cx, |w, _| w.doc.value_panel.is_none()));
}

// ---- export --------------------------------------------------------------------------

#[test]
fn export_names_come_from_the_query() {
    assert_eq!(
        super::source_table("select * from orders where x = 1").as_deref(),
        Some("orders")
    );
    assert_eq!(
        super::source_table("SELECT a FROM \"Sales\".\"Order Items\";").as_deref(),
        Some("Sales.Order Items")
    );
    assert_eq!(super::source_table("select * from (select 1) t"), None);
    assert_eq!(super::source_table("select 1"), None);
    assert_eq!(super::thousands(1234567), "1,234,567");
    assert_eq!(super::thousands(999), "999");
}

fn export_done(w: &Workspace) -> bool {
    !matches!(
        w.export_job,
        Some(super::ExportJob {
            state: super::ExportState::Running,
            ..
        })
    )
}

/// Export runs the grid's query again on its own connection and streams
/// it to the file; writes are refused; cancel leaves no file behind.
#[gpui::test]
fn export_streams_rows_to_a_file(cx: &mut TestAppContext) {
    use super::ExportKind;
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "connected", |w| {
        matches!(w.doc.conn, ConnState::Connected { .. })
    });
    set_sql(&mut f, "select id, name from items order by id;");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "rows", finished);

    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("items.csv");
    let path = out.clone();
    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| {
            w.start_export(ExportKind::Csv, path, window, cx)
        })
    });
    wait(&mut f, "export", export_done);
    f.ws.read_with(&f.cx, |w, _| {
        assert!(matches!(
            w.export_job.as_ref().unwrap().state,
            super::ExportState::Done { rows: 3, .. }
        ));
    });
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "id,name\r\n1,a\r\n2,b\r\n3,c\r\n"
    );
    assert!(!dir.path().join("items.csv.part").exists());

    // SQL INSERTs name the source table.
    let sql_out = dir.path().join("items.sql");
    let path = sql_out.clone();
    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| {
            w.start_export(ExportKind::Sql, path, window, cx)
        })
    });
    wait(&mut f, "sql export", export_done);
    assert!(std::fs::read_to_string(&sql_out)
        .unwrap()
        .starts_with("INSERT INTO items (id, name) VALUES (1, 'a');\n"));

    // A write is never re-run by Export.
    f.ws.update(&mut f.cx, |w, _| {
        w.doc.result_sql = Some("delete from items".into())
    });
    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| {
            w.export_job = None;
            w.start_export(ExportKind::Csv, dir.path().join("no.csv"), window, cx)
        })
    });
    f.ws.read_with(&f.cx, |w, _| assert!(w.export_job.is_none()));
    assert_eq!(count_items(&f), 3);

    // Cancel: no file, no leftover part.
    f.ws.update(&mut f.cx, |w, _| {
        w.doc.result_sql = Some(
            "with recursive n(x) as (select 1 union all select x + 1 from n where x < 2000000) select x from n"
                .into(),
        )
    });
    let big = dir.path().join("big.json");
    let path = big.clone();
    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| {
            w.start_export(ExportKind::Json, path, window, cx);
            w.cancel_export(cx);
        })
    });
    wait(&mut f, "cancelled", |w| w.export_job.is_none());
    assert!(!big.exists());
    assert!(!dir.path().join("big.json.part").exists());
}

// ---- result tabs ----------------------------------------------------------------------

/// Run all keeps one result per statement that returns rows; switching
/// shows each again, and Export follows the shown one.
#[gpui::test]
fn run_all_keeps_a_result_per_statement(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "connected", |w| {
        matches!(w.doc.conn, ConnState::Connected { .. })
    });
    set_sql(
        &mut f,
        "select id from items;\nupdate items set name = name where id = 1;\nselect name from items where id < 3;\nselect 1 as x;",
    );
    f.cx.simulate_keystrokes("ctrl-shift-enter");
    wait(&mut f, "all ran", |w| {
        matches!(w.doc.run, RunState::Done(_)) && w.doc.result_tabs.len() == 3
    });
    f.ws.read_with(&f.cx, |w, _| {
        let names: Vec<_> = w.doc.result_tabs.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["items", "items", "result"]);
        assert_eq!(w.doc.shown_result, 2, "the last result shows first");
    });
    assert_eq!(rows(&f), 1);

    f.ws.update(&mut f.cx, |w, cx| w.show_result(0, cx));
    assert_eq!(rows(&f), 3);
    f.ws.update(&mut f.cx, |w, cx| w.show_result(1, cx));
    assert_eq!(rows(&f), 2);
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(w.result_tab_rows(0, cx), 3);
        assert_eq!(w.result_tab_rows(2, cx), 1);
        assert_eq!(
            w.doc.result_sql.as_deref(),
            Some("select name from items where id < 3")
        );
    });
}

/// Dragged panel sizes are saved and come back after a restart.
#[gpui::test]
fn panel_sizes_survive_a_restart(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    f.ws.update(&mut f.cx, |w, cx| {
        w.panel_resized(Some(333.), Some(5000.), cx)
    });
    let path = f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.output_height, 900., "kept inside its range");
        w.session_path.clone()
    });
    let saved = olv_core::SessionState::load(&path);
    assert_eq!(saved.side_width, Some(333.));
    assert_eq!(saved.output_height, Some(900.));
}

// ---- user actions shared by journey tests ---------------------------------------------

/// Clicks the element tagged `debug_selector(sel)`, like the mouse would.
/// Fails if it is not on screen (hidden things cannot be clicked).
fn click(f: &mut Fixture, sel: &'static str) {
    f.cx.run_until_parked();
    scroll_dialog_to(f, sel);
    let b =
        f.cx.debug_bounds(sel)
            .unwrap_or_else(|| panic!("{sel} is not on screen"));
    f.cx.simulate_click(b.center(), gpui::Modifiers::none());
    f.cx.run_until_parked();
}

/// The connection dialog scrolls inside: wheel it, as a person would,
/// until `sel` sits between its header and its footer.
fn scroll_dialog_to(f: &mut Fixture, sel: &'static str) {
    for _ in 0..16 {
        let (Some(head), Some(foot), Some(b)) = (
            f.cx.debug_bounds("form-close"),
            f.cx.debug_bounds("form-save"),
            f.cx.debug_bounds(sel),
        ) else {
            return;
        };
        let (top, bottom) = (head.origin.y + head.size.height, foot.origin.y - gpui::px(8.));
        let below = b.origin.y + b.size.height > bottom;
        let above = b.origin.y < top;
        // The footer's own buttons and the header need no scrolling.
        if !(below || above) || b.origin.y >= foot.origin.y - gpui::px(2.) && sel.starts_with("form-")
            && matches!(sel, "form-save" | "form-cancel" | "form-test" | "form-close")
        {
            return;
        }
        let dy = if below { -120. } else { 120. };
        let at = gpui::point(b.origin.x + gpui::px(4.), top + gpui::px(40.));
        f.cx.simulate_event(gpui::ScrollWheelEvent {
            position: at,
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(dy))),
            ..Default::default()
        });
        f.cx.run_until_parked();
    }
}

fn on_screen(f: &mut Fixture, sel: &'static str) -> bool {
    f.cx.run_until_parked();
    f.cx.debug_bounds(sel).is_some()
}

fn input_text(
    f: &Fixture,
    pick: impl Fn(&super::ConnectionForm) -> &Entity<gpui_kit::component::input::InputState>,
) -> String {
    f.ws.read_with(&f.cx, |w, cx| {
        pick(w.form.as_ref().expect("dialog open"))
            .read(cx)
            .value()
            .to_string()
    })
}

fn connection_count(f: &Fixture) -> usize {
    f.ws.read_with(&f.cx, |w, _| w.store.all().len())
}

// ---- new connection dialog ------------------------------------------------------------

/// Ctrl+N, paste a URL, every labelled field fills in; Esc closes without
/// saving and the caret goes back to the editor.
#[gpui::test]
fn pasting_a_url_fills_the_dialog(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let before = connection_count(&f);
    f.cx.simulate_keystrokes("ctrl-n");
    assert!(on_screen(&mut f, "form-save"), "the dialog shows");
    f.cx.simulate_input("postgres://app:s3cr%40t@db.lan:6543/shop");
    f.cx.run_until_parked();
    assert_eq!(input_text(&f, |f| &f.host), "db.lan");
    assert_eq!(input_text(&f, |f| &f.port), "6543");
    assert_eq!(input_text(&f, |f| &f.database), "shop");
    assert_eq!(input_text(&f, |f| &f.user), "app");
    assert_eq!(input_text(&f, |f| &f.password), "s3cr@t");

    f.cx.simulate_keystrokes("escape");
    f.cx.run_until_parked();
    assert!(!on_screen(&mut f, "form-save"), "Esc closes it");
    assert_eq!(connection_count(&f), before, "nothing saved");
    assert!(editor_has_focus(&mut f), "the caret is back in the editor");
}

/// While the dialog is open, nothing behind it takes the mouse: a stray
/// click on the editor must not pull the caret out of the dialog (the
/// next keys would land in the SQL), and must not lose what was typed.
#[gpui::test]
fn clicks_behind_the_dialog_do_nothing(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    f.cx.simulate_keystrokes("ctrl-n");
    f.cx.simulate_input("db.lan");
    f.cx.run_until_parked();
    let editor = f.cx.debug_bounds("editor").expect("editor");
    let dialog = f.cx.debug_bounds("conn-dialog").expect("dialog");
    // A point on the editor that the dialog does not cover.
    let spot = gpui::point(
        editor.origin.x + gpui::px(8.),
        editor.origin.y + gpui::px(8.),
    );
    assert!(
        !dialog.contains(&spot),
        "test needs a spot outside the dialog"
    );
    f.cx.simulate_mouse_down(spot, gpui::MouseButton::Left, gpui::Modifiers::none());
    f.cx.simulate_mouse_up(spot, gpui::MouseButton::Left, gpui::Modifiers::none());
    f.cx.run_until_parked();
    assert!(on_screen(&mut f, "form-save"), "the dialog stays");
    assert!(
        !editor_has_focus(&mut f),
        "the editor did not take the caret"
    );
    f.cx.simulate_input("x");
    f.cx.run_until_parked();
    assert_eq!(
        input_text(&f, |f| &f.url),
        "db.lanx",
        "typing still goes to the dialog"
    );
}

/// The empty Name field shows the name the connection will get, and
/// keeps up as the user types the host and database.
#[gpui::test]
fn the_name_hint_follows_the_fields(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    f.cx.simulate_keystrokes("ctrl-n");
    f.cx.run_until_parked();
    let hint = |f: &Fixture| {
        f.ws.read_with(&f.cx, |w, cx| {
            let form = w.form.as_ref().expect("dialog open");
            form.name.read(cx).presentation().placeholder().to_string()
        })
    };
    assert_eq!(hint(&f), "postgres on localhost");
    f.cx.simulate_input("mysql://root@10.0.0.9/shop");
    f.cx.run_until_parked();
    assert_eq!(hint(&f), "shop on 10.0.0.9");
    click(&mut f, "eng-sqlite");
    assert_eq!(hint(&f), "Named after the file if left empty");
}

fn editor_has_focus(f: &mut Fixture) -> bool {
    let editor = f.ws.read_with(&f.cx, |w, _| w.doc.editor.clone());
    f.cx.update(|window, cx| gpui::Focusable::focus_handle(editor.read(cx), cx).is_focused(window))
}

/// A SQLite URL switches the engine; Name left empty gets a sensible name;
/// Enter saves and connects.
#[gpui::test]
fn enter_saves_and_connects_with_a_default_name(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let file = f._dir.path().join("orders.sqlite");
    f.cx.simulate_keystrokes("ctrl-n");
    f.cx.simulate_input(&format!(
        "sqlite:///{}",
        file.display().to_string().replace('\\', "/")
    ));
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.form.as_ref().unwrap().engine, olv_core::Engine::Sqlite)
    });
    assert!(on_screen(&mut f, "form-save"));
    f.cx.simulate_keystrokes("enter");
    wait(&mut f, "connected to the new file", |w| {
        w.form.is_none()
            && matches!(w.doc.conn, ConnState::Connected { .. })
            && w.active_config().is_some_and(|c| c.name == "orders.sqlite")
    });
}

/// Saving with a missing field keeps the dialog open and says what to fix.
#[gpui::test]
fn the_dialog_says_what_is_missing(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let before = connection_count(&f);
    f.cx.simulate_keystrokes("ctrl-n");
    click(&mut f, "eng-sqlite");
    click(&mut f, "form-save");
    f.ws.read_with(&f.cx, |w, _| {
        let form = w.form.as_ref().expect("still open");
        assert_eq!(form.error.as_deref(), Some("Enter the SQLite file path."));
    });
    click(&mut f, "eng-pg");
    f.ws.read_with(&f.cx, |w, _| {
        assert!(
            w.form.as_ref().unwrap().error.is_none(),
            "a new choice clears the old complaint"
        )
    });
    let port =
        f.ws.read_with(&f.cx, |w, _| w.form.as_ref().unwrap().port.clone());
    f.cx.update(|window, cx| port.update(cx, |s, cx| s.set_value("54x2".to_owned(), window, cx)));
    click(&mut f, "form-save");
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(
            w.form.as_ref().unwrap().error.as_deref(),
            Some("The port is a number from 1 to 65535.")
        );
    });
    click(&mut f, "form-close");
    assert!(!on_screen(&mut f, "form-save"));
    assert_eq!(connection_count(&f), before);
}

/// Test connection reports success or the server's reason, and saves nothing.
#[gpui::test]
fn test_connection_reports_without_saving(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let before = connection_count(&f);
    let db = f.db.display().to_string().replace('\\', "/");
    f.cx.simulate_keystrokes("ctrl-n");
    f.cx.simulate_input(&format!("sqlite:///{db}"));
    click(&mut f, "form-test");
    wait(
        &mut f,
        "test passed",
        |w| matches!(&w.form.as_ref().unwrap().test, ConnTest::Ok(m) if m.starts_with("Connected")),
    );

    let path =
        f.ws.read_with(&f.cx, |w, _| w.form.as_ref().unwrap().path.clone());
    f.cx.update(|window, cx| {
        path.update(cx, |s, cx| {
            s.set_value("Z:/no/such/dir/x.db".to_owned(), window, cx)
        })
    });
    click(&mut f, "form-test");
    wait(&mut f, "test failed", |w| {
        matches!(&w.form.as_ref().unwrap().test, ConnTest::Failed(_))
    });
    click(&mut f, "form-cancel");
    assert_eq!(connection_count(&f), before, "testing never saves");
}

/// A test result says something about the values it used: typing in a
/// field clears it, and a result for older values is dropped.
#[gpui::test]
fn editing_a_field_clears_the_test_result(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    f.cx.simulate_keystrokes("ctrl-n");
    // Port 1 on this PC: refused at once, offline.
    f.cx.simulate_input("postgres://app@127.0.0.1:1/shop");
    let test = |f: &Fixture| {
        f.ws.read_with(&f.cx, |w, _| {
            matches!(w.form.as_ref().unwrap().test, ConnTest::Idle)
        })
    };
    for field in [
        |f: &crate::workspace::ConnectionForm| f.host.clone(),
        |f: &crate::workspace::ConnectionForm| f.password.clone(),
    ] {
        click(&mut f, "form-test");
        wait(&mut f, "test failed", |w| {
            matches!(&w.form.as_ref().unwrap().test, ConnTest::Failed(_))
        });
        let input =
            f.ws.read_with(&f.cx, |w, _| field(w.form.as_ref().unwrap()));
        f.cx.update(|window, cx| input.update(cx, |s, cx| s.focus(window, cx)));
        f.cx.simulate_input("9");
        f.cx.run_until_parked();
        assert!(test(&f), "an edit clears the result");
    }
    click(&mut f, "form-cancel");
}

// ---- Security (TLS) in the dialog -----------------------------------------------------

fn form_tls(f: &Fixture) -> olv_core::TlsMode {
    f.ws.read_with(&f.cx, |w, _| w.form.as_ref().expect("dialog open").tls_mode)
}

/// A pasted URL's `sslmode` and CA file fill Security; a click changes the
/// mode; Save keeps both in the connection (the path, not the file).
#[gpui::test]
fn security_fills_from_a_url_and_is_saved(cx: &mut TestAppContext) {
    use olv_core::TlsMode;
    let mut f = setup(cx, Environment::Local);
    let ca = f._dir.path().join("corp-ca.pem");
    std::fs::write(&ca, "-----BEGIN CERTIFICATE-----\n").unwrap();
    let ca = ca.display().to_string().replace('\\', "/");
    f.cx.simulate_keystrokes("ctrl-n");
    // Port 1 on this PC: the connect after Save fails at once, offline.
    f.cx.simulate_input(&format!(
        "postgres://app@127.0.0.1:1/shop?sslmode=verify-full&sslrootcert={ca}"
    ));
    f.cx.run_until_parked();
    assert_eq!(form_tls(&f), TlsMode::VerifyFull);
    assert_eq!(input_text(&f, |f| &f.ca_file), ca);
    assert!(on_screen(&mut f, "tls-verify-full"));
    click(&mut f, "tls-verify-ca");
    assert_eq!(form_tls(&f), TlsMode::VerifyCa);
    click(&mut f, "form-save");
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w.form.is_none(), "saved");
        let c = w
            .store
            .all()
            .iter()
            .find(|c| c.name == "shop on 127.0.0.1")
            .unwrap();
        let tls = c.tls.clone().expect("security saved");
        assert_eq!(tls.mode, TlsMode::VerifyCa);
        assert_eq!(tls.ca_file.as_deref(), Some(ca.as_str()));
    });
}

/// Prod checks certificates by default; once the user picks a mode, the
/// environment no longer changes it. SQLite has no Security row.
#[gpui::test]
fn prod_checks_certificates_unless_the_user_chose(cx: &mut TestAppContext) {
    use olv_core::TlsMode;
    let mut f = setup(cx, Environment::Local);
    f.cx.simulate_keystrokes("ctrl-n");
    f.cx.run_until_parked();
    assert_eq!(form_tls(&f), TlsMode::Prefer);
    click(&mut f, "env-Prod");
    assert_eq!(form_tls(&f), TlsMode::VerifyFull);
    click(&mut f, "env-Dev");
    assert_eq!(form_tls(&f), TlsMode::Prefer);
    click(&mut f, "tls-require");
    click(&mut f, "env-Prod");
    assert_eq!(form_tls(&f), TlsMode::Require, "the user's pick stays");
    click(&mut f, "eng-sqlite");
    assert!(!on_screen(&mut f, "tls-require"), "files have no TLS");
    click(&mut f, "eng-mysql");
    assert!(on_screen(&mut f, "tls-require"));
}

/// SQL Server has a Security row now: no client certificate fields (it
/// signs in by password), Off says the sign-in stays encrypted, and a
/// connection saved before the row shows what it did then.
#[gpui::test]
fn sql_server_has_a_security_row(cx: &mut TestAppContext) {
    use olv_core::{Engine, TlsMode};
    let mut f = setup(cx, Environment::Local);
    f.cx.simulate_keystrokes("ctrl-n");
    f.cx.run_until_parked();
    click(&mut f, "eng-mssql");
    assert!(on_screen(&mut f, "tls-verify-ca"));
    click(&mut f, "tls-require");
    assert!(!on_screen(&mut f, "tls-files"), "no client certificate");
    click(&mut f, "tls-off");
    f.ws.read_with(&f.cx, |w, _| {
        let form = w.form.as_ref().unwrap();
        assert!(TlsMode::Off
            .explain_for(form.engine)
            .starts_with("Only the sign-in is encrypted"));
    });
    click(&mut f, "form-cancel");
    // Saved before the row: Require on this PC, Verify full elsewhere.
    for (host, want) in [
        ("localhost", TlsMode::Require),
        ("db.corp", TlsMode::VerifyFull),
    ] {
        let mut ms = ConnectionConfig::new("ms", Engine::SqlServer);
        ms.host = Some(host.into());
        let id = ms.id;
        f.ws.update(&mut f.cx, |w, _| w.store.upsert(ms).unwrap());
        let ws = f.ws.clone();
        f.cx.update(|window, cx| ws.update(cx, |w, cx| w.edit_connection(id, window, cx)));
        f.cx.run_until_parked();
        assert_eq!(form_tls(&f), want, "{host}");
        click(&mut f, "form-cancel");
    }
}

/// ClickHouse has a Security row too: no client certificate fields, Off
/// warns that the password travels in clear text, and one saved before
/// shows Prefer on this PC, Verify full elsewhere.
#[gpui::test]
fn clickhouse_has_a_security_row(cx: &mut TestAppContext) {
    use olv_core::{Engine, TlsMode};
    let mut f = setup(cx, Environment::Local);
    f.cx.simulate_keystrokes("ctrl-n");
    f.cx.run_until_parked();
    click(&mut f, "eng-ch");
    assert!(on_screen(&mut f, "tls-verify-full"));
    click(&mut f, "tls-require");
    assert!(!on_screen(&mut f, "tls-files"), "no client certificate");
    assert!(TlsMode::Off
        .explain_for(Engine::ClickHouse)
        .contains("password and the data cross the network in clear text"));
    click(&mut f, "form-cancel");
    for (host, want) in [
        ("localhost", TlsMode::Prefer),
        ("ch.corp", TlsMode::VerifyFull),
    ] {
        let mut ch = ConnectionConfig::new("ch", Engine::ClickHouse);
        ch.host = Some(host.into());
        let id = ch.id;
        f.ws.update(&mut f.cx, |w, _| w.store.upsert(ch).unwrap());
        let ws = f.ws.clone();
        f.cx.update(|window, cx| ws.update(cx, |w, cx| w.edit_connection(id, window, cx)));
        f.cx.run_until_parked();
        assert_eq!(form_tls(&f), want, "{host}");
        click(&mut f, "form-cancel");
    }
}

/// Browse… fills a file field from the system's file picker: the CA file,
/// and the SQLite file (whose name then becomes the Name hint). Cancelling
/// the picker changes nothing.
#[gpui::test]
fn browse_fills_the_file_fields(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let ca = f._dir.path().join("corp-ca.pem");
    f.cx.simulate_keystrokes("ctrl-n");
    f.cx.run_until_parked();
    click(&mut f, "tls-verify-full");
    assert!(on_screen(&mut f, "browse-ca"));
    // Below the fold of the test window: what its button runs.
    let browse_ca = |f: &mut Fixture| {
        let ws = f.ws.clone();
        f.cx.update(|window, cx| {
            ws.update(cx, |w, cx| {
                let ca = w.form.as_ref().unwrap().ca_file.clone();
                w.browse_into(ca, window, cx)
            })
        });
        f.cx.run_until_parked();
    };
    browse_ca(&mut f);
    assert!(f.cx.did_prompt_for_paths());
    let picked = ca.clone();
    f.cx.simulate_path_prompt_response(move |o| {
        assert!(o.files && !o.directories && !o.multiple);
        Some(vec![picked])
    });
    f.cx.run_until_parked();
    assert_eq!(input_text(&f, |f| &f.ca_file), ca.display().to_string());
    browse_ca(&mut f);
    f.cx.simulate_path_prompt_response(|_| None);
    f.cx.run_until_parked();
    assert_eq!(
        input_text(&f, |f| &f.ca_file),
        ca.display().to_string(),
        "cancel keeps it"
    );

    click(&mut f, "eng-sqlite");
    click(&mut f, "browse-path");
    let db = f._dir.path().join("shop.sqlite");
    let picked = db.clone();
    f.cx.simulate_path_prompt_response(move |_| Some(vec![picked]));
    f.cx.run_until_parked();
    assert_eq!(input_text(&f, |f| &f.path), db.display().to_string());
    f.ws.read_with(&f.cx, |w, cx| {
        let hint = w
            .form
            .as_ref()
            .unwrap()
            .name
            .read(cx)
            .presentation()
            .placeholder()
            .to_string();
        assert!(hint.contains("shop"), "{hint}");
    });
    click(&mut f, "form-cancel");
}

/// File mistakes are said in the dialog, before any connect.
#[gpui::test]
fn the_dialog_checks_the_tls_files(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let before = connection_count(&f);
    f.cx.simulate_keystrokes("ctrl-n");
    f.cx.simulate_input("postgres://app@127.0.0.1:1/shop?sslmode=require&sslcert=me.pem");
    click(&mut f, "form-save");
    let error = |f: &Fixture| {
        f.ws.read_with(&f.cx, |w, _| w.form.as_ref().unwrap().error.clone())
    };
    assert_eq!(
        error(&f).as_deref(),
        Some("A client certificate needs both files: the certificate and its key.")
    );
    let (cert, ca) = f.ws.read_with(&f.cx, |w, _| {
        let form = w.form.as_ref().unwrap();
        (form.cert_file.clone(), form.ca_file.clone())
    });
    f.cx.update(|window, cx| cert.update(cx, |s, cx| s.set_value(String::new(), window, cx)));
    click(&mut f, "tls-verify-full");
    f.cx.update(|window, cx| {
        ca.update(cx, |s, cx| {
            s.set_value("Z:/nowhere/ca.pem".to_owned(), window, cx)
        })
    });
    click(&mut f, "form-save");
    assert_eq!(
        error(&f).as_deref(),
        Some("There is no CA file at Z:/nowhere/ca.pem.")
    );
    // Off hides the files and ignores them.
    click(&mut f, "tls-off");
    assert!(!on_screen(&mut f, "tls-files"), "no file fields when off");
    click(&mut f, "form-cancel");
    assert_eq!(connection_count(&f), before);
}

/// Against the TLS lab (`OLV_TEST_PG_TLS`): Verify full with the lab's CA
/// connects and the status bar says TLS; Test connection says it too.
#[gpui::test]
fn the_status_bar_says_tls(cx: &mut TestAppContext) {
    let Ok(url) = std::env::var("OLV_TEST_PG_TLS") else {
        eprintln!("OLV_TEST_PG_TLS not set; skipping");
        return;
    };
    let mut f = setup(cx, Environment::Local);
    let (mut pg, password) = pg_config(&url);
    let ca = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tls-lab/ca.crt");
    pg.tls = Some(olv_core::TlsSettings {
        mode: olv_core::TlsMode::VerifyFull,
        ca_file: Some(ca.to_string_lossy().into_owned()),
        ..Default::default()
    });
    let secrets = Arc::new(MemorySecrets::default());
    olv_core::SecretStore::set(&*secrets, pg.id, &password).unwrap();
    let id = pg.id;
    f.ws.update(&mut f.cx, |w, _| {
        w.store.upsert(pg.clone()).unwrap();
        w.secrets = secrets.clone();
    });
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.connect(id, window, cx)));
    wait(&mut f, "connected", |w| {
        matches!(w.doc.conn, ConnState::Connected { .. })
    });
    f.ws.read_with(&f.cx, |w, _| {
        let ConnState::Connected { transport, .. } = &w.doc.conn else {
            unreachable!()
        };
        assert_eq!(*transport, olv_drivers::Transport::Tls { verified: true });
    });
    assert!(on_screen(&mut f, "status-tls"));

    // The same in the dialog's Test connection.
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.edit_connection(id, window, cx)));
    f.cx.run_until_parked();
    assert_eq!(
        form_tls(&f),
        olv_core::TlsMode::VerifyFull,
        "the saved mode shows"
    );
    click(&mut f, "form-test");
    wait(
        &mut f,
        "test passed",
        |w| matches!(&w.form.as_ref().unwrap().test, ConnTest::Ok(m) if m.contains("· TLS ·")),
    );
}

/// Editing a saved MySQL connection shows MySQL's hints, not PostgreSQL's
/// (the URL hint said postgres://…:5432 and the database hint "postgres").
#[gpui::test]
fn the_edit_dialog_shows_the_engines_own_hints(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let my = ConnectionConfig::new("shop", olv_core::Engine::Mysql);
    let id = my.id;
    f.ws.update(&mut f.cx, |w, _| w.store.upsert(my).unwrap());
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.edit_connection(id, window, cx)));
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, cx| {
        let form = w.form.as_ref().unwrap();
        let hint = |e: &Entity<gpui_kit::component::input::InputState>| {
            e.read(cx).presentation().placeholder().to_string()
        };
        assert!(
            hint(&form.url).starts_with("mysql://"),
            "{}",
            hint(&form.url)
        );
        assert_ne!(hint(&form.database), "postgres");
        assert_ne!(hint(&form.user), "postgres");
    });
}

/// MySQL is encrypted by default now: "TLS, not verified" in the status
/// bar. Verify full against a server whose certificate it made for itself
/// says why it refuses, in the dialog. Needs `OLV_TEST_MYSQL`.
#[gpui::test]
fn mysql_uses_tls_and_says_when_it_cannot_check(cx: &mut TestAppContext) {
    let Ok(url) = std::env::var("OLV_TEST_MYSQL") else {
        eprintln!("OLV_TEST_MYSQL not set; skipping");
        return;
    };
    let (mut my, password) = pg_config(&url.replacen("mysql://", "postgres://", 1));
    my.engine = olv_core::Engine::Mysql;
    my.name = "lab-mysql".into();
    my.database = None;
    let secrets = Arc::new(MemorySecrets::default());
    olv_core::SecretStore::set(&*secrets, my.id, &password).unwrap();
    let id = my.id;
    let mut f = setup(cx, Environment::Local);
    f.ws.update(&mut f.cx, |w, _| {
        w.store.upsert(my).unwrap();
        w.secrets = secrets;
    });
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.connect(id, window, cx)));
    wait(&mut f, "connected", |w| {
        matches!(
            w.doc.conn,
            ConnState::Connected { .. } | ConnState::Failed(_)
        )
    });
    f.ws.read_with(&f.cx, |w, _| match &w.doc.conn {
        ConnState::Connected { transport, .. } => {
            assert_eq!(*transport, olv_drivers::Transport::Tls { verified: false })
        }
        ConnState::Failed(e) => panic!("{e}"),
        _ => panic!("not connected"),
    });
    assert!(on_screen(&mut f, "status-tls"), "the status bar says so");

    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.edit_connection(id, window, cx)));
    f.cx.run_until_parked();
    click(&mut f, "tls-verify-full");
    click(&mut f, "form-test");
    wait(&mut f, "test failed", |w| {
        matches!(&w.form.as_ref().unwrap().test, ConnTest::Failed(_))
    });
    f.ws.read_with(&f.cx, |w, _| {
        let ConnTest::Failed(m) = &w.form.as_ref().unwrap().test else {
            unreachable!()
        };
        assert!(m.contains("not signed by a CA this PC trusts"), "{m}");
    });
}

// ---- SQL tabs: many editors, each on its own connection --------------------------------

/// A second SQLite database next to the fixture's, saved as a connection.
fn add_sqlite(f: &mut Fixture, name: &str) -> uuid::Uuid {
    let path = f._dir.path().join(format!("{name}.sqlite"));
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "create table things (id integer primary key, label text);
         insert into things (label) values ('x'), ('y');",
    )
    .unwrap();
    drop(conn);
    let mut c = ConnectionConfig::sqlite(name, path.to_string_lossy());
    c.read_only = Some(false);
    let id = c.id;
    f.ws.update(&mut f.cx, |w, cx| {
        w.store.upsert(c).unwrap();
        cx.notify();
    });
    f.cx.run_until_parked();
    id
}

fn query_tab_count(f: &Fixture) -> usize {
    f.ws.read_with(&f.cx, |w, _| w.query_docs().count())
}

fn front_connection(f: &Fixture) -> Option<String> {
    f.ws.read_with(&f.cx, |w, _| w.active_config().map(|c| c.name.clone()))
}

/// Puts the pointer over `s`, so its hover buttons show.
fn hover(f: &mut Fixture, s: &'static str) {
    f.cx.run_until_parked();
    let at = f.cx.debug_bounds(s).unwrap_or_else(|| panic!("{s} is not on screen")).center();
    f.cx.simulate_mouse_move(at, None, gpui::Modifiers::none());
    f.cx.run_until_parked();
}

fn right_click(f: &mut Fixture, s: &'static str) {
    f.cx.run_until_parked();
    let b =
        f.cx.debug_bounds(s)
            .unwrap_or_else(|| panic!("{s} is not on screen"));
    let at = b.center();
    f.cx.simulate_mouse_down(at, gpui::MouseButton::Right, gpui::Modifiers::none());
    f.cx.simulate_mouse_up(at, gpui::MouseButton::Right, gpui::Modifiers::none());
    f.cx.run_until_parked();
}

/// Ctrl+T opens a blank SQL tab on the same database, with its own session;
/// the first tab keeps its SQL.
#[gpui::test]
fn ctrl_t_opens_another_sql_editor(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let first_sql = editor_text(&f);
    f.cx.simulate_keystrokes("ctrl-t");
    wait(&mut f, "second tab connected", |w| {
        matches!(w.doc.conn, ConnState::Connected { .. })
    });
    assert_eq!(query_tab_count(&f), 2);
    assert_eq!(editor_text(&f), "", "the new tab starts empty");
    assert_eq!(front_connection(&f).as_deref(), Some("test-db"));
    f.ws.read_with(&f.cx, |w, _| assert_eq!(w.doc.title, "Query 2"));
    assert!(editor_has_focus(&mut f), "ready to type");

    click(&mut f, "tab-0");
    assert_eq!(
        editor_text(&f),
        first_sql,
        "the first tab still has its SQL"
    );
}

/// "+" on the tab bar offers both kinds of tab.
#[gpui::test]
fn plus_offers_sql_editor_and_terminal(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    click(&mut f, "new-tab");
    f.cx.simulate_keystrokes("down enter");
    f.cx.run_until_parked();
    assert_eq!(query_tab_count(&f), 2, "first item: New SQL editor");

    click(&mut f, "new-tab");
    f.cx.simulate_keystrokes("down down enter");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.tabs.len(), 3);
        assert!(!w.front_is_query(), "second item: New terminal");
    });
}

/// Right-click a connection > Open SQL editor: a new tab on it; the tab
/// that was in front keeps its SQL and its own connection.
#[gpui::test]
fn open_sql_editor_from_the_tree_opens_a_new_tab(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    add_sqlite(&mut f, "warehouse");
    let first_sql = editor_text(&f);
    click(&mut f, "conn-picker");
    right_click(&mut f, "conn-warehouse");
    f.cx.simulate_keystrokes("down enter");
    wait(&mut f, "warehouse connected", |w| {
        matches!(w.doc.conn, ConnState::Connected { .. })
    });
    assert_eq!(query_tab_count(&f), 2);
    assert_eq!(front_connection(&f).as_deref(), Some("warehouse"));

    click(&mut f, "tab-0");
    assert_eq!(editor_text(&f), first_sql);
    assert_eq!(front_connection(&f).as_deref(), Some("test-db"));
    f.ws.read_with(&f.cx, |w, _| {
        assert!(
            matches!(w.doc.conn, ConnState::Connected { .. }),
            "still connected"
        );
        let ids: Vec<_> = w.store.all().iter().map(|c| c.id).collect();
        assert!(
            ids.iter().all(|id| w.is_open(*id)),
            "both connections open at once"
        );
    });
}

/// The mouse path through a row's right-click menu: the menu draws outside
/// the connection list, so pressing it must not close the list (which
/// took the menu with it, and Edit… never opened). A plain click outside
/// still closes the list; running an item closes it too.
#[gpui::test]
fn the_lists_right_click_menu_works_with_the_mouse(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    add_sqlite(&mut f, "warehouse");
    click(&mut f, "conn-picker");
    right_click(&mut f, "conn-warehouse");
    assert!(crate::menu_state::menu_open(), "the menu is open");
    let list = f.cx.debug_bounds("switcher").expect("list open");
    // Below the list, where the lower menu items draw.
    let below = gpui::point(
        list.origin.x + gpui::px(40.),
        list.origin.y + list.size.height + gpui::px(30.),
    );
    f.cx.simulate_mouse_down(below, gpui::MouseButton::Left, gpui::Modifiers::none());
    f.cx.run_until_parked();
    assert!(
        on_screen(&mut f, "switcher"),
        "a press on the menu keeps the list"
    );
    f.cx.simulate_mouse_up(below, gpui::MouseButton::Left, gpui::Modifiers::none());
    f.cx.simulate_keystrokes("escape");
    f.cx.run_until_parked();

    // Edit… from the menu (keys reach the same item the mouse would):
    // the dialog opens and the list closes.
    right_click(&mut f, "conn-warehouse");
    f.cx.simulate_keystrokes("up up enter");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(
            w.form.as_ref().and_then(|f| f.editing),
            w.store
                .all()
                .iter()
                .find(|c| c.name == "warehouse")
                .map(|c| c.id)
        );
    });
    assert!(!on_screen(&mut f, "switcher"), "the list closed");
    click(&mut f, "form-cancel");

    // No menu: a click outside closes the list.
    click(&mut f, "conn-picker");
    let editor = f.cx.debug_bounds("editor").expect("editor");
    f.cx.simulate_click(editor.center(), gpui::Modifiers::none());
    f.cx.run_until_parked();
    assert!(!on_screen(&mut f, "switcher"));
}

/// The side lists every database. Opening one no tab uses reads its
/// tables without touching any tab; its "+" opens a new query on it.
#[gpui::test]
fn the_side_tree_browses_any_database(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    add_sqlite(&mut f, "warehouse");
    assert!(on_screen(&mut f, "db-test-db"));
    assert!(on_screen(&mut f, "tbl-items"), "the front tab's database starts open");
    click(&mut f, "db-warehouse");
    wait(&mut f, "warehouse tables", |w| {
        w.side_browse
            .values()
            .any(|b| matches!(b, super::sidebar::Browse::Ready { .. }))
    });
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.query_docs().count(), 1, "no tab opened");
        assert_eq!(w.active_config().unwrap().name, "test-db", "the tab still runs on test-db");
    });
    let id = f.ws.read_with(&f.cx, |w, _| {
        w.store.all().iter().find(|c| c.name == "warehouse").unwrap().id
    });
    f.cx.update(|window, cx| f.ws.update(cx, |w, cx| w.open_query_tab(Some(id), "", window, cx)));
    wait(&mut f, "warehouse tab", |w| {
        matches!(w.doc.conn, ConnState::Connected { .. }) && w.query_docs().count() == 2
    });
    assert_eq!(front_connection(&f).as_deref(), Some("warehouse"));
}

/// A query keeps running in its tab while the user works in another, and
/// its rows land in its own grid.
#[gpui::test]
fn a_run_lands_in_the_tab_that_started_it(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    set_sql(
        &mut f,
        "with recursive n(i) as (select 1 union all select i + 1 from n where i < 300000) select count(*) as c from n;",
    );
    f.cx.simulate_keystrokes("ctrl-enter");
    f.cx.simulate_keystrokes("ctrl-t");
    f.ws.read_with(&f.cx, |w, _| assert_eq!(w.active_tab, 1));
    wait(&mut f, "first tab finished in the background", |w| {
        w.parked.iter().any(|d| matches!(d.run, RunState::Done(_)))
    });
    assert_eq!(rows(&f), 0, "the new tab's grid stays empty");
    click(&mut f, "tab-0");
    assert_eq!(rows(&f), 1, "the count arrived in the first tab");
}

/// A tab with an open transaction cannot be closed by accident.
#[gpui::test]
fn closing_a_tab_in_a_transaction_is_refused(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    f.ws.update(&mut f.cx, |w, _| w.doc.commit_mode = CommitMode::Manual);
    set_sql(&mut f, "update items set name = 'z' where id = 1;");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "in a transaction", |w| w.doc.tx_open && finished(w));
    f.cx.simulate_keystrokes("ctrl-w");
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.query_docs().count(), 1, "still open");
        assert!(w
            .doc
            .messages
            .last()
            .unwrap()
            .text
            .contains("Commit or roll back"));
    });
}

/// Closing every tab shows a way back; nothing crashes on Ctrl+Tab.
#[gpui::test]
fn closing_every_tab_offers_a_new_one(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    f.cx.simulate_keystrokes("ctrl-w");
    f.ws.read_with(&f.cx, |w, _| assert!(w.tabs.is_empty()));
    assert!(on_screen(&mut f, "empty-new-sql"));
    f.cx.simulate_keystrokes("ctrl-tab");
    click(&mut f, "empty-new-sql");
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.tabs.len(), 1);
        assert!(w.front_is_query());
    });
}

/// Every SQL tab, with its SQL and connection, comes back after a restart;
/// only the front one connects straight away.
#[gpui::test]
fn sql_tabs_come_back_after_a_restart(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let wh = add_sqlite(&mut f, "warehouse");
    set_sql(&mut f, "select 1;");
    f.ws.update_in(&mut f.cx, |w, window, cx| w.open_sql_for(wh, window, cx));
    set_sql(&mut f, "select * from things;");
    click(&mut f, "tab-0");
    f.ws.update(&mut f.cx, |w, cx| w.save_session(cx));
    let store_path = f.ws.read_with(&f.cx, |w, _| w.store.path().to_path_buf());

    let store = ConnectionStore::load(store_path).unwrap();
    let (ws2, cx2) = cx.add_window_view(|window, cx| {
        Workspace::with_store(store, Arc::new(MemorySecrets::default()), window, cx)
    });
    cx2.run_until_parked();
    ws2.read_with(cx2, |w, cx| {
        let tabs: Vec<_> = w
            .query_docs()
            .map(|d| (d.title.clone(), d.editor.read(cx).value().to_string()))
            .collect();
        assert_eq!(
            tabs,
            [
                ("Query 1".to_owned(), "select 1;".to_owned()),
                ("Query 2".to_owned(), "select * from things;".to_owned())
            ]
        );
        assert_eq!(w.active_tab, 0);
        assert_eq!(w.parked[0].want, Some(wh), "connects when first shown");
    });
}

// ---- journeys: what a user does with the mouse, and the same by keys --------------

fn show_output(f: &Fixture) -> bool {
    f.ws.read_with(&f.cx, |w, _| w.show_output)
}

fn result_tab_count(f: &Fixture) -> usize {
    f.ws.read_with(&f.cx, |w, _| w.doc.result_tabs.len())
}

/// The toolbar picker points this tab at another connection; no new tab.
#[gpui::test]
fn the_picker_points_this_tab_at_another_connection(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    add_sqlite(&mut f, "warehouse");
    click(&mut f, "conn-picker");
    // The list starts on test-db (in use); the next one is warehouse.
    f.cx.simulate_keystrokes("down enter");
    wait(&mut f, "warehouse connected", |w| {
        w.active_config().is_some_and(|c| c.name == "warehouse")
            && matches!(w.doc.conn, ConnState::Connected { .. })
    });
    assert_eq!(query_tab_count(&f), 1, "the same tab, not a new one");
}

/// Run and Run all by mouse; each result chip shows its own rows.
#[gpui::test]
fn run_and_run_all_with_the_mouse(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    set_sql(&mut f, "select * from items;\nselect 1 as one;");
    click(&mut f, "run");
    wait(&mut f, "first statement ran", finished);
    assert_eq!(rows(&f), 3, "Run runs the statement under the caret");

    click(&mut f, "run-script");
    wait(&mut f, "both ran", |w| {
        finished(w) && w.doc.result_tabs.len() == 2
    });
    assert_eq!(rows(&f), 1, "the last result shows first");
    click(&mut f, "result-0");
    assert_eq!(rows(&f), 3, "the first chip brings back the first result");
    click(&mut f, "result-1");
    assert_eq!(rows(&f), 1);
    assert_eq!(result_tab_count(&f), 2);
}

/// A runaway query stops with the Cancel button and with the key, and the
/// tab still runs the next query.
#[gpui::test]
fn cancel_stops_a_long_query_by_button_and_by_key(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let long = "with recursive c(x) as (select 1 union all select x + 1 from c \
                where x < 2000000000) select count(*) from c;";
    for by_key in [false, true] {
        set_sql(&mut f, long);
        click(&mut f, "run");
        wait(&mut f, "running", |w| {
            matches!(w.doc.run, RunState::Running { .. })
        });
        // Columns asked for meanwhile wait for the query, and say so.
        f.ws.read_with(&f.cx, |w, _| {
            assert_eq!(w.loading_columns_text(), "Waiting for the running query…");
        });
        if by_key {
            f.cx.simulate_keystrokes("ctrl-.");
        } else {
            click(&mut f, "cancel");
        }
        wait(&mut f, "stopped", finished);
        f.ws.read_with(&f.cx, |w, _| {
            assert!(
                matches!(w.doc.run, RunState::Failed(_)),
                "cancelled, not finished"
            );
            assert_eq!(w.loading_columns_text(), "Loading columns…");
        });
    }
    set_sql(&mut f, "select * from items;");
    click(&mut f, "run");
    wait(&mut f, "ran after cancel", finished);
    assert_eq!(rows(&f), 3, "the session still works");
}

/// A big paste stops wrapping long lines before it lands (wrapping made a
/// 3 MB paste freeze the window for 3 s), says so, and the script still
/// splits into every statement. Cut back to a small script, it wraps again.
#[gpui::test]
fn a_big_script_stops_wrapping_and_stays_whole(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let big: String = (0..3000)
        .map(|i| format!("insert into items (name) values ('row {i}; with a semicolon and some more words to make it longer');\n"))
        .collect();
    assert!(big.len() > super::NO_WRAP_ABOVE);
    click(&mut f, "editor");
    f.cx.simulate_keystrokes("ctrl-a");
    f.cx.update(|_, cx| cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(big.clone())));
    f.cx.simulate_keystrokes("ctrl-v");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, cx| {
        assert!(w.doc.wrap_off, "wrapping switched off for the paste");
        assert_eq!(w.doc.editor.read(cx).value().len(), big.len());
        let note = w.status_note.clone().unwrap_or_default().to_string();
        assert!(note.contains("Big script"), "{note}");
    });
    assert_eq!(olv_sql::split(&editor_text(&f)).len(), 3000);

    // Select all and type over it, as a user would.
    f.cx.simulate_keystrokes("ctrl-a s e l e c t space 1");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| assert!(!w.doc.wrap_off, "small again: wraps"));
}

/// A script says, when it ends, how many statements ran and how long it
/// took (the footer shows only its last statement); a stop says where.
#[gpui::test]
fn a_script_reports_how_much_ran(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    set_sql(
        &mut f,
        "insert into items (name) values ('d'); select 1; select count(*) from items;",
    );
    f.cx.simulate_keystrokes("ctrl-shift-enter");
    wait(&mut f, "ran", |w| {
        w.doc
            .messages
            .iter()
            .any(|m| m.text.starts_with("Ran 3 statements in "))
    });
    set_sql(&mut f, "select 1; select * from no_such_table; select 2;");
    f.cx.simulate_keystrokes("ctrl-shift-enter");
    wait(&mut f, "stopped", |w| {
        w.doc
            .messages
            .iter()
            .any(|m| m.text.starts_with("Stopped at statement 2 of 3 in "))
    });
}

/// SQL pasted from a web page often ends in a non-breaking space. Fuzzing
/// (S3) found it turned into a backwards statement range and Run all
/// crashed the app; Ctrl+Enter on the blank tail did the same.
#[gpui::test]
fn a_pasted_non_breaking_space_does_not_crash(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    set_sql(&mut f, "select * from items;\u{a0}\u{3000}");
    f.cx.simulate_keystrokes("ctrl-shift-enter");
    wait(&mut f, "ran", |w| {
        w.doc
            .messages
            .iter()
            .any(|m| m.text.starts_with("Ran 1 statement"))
            || (w.doc.log.len() == 1 && finished(w))
    });
    assert_eq!(rows(&f), 3);
    f.cx.simulate_keystrokes("ctrl-end ctrl-enter");
    wait(&mut f, "ran again", |w| w.doc.log.len() == 2 && finished(w));
    assert_eq!(rows(&f), 3);
}

/// The confirm banner for a long script lists the first statements and
/// says how many more would run.
#[gpui::test]
fn the_risk_banner_counts_the_rest_of_a_script(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    set_sql(
        &mut f,
        "delete from items; select 1; select 2; select 3; select 4; select 5;",
    );
    f.cx.simulate_keystrokes("ctrl-shift-enter");
    f.cx.run_until_parked();
    assert!(on_screen(&mut f, "danger-more"));
    f.cx.simulate_keystrokes("escape");
}

/// The panel hides with its button and comes back with the key.
#[gpui::test]
fn hide_output_by_button_and_bring_it_back_by_key(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    assert!(show_output(&f));
    click(&mut f, "hide-output");
    assert!(!show_output(&f));
    f.cx.simulate_keystrokes("ctrl-j");
    f.cx.run_until_parked();
    assert!(show_output(&f));
}

/// The ✕ on the active tab closes it; the other tab comes to the front.
#[gpui::test]
fn close_the_active_tab_with_its_x(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    f.cx.simulate_keystrokes("ctrl-t");
    f.cx.run_until_parked();
    assert_eq!(query_tab_count(&f), 2);
    let active = f.ws.read_with(&f.cx, |w, _| w.active_tab);
    let sel: &'static str = if active == 1 {
        "close-tab-1"
    } else {
        "close-tab-0"
    };
    click(&mut f, sel);
    assert_eq!(query_tab_count(&f), 1);
    assert_eq!(front_connection(&f).as_deref(), Some("test-db"));
}

/// Commit mode from the toolbar; the status bar flags manual mode and
/// switches it back.
#[gpui::test]
fn commit_mode_from_toolbar_and_status_bar(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    assert!(
        !on_screen(&mut f, "status-commit-mode"),
        "auto-commit is not flagged"
    );
    click(&mut f, "commit-mode");
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.doc.commit_mode, CommitMode::Manual)
    });
    assert!(
        on_screen(&mut f, "status-commit-mode"),
        "manual mode is flagged"
    );
    click(&mut f, "status-commit-mode");
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.doc.commit_mode, CommitMode::Auto)
    });
    assert!(!on_screen(&mut f, "status-commit-mode"));
}

/// History: a row click opens the SQL in a new tab on the connection it ran
/// on (not run); run-again runs it in the current tab.
#[gpui::test]
fn history_row_opens_and_run_again_runs(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    set_sql(&mut f, "select name from items where id = 2;");
    click(&mut f, "run");
    wait(&mut f, "ran", finished);
    set_sql(&mut f, "");
    click(&mut f, "act-history");
    let runs = f.ws.read_with(&f.cx, |w, _| w.history.entries().len());
    click(&mut f, "hist-0");
    wait(&mut f, "new tab connected", |w| {
        w.query_docs().count() == 2 && matches!(w.doc.conn, ConnState::Connected { .. })
    });
    assert_eq!(editor_text(&f), "select name from items where id = 2;");
    assert_eq!(front_connection(&f).as_deref(), Some("test-db"));
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.history.entries().len(), runs, "opening ran nothing")
    });
    set_sql(&mut f, "select 1;");
    click(&mut f, "run");
    wait(&mut f, "ran", finished);
    // The panel is still open.
    // Newest first: hist-1 is the items query. Its run button shows on hover.
    assert!(
        !on_screen(&mut f, "hist-run-1"),
        "hidden until the row is hovered"
    );
    let row = f.cx.debug_bounds("hist-1").expect("row").center();
    f.cx.simulate_mouse_move(row, None, gpui::Modifiers::none());
    f.cx.run_until_parked();
    click(&mut f, "hist-run-1");
    wait(&mut f, "ran again", finished);
    assert_eq!(rows(&f), 1);
    f.ws.read_with(&f.cx, |w, cx| {
        let r = &w.doc.table.read(cx).delegate().result;
        assert_eq!(r.columns[0].name, "name", "it ran the history query");
    });
}

/// The "+" in the Connections header opens the dialog, like Ctrl+N.
#[gpui::test]
fn plus_in_the_tree_opens_the_dialog(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    click(&mut f, "conn-picker");
    click(&mut f, "switcher-new");
    assert!(on_screen(&mut f, "form-save"));
    click(&mut f, "form-cancel");
    assert!(!on_screen(&mut f, "form-save"));
}

/// In manual mode the Commit and Rollback buttons show with an open
/// transaction and do what they say.
#[gpui::test]
fn commit_and_rollback_with_the_mouse(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    assert!(
        !on_screen(&mut f, "commit"),
        "no transaction, no Commit button"
    );
    click(&mut f, "commit-mode");
    set_sql(&mut f, "insert into items (name) values ('x')");
    click(&mut f, "run");
    wait(&mut f, "insert in a transaction", |w| {
        finished(w) && w.doc.tx_open
    });
    click(&mut f, "rollback");
    wait(&mut f, "rolled back", |w| !w.doc.tx_open);
    assert_eq!(count_items(&f), 3);
    assert!(
        !on_screen(&mut f, "commit"),
        "buttons go with the transaction"
    );

    click(&mut f, "run");
    wait(&mut f, "insert in a transaction", |w| {
        finished(w) && w.doc.tx_open
    });
    click(&mut f, "commit");
    wait(&mut f, "committed", |w| !w.doc.tx_open);
    assert_eq!(count_items(&f), 4);
}

/// Manual commit: the first write fails. The BEGIN it sent is rolled back
/// at once, so no transaction sits there broken and unseen, and the next
/// write starts cleanly.
#[gpui::test]
fn a_failed_first_write_leaves_no_transaction(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    click(&mut f, "commit-mode");
    set_sql(&mut f, "insert into nope (name) values ('x')");
    click(&mut f, "run");
    wait(&mut f, "failed", |w| matches!(w.doc.run, RunState::Failed(_)));
    assert!(f.ws.read_with(&f.cx, |w, _| !w.doc.tx_open));
    assert!(!on_screen(&mut f, "rollback"), "nothing to roll back");

    set_sql(&mut f, "insert into items (name) values ('y')");
    click(&mut f, "run");
    wait(&mut f, "insert in a new transaction", |w| finished(w) && w.doc.tx_open);
    click(&mut f, "commit");
    wait(&mut f, "committed", |w| !w.doc.tx_open);
    assert_eq!(count_items(&f), 4);
}

/// A failure inside an open transaction undoes only itself: the earlier
/// change still waits for Commit, and the panel says so.
#[gpui::test]
fn a_failure_in_a_transaction_keeps_the_earlier_work(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    click(&mut f, "commit-mode");
    set_sql(&mut f, "insert into items (name) values ('x')");
    click(&mut f, "run");
    wait(&mut f, "insert in a transaction", |w| finished(w) && w.doc.tx_open);
    set_sql(&mut f, "insert into nope (name) values ('y')");
    click(&mut f, "run");
    wait(&mut f, "failed", |w| matches!(w.doc.run, RunState::Failed(_)));
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w.doc.tx_open, "the transaction stays open");
        assert_eq!(w.doc.tx_statements, 1);
    });
    assert!(on_screen(&mut f, "tx-kept"));
    click(&mut f, "commit");
    wait(&mut f, "committed", |w| !w.doc.tx_open);
    assert_eq!(count_items(&f), 4, "the first insert was kept");
}

/// Prod forces nothing: a new connection's safety switches start off and
/// are saved as set. A connection saved before the switches shows what it
/// did then (Prod: all on), and the user can turn them off.
#[gpui::test]
fn safety_switches_are_the_users_choice(cx: &mut TestAppContext) {
    use olv_core::{CommitMode, Engine};
    let mut f = setup(cx, Environment::Local);
    f.cx.simulate_keystrokes("ctrl-n");
    f.cx.run_until_parked();
    click(&mut f, "env-Prod");
    let switches = |f: &Fixture| {
        f.ws.read_with(&f.cx, |w, _| {
            let form = w.form.as_ref().unwrap();
            (form.read_only, form.manual_commit, form.confirm_by_name)
        })
    };
    assert_eq!(switches(&f), (false, false, false), "Prod turns nothing on");
    click(&mut f, "form-manual-commit");
    assert_eq!(switches(&f), (false, true, false));
    click(&mut f, "eng-ch");
    assert!(!on_screen(&mut f, "form-manual-commit"), "no transactions there");
    assert!(on_screen(&mut f, "form-read-only"));
    click(&mut f, "form-cancel");

    let mut old = ConnectionConfig::new("old-prod", Engine::Postgres);
    old.environment = Environment::Prod;
    old.host = Some("db.corp".into());
    let id = old.id;
    f.ws.update(&mut f.cx, |w, _| w.store.upsert(old).unwrap());
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.edit_connection(id, window, cx)));
    f.cx.run_until_parked();
    assert_eq!(switches(&f), (true, true, true), "saved before: as it was");
    click(&mut f, "form-read-only");
    click(&mut f, "form-manual-commit");
    click(&mut f, "form-confirm-name");
    click(&mut f, "form-save");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        let c = w.store.get(id).expect("saved");
        assert!(!c.is_read_only());
        assert_eq!(c.commit_mode(), CommitMode::Auto);
        assert!(!c.confirms_by_name());
    });
}

/// A database with thousands of tables: the tree builds only the rows on
/// screen (it used to build every one on every frame, and lagged), and
/// scrolling reaches the last table.
#[gpui::test]
fn a_huge_tree_builds_only_what_is_on_screen(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let conn = rusqlite::Connection::open(&f.db).unwrap();
    let mut sql = String::from("begin;");
    for i in 0..3000 {
        sql.push_str(&format!("create table t_{i:04} (id integer);"));
    }
    sql.push_str("commit;");
    conn.execute_batch(&sql).unwrap();
    drop(conn);
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.refresh_tables(window, cx)));
    wait(&mut f, "tables read", |w| w.doc.tables.len() > 3000);

    let rows = |f: &mut Fixture| {
        f.cx.run_until_parked();
        (0..3000)
            .filter(|i| {
                let sel: &'static str = Box::leak(format!("tbl-t_{i:04}").into_boxed_str());
                f.cx.debug_bounds(sel).is_some()
            })
            .count()
    };
    let built = rows(&mut f);
    assert!(built > 5 && built < 120, "built {built} table rows of 3000");
    assert!(on_screen(&mut f, "tbl-t_0000"));
    assert!(!on_screen(&mut f, "tbl-t_2999"));

    let list = f.cx.debug_bounds("schema-scroll").expect("the tree");
    for _ in 0..40 {
        f.cx.simulate_event(gpui::ScrollWheelEvent {
            position: list.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(-4000.))),
            ..Default::default()
        });
        f.cx.run_until_parked();
    }
    assert!(on_screen(&mut f, "tbl-t_2999"), "the end is reachable");
    assert!(!on_screen(&mut f, "tbl-t_0000"));

    // A find from down there starts at the top of its matches.
    let ws = f.ws.clone();
    f.cx.update(|window, cx| {
        ws.update(cx, |w, cx| {
            w.schema_filter.update(cx, |s, cx| s.set_value("t_00", window, cx))
        })
    });
    assert!(on_screen(&mut f, "tbl-t_0000"), "the first match is in sight");
}

/// Ctrl+Tab goes round the tabs; the all-tabs menu jumps to one.
#[gpui::test]
fn switch_tabs_by_key_and_by_the_all_tabs_menu(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    f.cx.simulate_keystrokes("ctrl-t ctrl-t");
    f.cx.run_until_parked();
    let active = |f: &Fixture| f.ws.read_with(&f.cx, |w, _| w.active_tab);
    let start = active(&f);
    f.cx.simulate_keystrokes("ctrl-tab");
    f.cx.run_until_parked();
    assert_eq!(active(&f), (start + 1) % 3);
    f.cx.simulate_keystrokes("ctrl-tab ctrl-tab");
    f.cx.run_until_parked();
    assert_eq!(active(&f), start, "round and back");

    // The full list shows only once tabs are out of sight.
    assert!(!on_screen(&mut f, "all-tabs"), "three tabs fit: no list");
    for _ in 0..30 {
        f.cx.simulate_keystrokes("ctrl-t");
    }
    f.cx.run_until_parked();
    click(&mut f, "all-tabs");
    f.cx.simulate_keystrokes("down enter");
    f.cx.run_until_parked();
    assert_eq!(active(&f), 0, "the first entry is the first tab");
}

/// History search: words in any order narrow the list.
#[gpui::test]
fn history_search_narrows_the_list(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    for sql in [
        "select name from items;",
        "select count(*) from items;",
        "select 1;",
    ] {
        set_sql(&mut f, sql);
        click(&mut f, "run");
        wait(&mut f, "ran", finished);
    }
    click(&mut f, "act-history");
    assert!(on_screen(&mut f, "hist-2"), "all three listed");
    let search = f.ws.read_with(&f.cx, |w, _| w.history_search.clone());
    f.cx.update(|window, cx| search.update(cx, |s, cx| s.focus(window, cx)));
    f.cx.simulate_input("items count");
    f.cx.run_until_parked();
    assert!(on_screen(&mut f, "hist-0"));
    assert!(!on_screen(&mut f, "hist-1"), "only the count query matches");
}

// ---- edit, delete, dialog frame (bug reports 2026-12-15) -------------------

/// Right-click a connection, Edit: the dialog comes back filled, its kind is
/// fixed, and saving keeps the same connection (same id, tabs still on it).
#[gpui::test]
fn connections_can_be_edited_in_place(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let id = f.ws.read_with(&f.cx, |w, _| w.doc.active.unwrap());
    let before = connection_count(&f);
    click(&mut f, "conn-picker");
    right_click(&mut f, "conn-test-db");
    // Last two items: Edit…, Delete….
    f.cx.simulate_keystrokes("up up enter");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        let form = w.form.as_ref().expect("edit dialog open");
        assert_eq!(form.editing, Some(id));
        assert_eq!(form.engine, olv_core::Engine::Sqlite);
    });
    assert_eq!(input_text(&f, |f| &f.name), "test-db");
    assert_eq!(input_text(&f, |f| &f.path), f.db.to_string_lossy());
    // Another kind cannot be picked for a saved connection.
    click(&mut f, "eng-pg");
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.form.as_ref().unwrap().engine, olv_core::Engine::Sqlite)
    });
    let name =
        f.ws.read_with(&f.cx, |w, _| w.form.as_ref().unwrap().name.clone());
    f.cx.update(|window, cx| {
        name.update(cx, |s, cx| s.set_value("main db".to_owned(), window, cx))
    });
    click(&mut f, "form-save");
    wait(&mut f, "reconnected after the edit", |w| {
        w.form.is_none() && matches!(w.doc.conn, ConnState::Connected { .. })
    });
    assert_eq!(connection_count(&f), before);
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.store.get(id).unwrap().name, "main db");
        assert_eq!(w.doc.active, Some(id));
        // Settings the dialog does not show survive.
        assert_eq!(w.store.get(id).unwrap().read_only, Some(false));
    });
}

/// Delete asks first (Esc keeps it), then forgets the connection; the tab
/// that used it stays, without a connection.
#[gpui::test]
fn deleting_a_connection_asks_first(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let id = f.ws.read_with(&f.cx, |w, _| w.doc.active.unwrap());
    let host = ConnectionConfig::ssh("bastion", "192.0.2.1", "ops");
    let host_id = host.id;
    let mut db = ConnectionConfig::new("behind", olv_core::Engine::Postgres);
    db.via = Some(host_id);
    f.ws.update(&mut f.cx, |w, _| {
        w.store.upsert(host).unwrap();
        w.store.upsert(db).unwrap();
    });
    // What leans on an SSH host is named in the question.
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.ask_delete_connection(host_id, window, cx)));
    let msg =
        f.ws.read_with(&f.cx, |w, _| w.confirm.as_ref().unwrap().message.clone());
    assert!(msg.contains("1 database goes through it"), "{msg}");
    f.cx.simulate_keystrokes("escape");
    assert!(!on_screen(&mut f, "confirm-dialog"));
    assert!(f.ws.read_with(&f.cx, |w, _| w.store.get(host_id).is_some()));

    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.ask_delete_connection(id, window, cx)));
    assert!(on_screen(&mut f, "confirm-dialog"));
    click(&mut f, "confirm-yes");
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w.store.get(id).is_none());
        assert_eq!(w.doc.active, None);
        assert!(w.confirm.is_none());
    });
}

/// The connection dialog sits in the middle of the window and keeps one
/// height whichever kind is picked.
#[gpui::test]
fn the_connection_dialog_is_centred_and_steady(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let view = f.cx.update(|w, _| w.viewport_size());
    f.cx.simulate_keystrokes("ctrl-n");
    let first = f.cx.debug_bounds("conn-dialog").expect("dialog drawn");
    let centre = first.center();
    assert!(
        (centre.y - view.height / 2.).abs() < gpui::px(2.)
            && (centre.x - view.width / 2.).abs() < gpui::px(2.),
        "dialog centre {centre:?}, window {view:?}"
    );
    for kind in [
        "eng-mysql",
        "eng-mssql",
        "eng-ch",
        "eng-sqlite",
        "eng-ssh",
        "eng-pg",
    ] {
        click(&mut f, kind);
        let b = f.cx.debug_bounds("conn-dialog").unwrap();
        assert_eq!(
            b.size.height, first.size.height,
            "{kind} changed the height"
        );
    }
}

/// Each engine starts from its own port, user and database: a new MySQL or
/// SQL Server connection must not try a database called `postgres`. A
/// database the user typed survives switching.
#[gpui::test]
fn picking_an_engine_fills_its_own_defaults(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    f.cx.simulate_keystrokes("ctrl-n");
    f.cx.run_until_parked();
    let form = |f: &mut Fixture| {
        f.ws.read_with(&f.cx, |w, cx| {
            let fm = w.form.as_ref().unwrap();
            let v = |e: &gpui::Entity<gpui_kit::component::input::InputState>| {
                e.read(cx).value().to_string()
            };
            (v(&fm.port), v(&fm.user), v(&fm.database))
        })
    };
    click(&mut f, "eng-mssql");
    let (port, user, db) = form(&mut f);
    assert_eq!(
        (port.as_str(), user.as_str(), db.as_str()),
        ("1433", "sa", "")
    );
    click(&mut f, "eng-mysql");
    let (port, user, db) = form(&mut f);
    assert_eq!(
        (port.as_str(), user.as_str(), db.as_str()),
        ("3306", "root", "")
    );
    click(&mut f, "eng-ch");
    let (port, user, db) = form(&mut f);
    assert_eq!(
        (port.as_str(), user.as_str(), db.as_str()),
        ("8123", "default", "")
    );
    click(&mut f, "eng-pg");
    assert_eq!(form(&mut f).2, "postgres");
    // Typed by the user: kept.
    f.ws.update_in(&mut f.cx, |w, window, cx| {
        let db = w.form.as_ref().unwrap().database.clone();
        super::set_input(&db, "orders", window, cx);
    });
    click(&mut f, "eng-mssql");
    assert_eq!(form(&mut f).2, "orders");
}

/// Hiding the results panel leaves a way back on screen, not only Ctrl+J.
#[gpui::test]
fn hidden_results_come_back_from_the_footer(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    assert!(!on_screen(&mut f, "show-output"));
    click(&mut f, "hide-output");
    assert!(!show_output(&f));
    click(&mut f, "show-output");
    assert!(show_output(&f));
    assert!(!on_screen(&mut f, "show-output"));
}

/// Buttons show the hand cursor; a disabled one shows the arrow.
#[test]
fn buttons_show_the_hand_unless_disabled() {
    use super::ButtonOff;
    use gpui_kit::Styled;
    let mut on = super::button("x");
    assert_eq!(
        on.style().mouse_cursor,
        Some(gpui::CursorStyle::PointingHand)
    );
    let mut off = super::button("y").off(true);
    assert_eq!(off.style().mouse_cursor, Some(gpui::CursorStyle::Arrow));
}

// ---- switcher and schema tree (design B, 2026-12-15) ------------------------

/// The card opens the switcher; typing narrows it, arrows move, Enter opens
/// the highlighted connection, Esc closes without changing anything.
#[gpui::test]
fn the_switcher_finds_and_opens_a_connection(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    add_sqlite(&mut f, "warehouse");
    add_sqlite(&mut f, "archive");
    click(&mut f, "conn-picker");
    assert!(on_screen(&mut f, "switcher"));
    // Starts on the connection in use.
    let at = f.ws.read_with(&f.cx, |w, cx| {
        let items = w.switcher_items(cx);
        items[w.switcher.as_ref().unwrap().highlight].name.clone()
    });
    assert_eq!(at, "test-db");
    f.cx.simulate_keystrokes("escape");
    assert!(!on_screen(&mut f, "switcher"));
    assert_eq!(front_connection(&f).as_deref(), Some("test-db"));

    click(&mut f, "conn-picker");
    f.cx.simulate_input("ware");
    f.cx.run_until_parked();
    let names = f.ws.read_with(&f.cx, |w, cx| {
        w.switcher_items(cx)
            .iter()
            .map(|c| c.name.clone())
            .collect::<Vec<_>>()
    });
    assert_eq!(names, ["warehouse"]);
    f.cx.simulate_keystrokes("enter");
    wait(&mut f, "warehouse open", |w| {
        w.switcher.is_none()
            && w.active_config().is_some_and(|c| c.name == "warehouse")
            && matches!(w.doc.conn, ConnState::Connected { .. })
    });
}

fn items_table(f: &Fixture) -> olv_drivers::TableRef {
    f.ws.read_with(&f.cx, |w, _| {
        w.doc
            .tables
            .iter()
            .find(|t| t.name == "items")
            .cloned()
            .unwrap()
    })
}

/// A click on a table selects it and runs nothing; the chevron opens it to
/// its columns; a double-click on a column puts its name at the caret.
#[gpui::test]
fn clicking_the_tree_never_runs_sql(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "tables", |w| !w.doc.tables.is_empty());
    let before = editor_text(&f);
    let runs = f.ws.read_with(&f.cx, |w, _| w.doc.log.len());
    click(&mut f, "tbl-items");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.doc.log.len(), runs, "a click ran SQL");
        assert_eq!(w.doc.selected_table, Some((None, "items".to_string())));
        assert!(w.doc.open_tables.is_empty(), "a click does not open it");
    });
    assert_eq!(editor_text(&f), before);

    click(&mut f, "tbl-open-items");
    wait(&mut f, "columns", |w| detail_columns(w).is_some());
    assert!(on_screen(&mut f, "col-items-name"));
    // Double-click the column: its name goes in at the caret.
    let b = f.cx.debug_bounds("col-items-name").unwrap();
    f.cx.simulate_event(gpui::MouseDownEvent {
        position: b.center(),
        button: gpui::MouseButton::Left,
        modifiers: gpui::Modifiers::none(),
        click_count: 2,
        first_mouse: false,
    });
    f.cx.simulate_event(gpui::MouseUpEvent {
        position: b.center(),
        button: gpui::MouseButton::Left,
        modifiers: gpui::Modifiers::none(),
        click_count: 2,
    });
    f.cx.run_until_parked();
    assert!(editor_text(&f).contains("name"), "{}", editor_text(&f));
    assert_eq!(editor_text(&f).len(), before.len() + "name".len());
    f.ws.read_with(&f.cx, |w, _| assert_eq!(w.doc.log.len(), runs));
}

/// The filter narrows the tables and says "n of m"; Esc clears it.
#[gpui::test]
fn the_tree_filter_narrows_and_clears(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let conn = rusqlite::Connection::open(&f.db).unwrap();
    conn.execute_batch("create table orders (id integer primary key);")
        .unwrap();
    drop(conn);
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.refresh_tables(window, cx)));
    wait(&mut f, "two tables", |w| w.doc.tables.len() == 2);
    assert!(on_screen(&mut f, "tbl-items"));
    click(&mut f, "schema-filter");
    f.cx.simulate_input("ord");
    f.cx.run_until_parked();
    assert!(!on_screen(&mut f, "tbl-items"));
    assert!(on_screen(&mut f, "tbl-orders"));
    f.cx.simulate_keystrokes("escape");
    f.cx.run_until_parked();
    assert!(on_screen(&mut f, "tbl-items"));
    let text =
        f.ws.read_with(&f.cx, |w, cx| w.schema_filter.read(cx).value().to_string());
    assert_eq!(text, "");
}

/// Generate SQL writes a statement at the caret (loading the columns first
/// if needed) and never runs it.
#[gpui::test]
fn generate_sql_writes_and_does_not_run(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "tables", |w| !w.doc.tables.is_empty());
    set_sql(&mut f, "");
    let runs = f.ws.read_with(&f.cx, |w, _| w.doc.log.len());
    let items = items_table(&f);
    let ws = f.ws.clone();
    f.cx.update(|window, cx| {
        ws.update(cx, |w, cx| {
            w.generate(items.clone(), super::sidebar::Generate::Update, window, cx)
        })
    });
    wait(&mut f, "written", |w| w.doc.pending_generate.is_none());
    f.cx.run_until_parked();
    assert_eq!(
        editor_text(&f),
        "update items\nset name = /* name text */\nwhere id = /* id integer */;"
    );
    f.ws.read_with(&f.cx, |w, _| assert_eq!(w.doc.log.len(), runs));
}

#[test]
fn generated_statements_name_every_column() {
    use super::sidebar::{generate_sql, Generate};
    let col = |name: &str, ty: &str, pk: bool| olv_drivers::ColumnInfo {
        name: name.into(),
        data_type: ty.into(),
        nullable: !pk,
        default: None,
        primary_key: pk,
        comment: None,
        extra: None,
    };
    let cols = [col("id", "INTEGER", true), col("Label", "text", false)];
    let q = |n: &str| olv_sql::quote_ident(n, olv_sql::QuoteStyle::Double);
    assert_eq!(
        generate_sql(Generate::Select, "t", &cols, q, false),
        "select id, \"Label\"\nfrom t\nlimit 100;"
    );
    assert_eq!(
        generate_sql(Generate::Insert, "t", &cols, q, false),
        "insert into t (id, \"Label\")\nvalues (/* id integer */, /* Label text */);"
    );
    assert_eq!(
        generate_sql(Generate::Delete, "t", &cols[1..], q, false),
        "delete from t\nwhere /* condition */;"
    );
}

// ---- Ctrl+I ---------------------------------------------------------------------

/// A click on a table picks it; Ctrl+I opens its Details tab (the old side
/// pane is gone). With nothing picked, Ctrl+I says what to do.
#[gpui::test]
fn ctrl_i_opens_the_picked_tables_details(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "tables", |w| !w.doc.tables.is_empty());
    let tabs = f.ws.read_with(&f.cx, |w, _| w.tabs.len());
    f.cx.simulate_keystrokes("ctrl-i");
    f.ws.read_with(&f.cx, |w, _| assert_eq!(w.tabs.len(), tabs, "nothing picked: no tab"));
    click(&mut f, "tbl-items");
    assert!(!on_screen(&mut f, "details"), "no side pane");
    f.cx.simulate_keystrokes("ctrl-i");
    wait_drawn(&mut f, "details-columns");
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(w.tabs.len(), tabs + 1);
        assert_eq!(front_details(w).unwrap().read(cx).title(), "items");
    });
}

/// S4: names and values from the server are data. A table whose name reads
/// like an injection is described and previewed from the tree and nothing
/// else runs; terminal escapes and broken UTF-8 in a value stay a value.
#[gpui::test]
fn hostile_names_and_values_stay_data(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let evil = "x\"; drop table items; --";
    let q = olv_sql::quote_ident(evil, olv_sql::QuoteStyle::Double);
    let conn = rusqlite::Connection::open(&f.db).unwrap();
    conn.execute_batch(&format!(
        "create table {q} (id integer primary key, note text);
         insert into {q} (note) values ('it''s ' || char(27) || '[31mred' || char(27) || '[0m');
         insert into {q} (note) values (cast(x'fffe41' as text));"
    ))
    .unwrap();
    drop(conn);
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.refresh_tables(window, cx)));
    wait(&mut f, "two tables", |w| w.doc.tables.len() == 2);
    click(&mut f, Box::leak(format!("tbl-{q}").into_boxed_str()));
    wait(&mut f, "described", |w| {
        matches!(
            w.doc.expanded.get(&(None, evil.to_string())),
            Some(super::Detail::Ready(_))
        )
    });
    let table = f.ws.read_with(&f.cx, |w, _| {
        w.doc
            .tables
            .iter()
            .find(|t| t.name == evil)
            .unwrap()
            .clone()
    });
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.preview_table(&table, window, cx)));
    wait(&mut f, "previewed", finished);
    f.ws.read_with(&f.cx, |w, cx| {
        let RunState::Done(_) = &w.doc.run else {
            panic!(
                "preview failed: {:?}",
                matches!(w.doc.run, RunState::Failed(_))
            );
        };
        let rows = &w.doc.table.read(cx).delegate().result.rows;
        assert_eq!(rows.len(), 2);
        assert!(rows[0][1].to_string().contains("\u{1b}[31mred"));
        assert!(rows[1][1].to_string().contains('A'), "{}", rows[1][1]);
    });
    assert_eq!(count_items(&f), 3, "nothing else ran");
}

/// The history menu: Copy says so in the status bar; Insert puts the SQL at
/// the caret; an entry whose connection is gone opens on this tab's.
#[gpui::test]
fn history_menu_copies_inserts_and_survives_a_deleted_connection(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    set_sql(&mut f, "select 7;");
    click(&mut f, "run");
    wait(&mut f, "ran", finished);
    click(&mut f, "act-history");
    right_click(&mut f, "hist-0");
    // Open in new tab, Insert at cursor, Run again, Copy SQL.
    f.cx.simulate_keystrokes("up enter");
    f.cx.run_until_parked();
    assert_eq!(
        f.cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
        Some("select 7")
    );
    assert!(on_screen(&mut f, "status-note"));
    f.cx.executor().advance_clock(super::NOTE_FOR);
    f.cx.run_until_parked();
    assert!(!on_screen(&mut f, "status-note"));

    set_sql(&mut f, "-- ");
    let ws = f.ws.clone();
    f.cx.update(|window, cx| {
        ws.update(cx, |w, cx| {
            let len = w.doc.editor.read(cx).value().len();
            w.doc.editor.update(cx, |e, cx| {
                e.set_cursor_position(super::position_of("-- ", len), window, cx)
            });
            w.insert_at_caret("select 7;", window, cx)
        })
    });
    assert_eq!(editor_text(&f), "-- select 7;");

    let gone = uuid::Uuid::new_v4();
    let ws = f.ws.clone();
    f.cx.update(|window, cx| {
        ws.update(cx, |w, cx| {
            w.history_to_new_tab(gone, "select 8".into(), window, cx)
        })
    });
    f.cx.run_until_parked();
    assert_eq!(editor_text(&f), "select 8;");
    assert_eq!(front_connection(&f).as_deref(), Some("test-db"));
    let note = f.ws.read_with(&f.cx, |w, _| w.status_note.clone());
    assert!(note.unwrap().contains("opened on test-db"));
}

// ---- focus mode ---------------------------------------------------------------

/// Ctrl+K Z folds the sidebar to the rail. Ctrl+B or a rail icon peeks it,
/// floating; Esc or a pick closes the peek; Pin docks it again.
#[gpui::test]
fn focus_mode_peeks_and_pins(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "tables", |w| !w.doc.tables.is_empty());
    assert!(on_screen(&mut f, "side-frame"));
    f.cx.simulate_keystrokes("ctrl-k ctrl-z");
    assert!(!on_screen(&mut f, "side-frame"), "sidebar folded");
    assert!(!on_screen(&mut f, "peek"));

    f.cx.simulate_keystrokes("ctrl-b");
    assert!(on_screen(&mut f, "peek"));
    f.cx.simulate_keystrokes("escape");
    assert!(!on_screen(&mut f, "peek"), "Esc closes the peek");

    click(&mut f, "act-connections");
    assert!(on_screen(&mut f, "peek"));
    click(&mut f, "tbl-items");
    assert!(!on_screen(&mut f, "peek"), "a pick closes the peek");
    f.ws.read_with(&f.cx, |w, _| assert!(w.focus_mode, "still in focus mode"));

    // The saved session keeps the docked state, not the peek.
    let path = f.ws.read_with(&f.cx, |w, _| w.session_path.clone());
    assert!(olv_core::SessionState::load(&path).show_side);

    f.cx.simulate_keystrokes("ctrl-b");
    click(&mut f, "peek-pin");
    assert!(on_screen(&mut f, "side-frame"));
    assert!(!on_screen(&mut f, "peek"));
    f.ws.read_with(&f.cx, |w, _| assert!(!w.focus_mode));
}

/// The title bar's layout buttons do what Ctrl+B / Ctrl+J do and show
/// which parts are open. There is no right-side pane any more.
#[gpui::test]
fn title_bar_layout_buttons_toggle_the_panels(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "tables", |w| !w.doc.tables.is_empty());

    click(&mut f, "layout-left");
    assert!(!on_screen(&mut f, "side-frame"), "sidebar hidden");
    click(&mut f, "layout-left");
    assert!(on_screen(&mut f, "side-frame"), "sidebar back");

    click(&mut f, "layout-bottom");
    assert!(on_screen(&mut f, "show-output"), "results hidden");
    f.ws.read_with(&f.cx, |w, _| assert!(!w.show_output));
    click(&mut f, "layout-bottom");
    assert!(!on_screen(&mut f, "show-output"));
    f.ws.read_with(&f.cx, |w, _| assert!(w.show_output));

    assert!(!on_screen(&mut f, "layout-right"));

    // The same buttons in focus mode: the left one peeks.
    f.cx.simulate_keystrokes("ctrl-k ctrl-z");
    click(&mut f, "layout-left");
    assert!(on_screen(&mut f, "peek"));
}

/// In a terminal the shell owns Ctrl+B / Ctrl+J, so the title bar buttons
/// are how the panels move there.
#[gpui::test]
fn layout_buttons_work_over_a_terminal(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let _t = open_cmd(&mut f);
    click(&mut f, "layout-left");
    click(&mut f, "layout-bottom");
    f.ws.read_with(&f.cx, |w, _| {
        assert!(!w.show_side, "sidebar hidden from a terminal tab");
        assert!(w.output_shown(), "results shown under a terminal tab");
    });
}

// ---- workspaces ---------------------------------------------------------------

fn ws_current(f: &Fixture) -> olv_core::WorkspaceEntry {
    f.ws.read_with(&f.cx, |w, _| w.workspaces.current())
}

fn new_workspace(f: &mut Fixture, name: &'static str) {
    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| w.open_workspace_form(None, window, cx))
    });
    assert!(on_screen(f, "workspace-dialog"));
    f.cx.simulate_input(name);
    f.cx.simulate_keystrokes("enter");
    f.cx.run_until_parked();
}

/// A new workspace starts empty and becomes current; the old one keeps its
/// connections and tabs and gets them back on return.
#[gpui::test]
fn workspaces_keep_their_own_connections_and_tabs(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "tables", |w| !w.doc.tables.is_empty());
    set_sql(&mut f, "select 'home';");
    assert!(on_screen(&mut f, "workspace-menu"));
    assert!(ws_current(&f).is_default());

    new_workspace(&mut f, "Client Acme");
    assert!(!on_screen(&mut f, "workspace-dialog"), "Enter creates it");
    assert_eq!(ws_current(&f).name, "Client Acme");
    f.ws.read_with(&f.cx, |w, cx| {
        assert!(
            w.store.all().is_empty(),
            "a new workspace has no connections"
        );
        assert!(w.doc.active.is_none());
        let text = w.doc.editor.read(cx).value().to_string();
        assert!(
            !text.contains("'home'"),
            "the other workspace's tab is not here"
        );
    });
    click(&mut f, "tree-new-conn");
    assert!(
        f.ws.read_with(&f.cx, |w, _| w.form.is_some()),
        "an empty workspace offers New connection"
    );
    f.cx.simulate_keystrokes("escape");

    // Back home: connection and tab are there again.
    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| {
            w.request_switch_workspace("default", window, cx)
        })
    });
    assert!(ws_current(&f).is_default());
    wait(&mut f, "home connection", |w| !w.doc.tables.is_empty());
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(w.store.all().len(), 1);
        let text = w.doc.editor.read(cx).value().to_string();
        assert!(text.contains("'home'"), "the tab came back: {text}");
    });

    // The same name again is refused with a reason.
    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| w.open_workspace_form(None, window, cx))
    });
    f.cx.simulate_input("client acme");
    f.cx.simulate_keystrokes("enter");
    assert!(on_screen(&mut f, "workspace-error"));
    f.cx.simulate_keystrokes("escape");
    assert!(!on_screen(&mut f, "workspace-dialog"));

    // Rename the default one.
    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| {
            w.open_workspace_form(Some("default".into()), window, cx)
        })
    });
    f.cx.simulate_keystrokes("ctrl-a");
    f.cx.simulate_input("Home lab");
    click(&mut f, "workspace-save");
    assert_eq!(ws_current(&f).name, "Home lab");
}

/// Deleting the current workspace asks, goes back to the default one and
/// removes its folder.
#[gpui::test]
fn deleting_a_workspace_asks_and_goes_home(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    new_workspace(&mut f, "Scratch");
    let w = ws_current(&f);
    let dir = f.ws.read_with(&f.cx, |ws, _| ws.workspaces.dir(&w.id));
    assert!(dir.is_dir());
    f.cx.update(|window, cx| {
        f.ws.update(cx, |ws, cx| ws.ask_delete_workspace(&w.id, window, cx))
    });
    assert!(on_screen(&mut f, "confirm-dialog"));
    click(&mut f, "confirm-yes");
    assert!(ws_current(&f).is_default());
    assert!(!dir.exists(), "its folder is deleted");
    f.ws.read_with(&f.cx, |ws, _| assert_eq!(ws.workspaces.all().len(), 1));
}

/// A terminal keeps running while another workspace is shown, like a
/// Windows Terminal tab: switching does not ask, the terminal is not shown
/// in the other workspace, and it comes back, in front and still alive.
/// Deleting its workspace closes it, and the question says so.
#[gpui::test]
fn terminals_keep_running_across_workspaces(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let id =
        f.ws.update(&mut f.cx, |w, _| w.workspaces.create("Other").unwrap().id);
    let t = open_cmd(&mut f);
    let wait_echo = |f: &mut Fixture, word: &str| {
        for _ in 0..600 {
            f.cx.executor().advance_clock(crate::io::TICK);
            f.cx.run_until_parked();
            if terminal_text(f, &t).matches(word).count() >= 2 {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("never saw {word}; screen:\n{}", terminal_text(f, &t));
    };
    f.cx.simulate_keystrokes("e c h o space b e f o r e enter");
    wait_echo(&mut f, "before");

    let switch = |f: &mut Fixture, to: &str| {
        let ws = f.ws.clone();
        f.cx.update(|window, cx| ws.update(cx, |w, cx| w.request_switch_workspace(to, window, cx)));
        f.cx.run_until_parked();
    };
    switch(&mut f, &id);
    assert!(
        !on_screen(&mut f, "confirm-dialog"),
        "nothing stops, so no question"
    );
    assert_eq!(ws_current(&f).name, "Other");
    f.ws.read_with(&f.cx, |w, _| {
        assert!(
            !w.tabs
                .iter()
                .any(|t| matches!(t, super::MainTab::Terminal(_))),
            "the other workspace's terminal is not shown here"
        );
        let note = w.status_note.clone().unwrap_or_default().to_string();
        assert!(
            note.contains("1 terminal keeps running in Default"),
            "{note}"
        );
    });
    // The menu says where it runs.
    click(&mut f, "workspace-menu");
    assert!(
        on_screen(&mut f, "ws-live-0"),
        "Default shows its running terminal"
    );
    f.cx.simulate_keystrokes("escape");

    switch(&mut f, "default");
    f.ws.read_with(&f.cx, |w, _| {
        match w.tabs.get(w.active_tab) {
            Some(super::MainTab::Terminal(v)) => assert_eq!(v, &t, "the same terminal, in front"),
            _ => panic!("the terminal did not come back in front"),
        }
        let note = w.status_note.clone().unwrap_or_default().to_string();
        assert!(note.contains("1 terminal still running"), "{note}");
    });
    assert!(
        terminal_text(&f, &t).contains("before"),
        "its screen is kept"
    );
    f.cx.simulate_keystrokes("e c h o space a f t e r enter");
    wait_echo(&mut f, "after");

    // Leave it running in Other, then delete Other from home.
    switch(&mut f, &id);
    let t2 = open_cmd(&mut f);
    switch(&mut f, "default");
    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| w.ask_delete_workspace(&id, window, cx))
    });
    let msg =
        f.ws.read_with(&f.cx, |w, _| w.confirm.as_ref().unwrap().message.clone());
    assert!(msg.contains("its 1 terminal close"), "{msg}");
    click(&mut f, "confirm-yes");
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w.away.is_empty(), "Other's terminal closed with it");
        assert!(
            !w.tabs
                .iter()
                .any(|x| matches!(x, super::MainTab::Terminal(v) if v == &t2)),
            "and it never shows up here"
        );
    });
}

/// Switching while a query runs says it stops it; the late result never
/// lands in the other workspace.
#[gpui::test]
fn switching_during_a_query_asks_and_drops_its_result(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "tables", |w| !w.doc.tables.is_empty());
    let id =
        f.ws.update(&mut f.cx, |w, _| w.workspaces.create("Other").unwrap().id);
    set_sql(
        &mut f,
        "with recursive c(x) as (select 1 union all select x + 1 from c where x < 30000000) select count(*) from c;",
    );
    f.cx.simulate_keystrokes("ctrl-enter");
    f.ws.read_with(&f.cx, |w, _| {
        assert!(
            matches!(w.doc.run, RunState::Running { .. }),
            "the query is running"
        )
    });
    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| w.request_switch_workspace(&id, window, cx))
    });
    let msg =
        f.ws.read_with(&f.cx, |w, _| w.confirm.as_ref().unwrap().message.clone());
    assert!(msg.contains("stops 1 running query"), "{msg}");
    click(&mut f, "confirm-yes");
    assert_eq!(ws_current(&f).name, "Other");
    // Give the old query time to finish (or not); nothing may arrive here.
    for _ in 0..50 {
        f.cx.executor().advance_clock(crate::io::TICK);
        f.cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(20));
    }
    f.ws.read_with(&f.cx, |w, cx| {
        assert!(
            matches!(w.doc.run, RunState::Idle),
            "no result from the old workspace"
        );
        assert!(w.doc.table.read(cx).delegate().result.rows.is_empty());
    });
}

/// A server that signs in but never sends the table list (seen for real:
/// a VPN dropping big replies) must not leave "Connecting…" up forever.
#[test]
fn a_table_list_that_never_comes_gives_up_and_cancels() {
    use olv_drivers::{
        CancelHandle, Capabilities, ColumnRef, DriverError, ResultSink, Session, Summary,
        TableDetail, TableRef,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    struct Hang(Arc<AtomicBool>);
    #[async_trait::async_trait]
    impl Session for Hang {
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                transactions: false,
                cancel: true,
                explain: false,
                schemas: true,
            }
        }
        async fn execute(
            &mut self,
            _: &str,
            _: &mut dyn ResultSink,
        ) -> Result<Summary, DriverError> {
            std::future::pending().await
        }
        fn cancel_handle(&self) -> CancelHandle {
            let flag = self.0.clone();
            CancelHandle::new(move || flag.store(true, Ordering::SeqCst))
        }
        async fn begin(&mut self) -> Result<(), DriverError> {
            Ok(())
        }
        async fn commit(&mut self) -> Result<(), DriverError> {
            Ok(())
        }
        async fn rollback(&mut self) -> Result<(), DriverError> {
            Ok(())
        }
        async fn list_tables(&mut self) -> Result<Vec<TableRef>, DriverError> {
            std::future::pending().await
        }
        async fn describe_table(&mut self, _: &TableRef) -> Result<TableDetail, DriverError> {
            std::future::pending().await
        }
        async fn list_columns(&mut self) -> Result<Vec<ColumnRef>, DriverError> {
            std::future::pending().await
        }
        async fn server_version(&mut self) -> Result<String, DriverError> {
            Ok("x".into())
        }
    }
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut s = Hang(cancelled.clone());
    let cancel = s.cancel_handle();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let got = rt.block_on(super::load_schema(
        &mut s,
        &cancel,
        Duration::from_millis(50),
    ));
    let why = got.unwrap_err();
    assert!(why.contains("table list did not arrive"), "{why}");
    assert!(why.contains("VPN or firewall"), "{why}");
    assert!(
        cancelled.load(Ordering::SeqCst),
        "the stuck query is cancelled"
    );
}

/// Rows that streamed in before a cancel stay on screen.
#[gpui::test]
fn cancel_mid_stream_keeps_the_rows_so_far(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    set_sql(
        &mut f,
        "with recursive c(x) as (select 1 union all select x + 1 from c where x < 2000000000) select x from c;",
    );
    // The first page comes and the query pauses; Fetch all streams on.
    click(&mut f, "run");
    wait(&mut f, "first page", |w| {
        w.doc.more && !matches!(w.doc.run, RunState::Running { .. })
    });
    assert_eq!(rows(&f), olv_core::DEFAULT_PAGE_ROWS);
    click(&mut f, "fetch-all");
    for _ in 0..400 {
        if rows(&f) > olv_core::DEFAULT_PAGE_ROWS {
            break;
        }
        f.cx.executor().advance_clock(crate::io::TICK);
        f.cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(rows(&f) > olv_core::DEFAULT_PAGE_ROWS, "rows streamed in");
    click(&mut f, "cancel");
    wait(&mut f, "stopped", finished);
    let kept = rows(&f);
    assert!(kept > olv_core::DEFAULT_PAGE_ROWS, "the rows so far stay");
    f.ws.read_with(&f.cx, |w, cx| {
        assert!(!w.can_fetch_more(cx), "a cancel ends the query")
    });
    f.ws.read_with(&f.cx, |w, _| {
        assert!(
            matches!(&w.doc.run, RunState::Failed(e) if e.kind == olv_drivers::ErrorKind::Cancelled)
        );
    });
}

/// Long Postgres type names fit the narrow type column.
#[test]
fn long_type_names_are_shortened() {
    use super::short_type;
    assert_eq!(short_type("character varying"), "varchar");
    assert_eq!(short_type("character varying(100)"), "varchar(100)");
    assert_eq!(short_type("character(3)"), "char(3)");
    assert_eq!(short_type("timestamp without time zone"), "timestamp");
    assert_eq!(short_type("timestamp(3) with time zone"), "timestamptz(3)");
    assert_eq!(short_type("time with time zone"), "timetz");
    assert_eq!(short_type("double precision"), "float8");
    assert_eq!(short_type("BIGINT"), "bigint");
    assert_eq!(short_type("character varying[]"), "varchar[]");
}

/// While a menu is open, tooltips stay quiet: closing it, or a newer menu
/// replacing it, is tracked right.
#[gpui::test]
fn tooltips_stay_quiet_while_a_menu_is_open(cx: &mut TestAppContext) {
    use crate::menu_state::{menu_open, track_menu};
    use gpui_kit::component::menu::PopupMenu;
    use gpui_kit::DismissEvent;
    let mut f = setup(cx, Environment::Local);
    let build = |f: &mut Fixture| {
        f.cx.update(|window, cx| PopupMenu::build(window, cx, |m, _, cx| track_menu(m, cx)))
    };
    let dismiss = |f: &mut Fixture, m: &gpui_kit::Entity<PopupMenu>| {
        f.cx.update(|_, cx| m.update(cx, |_, cx| cx.emit(DismissEvent)));
        f.cx.run_until_parked();
    };
    assert!(!menu_open());
    let first = build(&mut f);
    assert!(menu_open(), "open once built");
    dismiss(&mut f, &first);
    assert!(!menu_open(), "closed on dismiss");

    let a = build(&mut f);
    let b = build(&mut f);
    dismiss(&mut f, &a);
    assert!(
        menu_open(),
        "an older menu closing does not clear a newer one"
    );
    dismiss(&mut f, &b);
    assert!(!menu_open());

    let c = build(&mut f);
    drop(c);
    f.cx.update(|_, _| {}); // releases happen when effects flush
    assert!(
        !menu_open(),
        "a menu dropped without a dismiss is closed too"
    );
}

/// Export saves the rows in the grid, from memory: what you see is what
/// you get, even when the table has changed since (nothing is run again).
#[gpui::test]
fn export_saves_the_loaded_rows_without_running_again(cx: &mut TestAppContext) {
    use super::ExportKind;
    let mut f = setup(cx, Environment::Local);
    set_sql(&mut f, "select id, name from items order by id;");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "rows", finished);
    f.ws.read_with(&f.cx, |w, _| {
        assert!(!w.result_is_partial(), "all rows came")
    });
    {
        let conn = rusqlite::Connection::open(&f.db).unwrap();
        conn.execute("delete from items where id = 1", []).unwrap();
    }

    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("loaded.csv");
    let path = out.clone();
    f.ws.update(&mut f.cx, |w, cx| {
        w.start_loaded_export(ExportKind::Csv, path, cx)
    });
    wait(&mut f, "export", export_done);
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "id,name\r\n1,a\r\n2,b\r\n3,c\r\n",
        "the grid's rows, not the table's rows now"
    );
    assert!(!dir.path().join("loaded.csv.part").exists());

    // JSON and SQL come out the same way as the streamed export.
    let sql_out = dir.path().join("loaded.sql");
    let path = sql_out.clone();
    f.ws.update(&mut f.cx, |w, cx| {
        w.start_loaded_export(ExportKind::Sql, path, cx)
    });
    wait(&mut f, "sql export", export_done);
    assert!(std::fs::read_to_string(&sql_out)
        .unwrap()
        .starts_with("INSERT INTO items (id, name) VALUES (1, 'a');\n"));

    // TSV, JSON Lines and Markdown: the same rows, each file whole.
    for (kind, name, want) in [
        (ExportKind::Tsv, "loaded.tsv", "id\tname\n1\ta\n2\tb\n3\tc\n"),
        (
            ExportKind::Ndjson,
            "loaded.ndjson",
            "{\"id\": 1, \"name\": \"a\"}\n{\"id\": 2, \"name\": \"b\"}\n{\"id\": 3, \"name\": \"c\"}\n",
        ),
        (
            ExportKind::Markdown,
            "loaded.md",
            "| id | name |\n| --- | --- |\n| 1 | a |\n| 2 | b |\n| 3 | c |\n",
        ),
    ] {
        let out = dir.path().join(name);
        let path = out.clone();
        f.ws.update(&mut f.cx, |w, cx| {
            w.export_job = None;
            w.start_loaded_export(kind, path, cx)
        });
        wait(&mut f, "export", export_done);
        assert_eq!(std::fs::read_to_string(&out).unwrap(), want, "{name}");
    }
    // The palette offers each one.
    let names: Vec<&str> = crate::workspace::commands().iter().map(|c| c.0).collect();
    for want in ["TSV", "JSON Lines", "Markdown table"] {
        assert!(names.iter().any(|n| n.contains(want)), "{want} in palette");
    }
}

/// A cancelled run keeps its rows, counts as partial (so Export offers
/// "All rows: runs the query again" too), and the loaded export saves
/// exactly the rows on screen.
#[gpui::test]
fn export_after_cancel_saves_what_is_shown(cx: &mut TestAppContext) {
    use super::ExportKind;
    let mut f = setup(cx, Environment::Local);
    set_sql(
        &mut f,
        "with recursive c(x) as (select 1 union all select x + 1 from c where x < 2000000000) select x from c;",
    );
    click(&mut f, "run");
    wait(&mut f, "first page", |w| {
        w.doc.more && !matches!(w.doc.run, RunState::Running { .. })
    });
    click(&mut f, "fetch-all");
    for _ in 0..400 {
        if rows(&f) > olv_core::DEFAULT_PAGE_ROWS {
            break;
        }
        f.cx.executor().advance_clock(crate::io::TICK);
        f.cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(5));
    }
    click(&mut f, "cancel");
    wait(&mut f, "stopped", finished);
    let shown = rows(&f);
    assert!(shown > 0);
    f.ws.read_with(&f.cx, |w, _| assert!(w.result_is_partial()));

    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("shown.csv");
    let path = out.clone();
    f.ws.update(&mut f.cx, |w, cx| {
        w.start_loaded_export(ExportKind::Csv, path, cx)
    });
    wait(&mut f, "export", export_done);
    let lines = std::fs::read_to_string(&out).unwrap().lines().count();
    assert_eq!(lines, shown + 1, "header plus exactly the rows shown");
}

// ---- paging ---------------------------------------------------------------------------

/// A server with 1,234 rows that pages like the Postgres cursor does.
struct Pager {
    total: usize,
    next: usize,
    open: bool,
    log: Arc<std::sync::Mutex<Vec<String>>>,
}

impl Pager {
    fn send(&mut self, n: usize, sink: &mut dyn olv_drivers::ResultSink) -> olv_drivers::Summary {
        let end = (self.next + n).min(self.total);
        let rows: Vec<Vec<olv_drivers::Value>> = (self.next..end)
            .map(|i| vec![olv_drivers::Value::Int(i as i64 + 1)])
            .collect();
        let got = rows.len() as u64;
        for chunk in rows.chunks(500) {
            sink.rows(chunk.to_vec());
        }
        self.next = end;
        self.open = end < self.total;
        olv_drivers::Summary {
            rows: got,
            more: self.open,
            ..Default::default()
        }
    }
}

#[async_trait::async_trait]
impl olv_drivers::Session for Pager {
    fn capabilities(&self) -> olv_drivers::Capabilities {
        olv_drivers::Capabilities {
            transactions: true,
            cancel: true,
            explain: false,
            schemas: false,
        }
    }
    async fn execute(
        &mut self,
        sql: &str,
        sink: &mut dyn olv_drivers::ResultSink,
    ) -> Result<olv_drivers::Summary, olv_drivers::DriverError> {
        self.open = false;
        self.log.lock().unwrap().push(format!("execute {sql}"));
        sink.columns(vec![olv_drivers::Column::new("n", "int4")]);
        Ok(olv_drivers::Summary {
            rows: 0,
            ..Default::default()
        })
    }
    async fn execute_paged(
        &mut self,
        sql: &str,
        page: usize,
        sink: &mut dyn olv_drivers::ResultSink,
    ) -> Result<olv_drivers::Summary, olv_drivers::DriverError> {
        self.log.lock().unwrap().push(format!("paged {sql}"));
        self.next = 0;
        sink.columns(vec![olv_drivers::Column::new("n", "int4")]);
        Ok(self.send(page, sink))
    }
    async fn fetch_more(
        &mut self,
        n: usize,
        sink: &mut dyn olv_drivers::ResultSink,
    ) -> Result<olv_drivers::Summary, olv_drivers::DriverError> {
        assert!(self.open, "fetch after close");
        self.log.lock().unwrap().push(format!("fetch {n}"));
        Ok(self.send(n, sink))
    }
    async fn close_paged(&mut self) -> Result<(), olv_drivers::DriverError> {
        if self.open {
            self.log.lock().unwrap().push("close".into());
        }
        self.open = false;
        Ok(())
    }
    fn cancel_handle(&self) -> olv_drivers::CancelHandle {
        olv_drivers::CancelHandle::new(|| {})
    }
    async fn begin(&mut self) -> Result<(), olv_drivers::DriverError> {
        Ok(())
    }
    async fn commit(&mut self) -> Result<(), olv_drivers::DriverError> {
        Ok(())
    }
    async fn rollback(&mut self) -> Result<(), olv_drivers::DriverError> {
        Ok(())
    }
    async fn list_tables(
        &mut self,
    ) -> Result<Vec<olv_drivers::TableRef>, olv_drivers::DriverError> {
        Ok(Vec::new())
    }
    async fn describe_table(
        &mut self,
        _: &olv_drivers::TableRef,
    ) -> Result<olv_drivers::TableDetail, olv_drivers::DriverError> {
        Ok(Default::default())
    }
    async fn list_columns(
        &mut self,
    ) -> Result<Vec<olv_drivers::ColumnRef>, olv_drivers::DriverError> {
        Ok(Vec::new())
    }
    async fn server_version(&mut self) -> Result<String, olv_drivers::DriverError> {
        Ok("pager".into())
    }
}

/// Puts a paging server behind the connected tab; returns its call log.
fn use_pager(f: &mut Fixture) -> Arc<std::sync::Mutex<Vec<String>>> {
    wait(f, "connected", |w| {
        matches!(w.doc.conn, ConnState::Connected { .. })
    });
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let pager = Pager {
        total: 1234,
        next: 0,
        open: false,
        log: log.clone(),
    };
    let session = f.ws.read_with(&f.cx, |w, _| match &w.doc.conn {
        ConnState::Connected { session, .. } => session.clone(),
        _ => unreachable!(),
    });
    *session.blocking_lock() = Box::new(pager);
    log
}

fn idle(w: &Workspace) -> bool {
    !matches!(w.doc.run, RunState::Running { .. })
}

/// A read shows its first page and stops there; the footer says more
/// waits and offers Fetch next / Fetch all; scrolling near the end loads
/// the next page; Fetch all loads the rest; Export knows it was partial.
/// Rows per fetch lives where you notice there is more: the footer says
/// "More rows to load" and Fetch next / its size caret / Fetch all sit
/// right beside it (not in the toolbar). The caret's size applies to the
/// next fetch and the next read, and is saved; Settings sets it too.
#[gpui::test]
fn the_rows_picker_sets_the_page_size(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let _log = use_pager(&mut f);
    assert!(!on_screen(&mut f, "page-rows"), "no longer in the toolbar");
    set_sql(&mut f, "select n from big;");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "first page", |w| idle(w) && w.doc.more);
    assert_eq!(rows(&f), 500);

    // Beside the status, inside the footer's left part.
    let footer = f.cx.debug_bounds("result-footer").unwrap();
    let group = f.cx.debug_bounds("fetch-more").unwrap();
    let next = f.cx.debug_bounds("fetch-next").unwrap();
    assert!(group.origin.x < footer.origin.x + footer.size.width / 2.);
    assert!(next.origin.x > group.origin.x && next.origin.x < group.origin.x + gpui_kit::px(200.));

    click(&mut f, "fetch-size");
    // Choices: 100, 500, 1,000, 5,000; the first is 100.
    f.cx.simulate_keystrokes("down enter");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| assert_eq!(w.page_rows, 100));
    let path = f.ws.read_with(&f.cx, |w, _| w.settings_path.clone());
    assert_eq!(
        olv_core::Settings::load(&path).unwrap().page_rows(),
        100,
        "saved"
    );
    click(&mut f, "fetch-next");
    wait(
        &mut f,
        "next 100",
        |w| matches!(&w.doc.run, RunState::Done(s) if s.rows == 600),
    );

    // The next read starts with 100 too.
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "new read", |w| {
        idle(w) && w.doc.more && matches!(&w.doc.run, RunState::Done(s) if s.rows == 100)
    });

    // Settings sets it before any read.
    click(&mut f, "act-settings");
    click(&mut f, "settings-nav-results");
    click(&mut f, "set-page-rows-1000");
    f.ws.read_with(&f.cx, |w, _| assert_eq!(w.page_rows, 1000));
    assert_eq!(olv_core::Settings::load(&path).unwrap().page_rows(), 1000);
}

#[gpui::test]
fn reads_come_a_page_at_a_time(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let log = use_pager(&mut f);
    set_sql(&mut f, "select n from big;");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "first page", |w| idle(w) && w.doc.more);
    assert_eq!(rows(&f), olv_core::DEFAULT_PAGE_ROWS);
    f.ws.read_with(&f.cx, |w, cx| {
        assert!(w.can_fetch_more(cx));
        assert!(w.result_is_partial(), "Export offers all rows too");
        assert!(
            w.doc.table.read(cx).delegate().has_more,
            "scrolling can load more"
        );
    });

    // Fetch next: one more page.
    click(&mut f, "fetch-next");
    wait(
        &mut f,
        "second page",
        |w| matches!(&w.doc.run, RunState::Done(s) if s.rows == 1000),
    );
    assert_eq!(rows(&f), 1000);

    // Scrolling near the end asks the grid for more: same as Fetch next.
    f.cx.update(|window, cx| {
        let table = f.ws.read(cx).doc.table.clone();
        table.update(cx, |t, cx| {
            use gpui_kit::component::table::TableDelegate;
            t.delegate_mut().load_more(window, cx)
        });
    });
    wait(&mut f, "the rest", |w| idle(w) && !w.doc.more);
    assert_eq!(rows(&f), 1234, "the last page ends it");
    f.ws.read_with(&f.cx, |w, cx| {
        assert!(!w.can_fetch_more(cx));
        assert!(!w.result_is_partial(), "everything is loaded");
        match &w.doc.run {
            RunState::Done(s) => assert_eq!(s.rows, 1234, "the footer counts all rows"),
            _ => panic!("not done"),
        }
    });
    assert_eq!(
        *log.lock().unwrap(),
        vec!["paged select n from big", "fetch 500", "fetch 500"]
    );

    // Fetch all takes the rest in one go.
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "first page again", |w| idle(w) && w.doc.more);
    click(&mut f, "fetch-all");
    wait(&mut f, "all", |w| idle(w) && !w.doc.more);
    assert_eq!(rows(&f), 1234);
    assert_eq!(
        log.lock().unwrap().last().unwrap(),
        &format!("fetch {}", 200_000 - 500)
    );
}

/// A paused query is closed by itself after ten idle minutes (a new run,
/// commit or rollback close it in the session); the rows on screen stay.
#[gpui::test]
fn a_paused_query_is_closed_when_left(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let log = use_pager(&mut f);
    set_sql(&mut f, "select n from big;");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "first page", |w| idle(w) && w.doc.more);

    // Ten idle minutes: closed, with a word in Messages.
    f.cx.executor()
        .advance_clock(super::PAGE_IDLE + Duration::from_secs(1));
    wait(&mut f, "closed", |w| !w.doc.more);
    f.cx.run_until_parked();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(rows(&f), olv_core::DEFAULT_PAGE_ROWS, "the rows shown stay");
    assert!(log.lock().unwrap().contains(&"close".to_string()));
    f.ws.read_with(&f.cx, |w, cx| {
        assert!(!w.can_fetch_more(cx));
        assert!(!w.doc.table.read(cx).delegate().has_more);
        assert!(w.doc.messages.iter().any(|m| m.text.contains("10 minutes")));
    });

    // Fetching keeps it alive: a page resets the clock.
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "first page", |w| idle(w) && w.doc.more);
    f.cx.executor().advance_clock(super::PAGE_IDLE / 2);
    click(&mut f, "fetch-next");
    wait(
        &mut f,
        "page",
        |w| matches!(&w.doc.run, RunState::Done(s) if s.rows == 1000),
    );
    f.cx.executor()
        .advance_clock(super::PAGE_IDLE / 2 + Duration::from_secs(5));
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w.doc.more, "still open: the clock restarted")
    });
}

/// The workspace menu scrolls to the one in use only when it would be out
/// of sight: scrolling a short list made the menu jump up after opening.
#[test]
fn workspace_menu_scrolls_only_for_a_hidden_row() {
    use super::workspaces_ui::below_fold;
    assert!(!below_fold(0, 450.));
    assert!(!below_fold(5, 450.), "a short list opens still");
    assert!(below_fold(30, 450.), "row 31 needs the scroll");
    assert!(below_fold(8, 300.), "a small window scrolls sooner");
}

// ---- database shells --------------------------------------------------------

fn fake_psql(name: &str) -> Option<std::path::PathBuf> {
    (name == "psql").then(|| "olv-test-no-such-psql".into())
}

fn open_cli(f: &mut Fixture, id: uuid::Uuid) {
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.open_cli_for(id, window, cx)));
}

fn shell_tabs(w: &Workspace) -> Vec<String> {
    w.term_info
        .iter()
        .filter(|(_, i)| matches!(i.origin, super::TermOrigin::Cli(_)))
        .map(|(_, i)| format!("{}", i.tunnel.is_some()))
        .collect()
}

/// A direct connection opens psql at once, with no tunnel.
#[gpui::test]
fn db_shell_opens_direct(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let mut db = ConnectionConfig::new("direct pg", olv_core::Engine::Postgres);
    db.host = Some("db.example".into());
    let id = db.id;
    f.ws.update(&mut f.cx, |w, _| {
        w.find_cli = fake_psql;
        w.store.upsert(db).unwrap();
    });
    open_cli(&mut f, id);
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(shell_tabs(w), ["false"]);
        let Some(super::MainTab::Terminal(t)) = w.tabs.last() else {
            panic!("no shell tab")
        };
        // Named for the database, and the program can't rename it.
        assert_eq!(t.read(cx).title, "direct pg · psql");
        assert!(t.read(cx).keep_title);
    });
}

/// Through an SSH host the shell waits for the tunnel; when the host can't
/// be reached it says so and opens nothing (no psql straight at the host).
#[gpui::test]
fn db_shell_goes_through_its_ssh_host(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let mut host = ConnectionConfig::ssh("closed bastion", "127.0.0.1", "ops");
    host.port = Some(1); // nothing listens: refused at once
    let mut db = ConnectionConfig::new("behind", olv_core::Engine::Postgres);
    db.host = Some("localhost".into());
    db.via = Some(host.id);
    let id = db.id;
    f.ws.update(&mut f.cx, |w, _| {
        w.find_cli = fake_psql;
        w.secrets = Arc::new(MemorySecrets::default());
        w.store.upsert(host).unwrap();
        w.store.upsert(db).unwrap();
    });
    open_cli(&mut f, id);
    f.ws.read_with(&f.cx, |w, _| {
        assert!(shell_tabs(w).is_empty(), "no shell before the tunnel is up");
        assert!(w
            .doc
            .messages
            .iter()
            .any(|m| m.text.contains("opening the SSH tunnel via closed bastion")));
    });
    for _ in 0..300 {
        f.cx.executor().advance_clock(crate::io::TICK);
        f.cx.run_until_parked();
        if f.ws.read_with(&f.cx, |w, _| w.doc.messages.len() > 1) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    f.ws.read_with(&f.cx, |w, _| {
        assert!(shell_tabs(w).is_empty(), "nothing opened");
        let last = &w.doc.messages.last().unwrap().text;
        assert!(w.doc.messages.len() > 1, "the failure is said");
        assert!(!last.contains("opening the SSH tunnel"), "{last}");
    });
}

/// A connection whose SSH host was deleted says so instead of opening.
#[gpui::test]
fn db_shell_without_its_ssh_host_says_so(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let mut db = ConnectionConfig::new("orphan", olv_core::Engine::Postgres);
    db.via = Some(uuid::Uuid::new_v4());
    let id = db.id;
    f.ws.update(&mut f.cx, |w, _| {
        w.find_cli = fake_psql;
        w.store.upsert(db).unwrap();
    });
    open_cli(&mut f, id);
    f.ws.read_with(&f.cx, |w, _| {
        assert!(shell_tabs(w).is_empty());
        assert!(w
            .doc
            .messages
            .iter()
            .any(|m| m.text.contains("its SSH host was deleted")));
    });
}

/// Times read at a glance: no "107544 ms".
#[test]
fn times_are_said_in_the_unit_that_fits() {
    use super::took;
    let ms = Duration::from_millis;
    assert_eq!(took(ms(0)), "0 ms");
    assert_eq!(took(ms(981)), "981 ms");
    assert_eq!(took(ms(1_677)), "1.7 s");
    assert_eq!(took(ms(59_949)), "59.9 s");
    assert_eq!(took(ms(107_544)), "1 min 47 s");
    assert_eq!(took(ms(3_599_999)), "59 min 59 s");
    assert_eq!(took(ms(7_500_000)), "2 h 5 min");
}

/// A terminal tab gets the full height: the results panel (the SQL tab's)
/// hides while it is in front, comes back on the layout button, and the SQL
/// tab keeps its own setting.
#[gpui::test]
fn terminal_tab_gets_the_full_height(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let shown = |f: &Fixture| f.ws.read_with(&f.cx, |w, _| w.output_shown());
    assert!(shown(&f));
    let _t = open_cmd(&mut f);
    assert!(!shown(&f), "hidden under a terminal");
    assert!(!on_screen(&mut f, "hide-output"));
    click(&mut f, "layout-bottom");
    assert!(shown(&f), "the layout button brings it back");
    click(&mut f, "layout-bottom");
    assert!(!shown(&f));
    f.ws.update_in(&mut f.cx, |w, window, cx| w.activate_tab(0, window, cx));
    assert!(shown(&f), "the SQL tab keeps its panel");
    assert!(show_output(&f));
}

/// A tall saved results panel in a short window still shows its footer
/// (rows and time) instead of running off the bottom.
#[gpui::test]
fn a_tall_results_panel_fits_a_short_window(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    // Saved in a taller window: as tall as this whole window.
    let tall = f32::from(f.cx.update(|w, _| w.viewport_size()).height);
    f.ws.update(&mut f.cx, |w, _| w.output_height = tall);
    set_sql(&mut f, "select * from items;");
    click(&mut f, "run");
    wait(&mut f, "ran", finished);
    let view = f.cx.update(|w, _| w.viewport_size());
    let footer = f.cx.debug_bounds("result-footer").expect("footer drawn");
    assert!(
        footer.bottom() <= view.height,
        "footer at {:?}, window {:?}",
        footer.bottom(),
        view.height
    );
    assert!(f.cx.debug_bounds("editor").unwrap().size.height >= gpui::px(100.));
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.output_height, tall, "saved height kept")
    });
}

/// Hidden at start (as saved), then shown: the panel comes back whole, its
/// footer inside the window.
#[gpui::test]
fn results_hidden_at_start_come_back_whole(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let tall = f32::from(f.cx.update(|w, _| w.viewport_size()).height) * 0.6;
    f.ws.update(&mut f.cx, |w, cx| {
        w.output_height = tall;
        w.show_output = false;
        cx.notify();
    });
    f.cx.run_until_parked();
    set_sql(&mut f, "select * from items;");
    click(&mut f, "run");
    wait(&mut f, "ran", finished);
    click(&mut f, "layout-bottom");
    f.cx.run_until_parked();
    let view = f.cx.update(|w, _| w.viewport_size());
    let footer = f.cx.debug_bounds("result-footer").expect("footer drawn");
    assert!(
        footer.bottom() <= view.height,
        "footer at {:?}, window {:?}",
        footer.bottom(),
        view.height
    );
}

// ---- copying from the grid ---------------------------------------------------

fn select_cell(f: &mut Fixture, row: usize, col: usize) {
    let table = f.ws.read_with(&f.cx, |w, _| w.doc.table.clone());
    f.cx.update(|window, cx| {
        table.update(cx, |t, cx| {
            t.set_selected_cell(row, crate::grid::grid_col(col), cx);
            gpui_kit::Focusable::focus_handle(t, cx).focus(window, cx);
        })
    });
    f.cx.run_until_parked();
}

fn clipboard(f: &mut Fixture) -> Option<String> {
    f.cx.update(|_, cx| cx.read_from_clipboard().and_then(|c| c.text()))
}

/// Ctrl+C copies the selected cell, Ctrl+Shift+C its row (tab-separated,
/// awkward values quoted); NULL copies nothing and says so.
#[gpui::test]
fn copy_a_cell_and_a_row_from_the_grid(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    set_sql(
        &mut f,
        "select 7 as id, 'two\twords' as tabbed, 'say \"hi\"' as quoted, null as empty;",
    );
    click(&mut f, "run");
    wait(&mut f, "ran", finished);

    select_cell(&mut f, 0, 0);
    f.cx.simulate_keystrokes("ctrl-c");
    assert_eq!(clipboard(&mut f).as_deref(), Some("7"));
    let said = |f: &Fixture| {
        f.ws.read_with(&f.cx, |w, _| w.doc.messages.last().unwrap().text.clone())
    };
    assert_eq!(said(&f), "Copied the cell (1 character).");

    f.cx.simulate_keystrokes("ctrl-shift-c");
    assert_eq!(
        clipboard(&mut f).as_deref(),
        Some("7\t\"two\twords\"\t\"say \"\"hi\"\"\"\t")
    );
    assert_eq!(said(&f), "Copied row 1 (4 values).");

    select_cell(&mut f, 0, 3);
    f.cx.simulate_keystrokes("ctrl-c");
    assert!(
        clipboard(&mut f).unwrap().starts_with("7\t"),
        "NULL leaves the clipboard alone"
    );
    assert_eq!(said(&f), "Nothing copied: the cell is NULL.");
}

/// Right-click on a grid cell selects it and opens a menu: copy value, row,
/// column name, the whole column, or open the value viewer. Keys work in it.
#[gpui::test]
fn row_numbers_and_the_cell_copy_menu(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    set_sql(
        &mut f,
        "select 1 as id, 'a' as name union all select 2, 'b' union all select 3, null;",
    );
    click(&mut f, "run");
    wait(&mut f, "ran", finished);
    let said = |f: &Fixture| {
        f.ws.read_with(&f.cx, |w, _| w.doc.messages.last().unwrap().text.clone())
    };
    let selected = |f: &Fixture| f.ws.read_with(&f.cx, |w, cx| w.selected_data_cell(cx));

    // Row numbers sit before the data and are not part of the selection.
    assert!(on_screen(&mut f, "rownum-2"), "row 3 is numbered");
    click(&mut f, "rownum-1");
    assert_eq!(selected(&f), None, "a row number is not a cell");
    right_click(&mut f, "rownum-1");
    assert!(!on_screen(&mut f, "cell-menu"), "and has no cell menu");

    right_click(&mut f, "cell-1-1");
    assert!(on_screen(&mut f, "cell-menu"), "the menu opens on a cell");
    assert_eq!(selected(&f), Some((1, 1)), "and the cell is selected");
    // Second to last: Copy column (3 values), NULL as an empty line.
    f.cx.simulate_keystrokes("up up enter");
    f.cx.run_until_parked();
    assert!(!on_screen(&mut f, "cell-menu"), "picking closes it");
    assert_eq!(clipboard(&mut f).as_deref(), Some("a\nb\n"));
    assert_eq!(said(&f), "Copied 3 values of name.");

    right_click(&mut f, "cell-0-0");
    f.cx.simulate_keystrokes("down enter");
    f.cx.run_until_parked();
    assert_eq!(clipboard(&mut f).as_deref(), Some("1"), "Copy value");

    right_click(&mut f, "cell-2-1");
    f.cx.simulate_keystrokes("down down down enter");
    f.cx.run_until_parked();
    assert_eq!(
        clipboard(&mut f).as_deref(),
        Some("name"),
        "Copy column name"
    );

    right_click(&mut f, "cell-1-0");
    f.cx.simulate_keystrokes("down down enter");
    f.cx.run_until_parked();
    assert_eq!(clipboard(&mut f).as_deref(), Some("2\tb"), "Copy row");

    right_click(&mut f, "cell-1-1");
    f.cx.simulate_keystrokes("up enter");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        let p = w.doc.value_panel.as_ref().expect("the value viewer opens");
        assert_eq!((p.row, p.col), (1, 1));
    });

    right_click(&mut f, "cell-0-1");
    f.cx.simulate_keystrokes("escape");
    f.cx.run_until_parked();
    assert!(!on_screen(&mut f, "cell-menu"), "Esc closes it");
}

// ---- terminal selection --------------------------------------------------------

/// Double-click selects a word, drag selects across lines, Ctrl+Shift+C
/// copies (and ends the selection); right-click pastes when nothing is
/// selected and copies when something is.
#[gpui::test]
fn terminal_text_is_selected_copied_and_pasted_with_the_mouse(cx: &mut TestAppContext) {
    use gpui_kit::{
        AppContext as _, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    };
    let mut f = setup(cx, Environment::Local);
    let (term, feed, mut rx) = olv_term::Terminal::remote(80, 24);
    let ws = f.ws.clone();
    let view = f.cx.update(|window, cx| {
        let view = cx.new(|cx| {
            crate::terminal_view::TerminalView::from_terminal("remote".into(), Ok(term), window, cx)
        });
        ws.update(cx, |w, cx| {
            w.tabs.push(super::MainTab::Terminal(view.clone()));
            let n = w.tabs.len() - 1;
            w.activate_tab(n, window, cx);
        });
        view
    });
    feed.feed(b"select id from orders\r\nrow two here");
    for _ in 0..3 {
        f.cx.executor().advance_clock(crate::io::TICK);
        f.cx.run_until_parked();
    }
    let at = |f: &mut Fixture, col: usize, row: usize| {
        view.read_with(&f.cx, |t, _| t.cell_center(col, row))
            .expect("laid out")
    };
    let down = |f: &mut Fixture, pos, button, click_count| {
        f.cx.simulate_event(MouseDownEvent {
            button,
            position: pos,
            modifiers: Modifiers::default(),
            click_count,
            first_mouse: false,
        });
    };
    let up = |f: &mut Fixture, pos| {
        f.cx.simulate_event(MouseUpEvent {
            button: MouseButton::Left,
            position: pos,
            modifiers: Modifiers::default(),
            click_count: 1,
        });
        f.cx.run_until_parked();
    };

    // Double-click "from".
    let p = at(&mut f, 11, 0);
    down(&mut f, p, MouseButton::Left, 2);
    up(&mut f, p);
    f.cx.simulate_keystrokes("ctrl-shift-c");
    assert_eq!(clipboard(&mut f).as_deref(), Some("from"));

    // Drag from "id" to the end of "two".
    let (a, b) = (at(&mut f, 7, 0), at(&mut f, 6, 1));
    down(&mut f, a, MouseButton::Left, 1);
    f.cx.simulate_event(MouseMoveEvent {
        position: b,
        pressed_button: Some(MouseButton::Left),
        modifiers: Modifiers::default(),
    });
    up(&mut f, b);
    f.cx.executor().advance_clock(crate::io::TICK);
    f.cx.run_until_parked();
    assert!(
        view.read_with(&f.cx, |t, _| t.snapshot().has_selection),
        "drawn selected"
    );
    // Right-click with a selection copies it.
    down(&mut f, b, MouseButton::Right, 1);
    assert_eq!(
        clipboard(&mut f).as_deref(),
        Some("id from orders\nrow two")
    );

    // Nothing selected now: right-click pastes. Two lines into a shell that
    // does not mark pastes would run the first at once, so it asks first.
    while rx.try_recv().is_ok() {}
    down(&mut f, b, MouseButton::Right, 1);
    assert!(on_screen(&mut f, "paste-ask"));
    assert!(rx.try_recv().is_err(), "nothing sent before the answer");
    f.cx.simulate_keystrokes("escape");
    assert!(!on_screen(&mut f, "paste-ask"));
    assert!(rx.try_recv().is_err(), "Esc pastes nothing");

    down(&mut f, b, MouseButton::Right, 1);
    click(&mut f, "paste-yes");
    let sent = |rx: &mut tokio::sync::mpsc::UnboundedReceiver<olv_term::RemoteInput>| match rx
        .try_recv()
    {
        Ok(olv_term::RemoteInput::Bytes(b)) => String::from_utf8(b).unwrap(),
        other => panic!("nothing pasted: {other:?}"),
    };
    assert_eq!(
        sent(&mut rx),
        "id from orders\rrow two",
        "line ends become Enter"
    );

    // One line goes straight in, with no question.
    f.cx.update(|_, cx| {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("ls -la".into()))
    });
    f.cx.simulate_keystrokes("ctrl-shift-v");
    assert!(!on_screen(&mut f, "paste-ask"));
    assert_eq!(sent(&mut rx), "ls -la");
}

/// The terminal follows the window: a smaller window gives fewer columns
/// and rows, and the program is told the new size.
#[gpui::test]
fn terminal_follows_the_window_size(cx: &mut TestAppContext) {
    use gpui_kit::AppContext as _;
    let mut f = setup(cx, Environment::Local);
    let (term, _feed, mut rx) = olv_term::Terminal::remote(80, 24);
    let ws = f.ws.clone();
    let view = f.cx.update(|window, cx| {
        let view = cx.new(|cx| {
            crate::terminal_view::TerminalView::from_terminal("remote".into(), Ok(term), window, cx)
        });
        ws.update(cx, |w, cx| {
            w.tabs.push(super::MainTab::Terminal(view.clone()));
            let n = w.tabs.len() - 1;
            w.activate_tab(n, window, cx);
        });
        view
    });
    let settle = |f: &mut Fixture| {
        for _ in 0..3 {
            f.cx.executor().advance_clock(crate::io::TICK);
            f.cx.run_until_parked();
        }
    };
    settle(&mut f);
    let size = |f: &Fixture| view.read_with(&f.cx, |t, _| (t.snapshot().cols, t.snapshot().rows));
    let (cols, rows) = size(&f);
    let last_resize = |rx: &mut tokio::sync::mpsc::UnboundedReceiver<olv_term::RemoteInput>| {
        let mut last = None;
        while let Ok(m) = rx.try_recv() {
            if let olv_term::RemoteInput::Resize { cols, rows } = m {
                last = Some((cols as usize, rows as usize));
            }
        }
        last
    };
    assert_eq!(
        last_resize(&mut rx),
        Some((cols, rows)),
        "fitted to the tab at once"
    );

    let view_size = f.cx.update(|w, _| w.viewport_size());
    f.cx.simulate_resize(gpui::size(view_size.width * 0.75, view_size.height * 0.75));
    settle(&mut f);
    let (c2, r2) = size(&f);
    assert!(c2 < cols && r2 < rows, "{cols}x{rows} → {c2}x{r2}");
    assert_eq!(last_resize(&mut rx), Some((c2, r2)), "the program is told");
}

// ---- macros -------------------------------------------------------------------------

/// Writes `<data>/macros/<name>.rhai` and reads the folder again.
fn write_macro(f: &mut Fixture, name: &str, text: &str) {
    let dir = f._dir.path().join("macros");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{name}.rhai")), text).unwrap();
    f.ws.update(&mut f.cx, |w, cx| w.refresh_macros(cx));
}

fn macro_view(w: &Workspace, name: &str, cx: &gpui_kit::App) -> Option<Entity<super::MacroView>> {
    w.tabs.iter().find_map(|t| match t {
        super::MainTab::Macro(m) if m.read(cx).name == name => Some(m.clone()),
        _ => None,
    })
}

/// Waits for a macro run to end and returns its log as "name status" lines.
fn macro_done(f: &mut Fixture, name: &str) -> (olv_macro::Outcome, Vec<String>) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        f.cx.executor().advance_clock(crate::io::TICK);
        f.cx.run_until_parked();
        let out = f.cx.update(|_, cx| {
            let w = f.ws.read(cx);
            let v = macro_view(w, name, cx)?;
            let run = v.read(cx).run.as_ref()?;
            let o = run.outcome.clone()?;
            let log = run
                .rows
                .iter()
                .map(|r| format!("{} {:?}", r.name, r.status))
                .collect::<Vec<_>>();
            Some((o, log))
        });
        if let Some(o) = out {
            return o;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "macro {name} did not end"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Waits until a run of `name` asks the user something.
fn macro_waiting(f: &mut Fixture, name: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        f.cx.executor().advance_clock(crate::io::TICK);
        f.cx.run_until_parked();
        let asking = f.cx.update(|_, cx| {
            let w = f.ws.read(cx);
            macro_view(w, name, cx)
                .and_then(|v| v.read(cx).run.as_ref().map(|r| r.waiting.is_some()))
                .unwrap_or(false)
        });
        if asking {
            return;
        }
        if std::time::Instant::now() >= deadline {
            let state = f.cx.update(|_, cx| {
                let w = f.ws.read(cx);
                macro_view(w, name, cx).map(|v| {
                    let v = v.read(cx);
                    let run = v.run.as_ref();
                    format!(
                        "{:?} {:?}",
                        run.map(|r| r
                            .rows
                            .iter()
                            .map(|r| (r.name, r.status, r.output.clone()))
                            .collect::<Vec<_>>()),
                        run.and_then(|r| r.outcome.clone())
                    )
                })
            });
            panic!("macro {name} never asked: {state:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn run_macro(f: &mut Fixture, name: &str) {
    let a = super::RunMacro { name: name.into() };
    f.cx.dispatch_action(a);
}

#[gpui::test]
fn a_macro_runs_its_steps_and_logs_each(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let out = f._dir.path().join("out").join("items-{date}.csv");
    let out = out.to_string_lossy().replace('\\', "/");
    write_macro(
        &mut f,
        "report",
        &format!(
            "//! description: count the items, add one, save a CSV\n\
             let db = connect(\"test-db\");\n\
             let r = run_sql(db, \"select * from items order by id\");\n\
             assert(r.count == 3, \"three items\");\n\
             run_sql(db, \"insert into items (name) values ('d')\");\n\
             save(r, \"csv\", \"{out}\");\n\
             print(`saved ${{r.count}}`);\n"
        ),
    );
    // The palette lists it, by name.
    f.cx.simulate_keystrokes("ctrl-shift-r");
    f.cx.run_until_parked();
    let names = f.ws.read_with(&f.cx, |w, _| {
        w.palette_entries()
            .into_iter()
            .map(|e| e.0)
            .collect::<Vec<_>>()
    });
    assert!(names.iter().any(|n| n == "Run macro: report"), "{names:?}");
    assert!(names.iter().any(|n| n == "Dry run macro: report"));
    f.cx.simulate_keystrokes("escape");

    run_macro(&mut f, "report");
    let (outcome, log) = macro_done(&mut f, "report");
    assert!(
        matches!(outcome, olv_macro::Outcome::Finished { .. }),
        "{outcome:?} {log:?}"
    );
    assert_eq!(
        log,
        [
            "connect Ok",
            "run_sql Ok",
            "assert Ok",
            "run_sql Ok",
            "save Ok",
            "print Ok"
        ]
    );
    assert_eq!(count_items(&f), 4, "the insert ran");
    let saved = std::fs::read_dir(f._dir.path().join("out"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let csv = std::fs::read_to_string(saved).unwrap();
    assert!(csv.starts_with("id,name"), "{csv}");
    assert_eq!(csv.lines().count(), 4);
    // The macro tab is in front, its end said in Messages and a notice.
    f.ws.read_with(&f.cx, |w, cx| {
        assert!(matches!(w.tabs[w.active_tab], super::MainTab::Macro(_)));
        assert!(w
            .toast
            .as_ref()
            .is_some_and(|t| t.contains("report finished")));
        assert_eq!(w.macro_status.get("report"), Some(&olv_macro::Status::Ok));
        let _ = cx;
    });
}

#[gpui::test]
fn a_dry_run_lists_the_steps_and_runs_nothing(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    write_macro(
        &mut f,
        "cleanup",
        "let db = connect(\"test-db\");\n\
         let n = run_sql(db, \"select count(*) from items\");\n\
         run_sql(db, \"delete from items\");\n\
         let t = open_terminal(\"local\");\n\
         run_shell(t, \"echo hi\");\n",
    );
    f.cx.dispatch_action(super::DryRunMacro {
        name: "cleanup".into(),
    });
    f.cx.run_until_parked();
    let steps = f.cx.update(|_, cx| {
        let v = macro_view(f.ws.read(cx), "cleanup", cx).expect("the macro tab opened");
        let dry = v
            .read(cx)
            .dry
            .clone()
            .expect("a dry run")
            .expect("it compiles");
        dry.iter()
            .map(|s| format!("{} {} {}", s.line, s.name, s.kind.word()))
            .collect::<Vec<_>>()
    });
    assert_eq!(
        steps,
        [
            "1 connect connect",
            "2 run_sql reads",
            "3 run_sql writes",
            "4 open_terminal connect",
            "5 run_shell shell"
        ]
    );
    assert_eq!(count_items(&f), 3, "nothing ran");
    assert!(on_screen(&mut f, "dry-step-2"));
    // A broken script says where.
    write_macro(&mut f, "broken", "let x = ;\n");
    f.cx.dispatch_action(super::DryRunMacro {
        name: "broken".into(),
    });
    f.cx.run_until_parked();
    let err = f.cx.update(|_, cx| {
        let v = macro_view(f.ws.read(cx), "broken", cx).unwrap();
        v.read(cx).dry.clone().unwrap().unwrap_err()
    });
    assert!(err.contains("line 1"), "{err}");
}

#[gpui::test]
fn a_macro_asks_before_writing_on_prod(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Prod);
    let script = "let db = connect(\"test-db\");\n\
                  run_sql(db, \"insert into items (name) values ('p')\");\n\
                  run_sql(db, \"insert into items (name) values ('q')\");\n";
    write_macro(&mut f, "fix", script);
    // No: nothing is written and the macro stops.
    run_macro(&mut f, "fix");
    macro_waiting(&mut f, "fix");
    assert!(on_screen(&mut f, "macro-confirm"));
    f.cx.simulate_keystrokes("escape");
    let (outcome, _) = macro_done(&mut f, "fix");
    assert!(
        matches!(outcome, olv_macro::Outcome::Stopped { .. }),
        "{outcome:?}"
    );
    assert_eq!(count_items(&f), 3);

    // Yes, with the connection's name typed: the first write asks, the
    // second does not.
    run_macro(&mut f, "fix");
    f.cx.run_until_parked();
    macro_waiting(&mut f, "fix");
    f.cx.simulate_keystrokes("enter");
    f.cx.run_until_parked();
    assert_eq!(count_items(&f), 3, "Enter alone does not confirm on Prod");
    f.cx.simulate_input("test-db");
    f.cx.simulate_keystrokes("enter");
    let (outcome, log) = macro_done(&mut f, "fix");
    assert!(
        matches!(outcome, olv_macro::Outcome::Finished { .. }),
        "{outcome:?} {log:?}"
    );
    assert_eq!(count_items(&f), 5);
}

#[gpui::test]
fn a_macro_refuses_writes_on_a_read_only_connection(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    f.ws.update(&mut f.cx, |w, _| {
        let mut c = w.store.all()[0].clone();
        c.read_only = Some(true);
        w.store.upsert(c).unwrap();
    });
    write_macro(
        &mut f,
        "ro",
        "let db = connect(\"test-db\");\nrun_sql(db, \"delete from items\");\n",
    );
    run_macro(&mut f, "ro");
    let (outcome, log) = macro_done(&mut f, "ro");
    match outcome {
        olv_macro::Outcome::Failed { error, line, .. } => {
            assert!(error.contains("read-only"), "{error}");
            assert_eq!(line, Some(2));
        }
        o => panic!("{o:?}"),
    }
    assert_eq!(log, ["connect Ok", "run_sql Failed"]);
    assert_eq!(count_items(&f), 3);
    assert!(on_screen(&mut f, "macro-error"));
}

#[gpui::test]
fn a_macro_prompt_and_its_answer(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    write_macro(
        &mut f,
        "ask",
        "let db = connect(\"test-db\");\n\
         let n = prompt(\"Name of the new item?\");\n\
         run_sql(db, `insert into items (name) values ('${n}')`);\n",
    );
    run_macro(&mut f, "ask");
    macro_waiting(&mut f, "ask");
    assert!(on_screen(&mut f, "macro-prompt"));
    f.cx.simulate_input("zed");
    f.cx.simulate_keystrokes("enter");
    let (outcome, _) = macro_done(&mut f, "ask");
    assert!(
        matches!(outcome, olv_macro::Outcome::Finished { .. }),
        "{outcome:?}"
    );
    let conn = rusqlite::Connection::open(&f.db).unwrap();
    let last: String = conn
        .query_row("select name from items order by id desc limit 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(last, "zed");
}

#[gpui::test]
fn stop_ends_a_running_macro(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    write_macro(&mut f, "spin", "let x = 0;\nloop { x += 1; }\n");
    run_macro(&mut f, "spin");
    f.cx.run_until_parked();
    let running = f.cx.update(|_, cx| {
        macro_view(f.ws.read(cx), "spin", cx).is_some_and(|v| v.read(cx).running())
    });
    assert!(running);
    // A running macro's tab stays open.
    let ix = f.ws.read_with(&f.cx, |w, _| w.active_tab);
    f.cx.update(|window, cx| f.ws.update(cx, |w, cx| w.close_tab(ix, window, cx)));
    assert!(f
        .cx
        .update(|_, cx| macro_view(f.ws.read(cx), "spin", cx).is_some()));
    f.cx.simulate_keystrokes("ctrl-.");
    let (outcome, _) = macro_done(&mut f, "spin");
    assert!(
        matches!(outcome, olv_macro::Outcome::Stopped { .. }),
        "{outcome:?}"
    );
}

#[gpui::test]
fn a_macro_shortcut_and_on_connect(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    write_macro(
        &mut f,
        "keyed",
        "//! key: ctrl-alt-9\nlet db = connect(\"test-db\");\nrun_sql(db, \"insert into items (name) values ('k')\");\n",
    );
    f.cx.simulate_keystrokes("ctrl-alt-9");
    let (outcome, _) = macro_done(&mut f, "keyed");
    assert!(
        matches!(outcome, olv_macro::Outcome::Finished { .. }),
        "{outcome:?}"
    );
    assert_eq!(count_items(&f), 4);

    // on_connect: runs when test-db connects, behind the SQL tab.
    write_macro(
        &mut f,
        "hello",
        "//! on_connect: test-db\nlet db = connect(\"test-db\");\nrun_sql(db, \"insert into items (name) values ('h')\");\n",
    );
    let id = f.ws.read_with(&f.cx, |w, _| w.store.all()[0].id);
    // A new SQL tab connecting to it.
    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| {
            w.open_query_tab(None, "", window, cx);
            w.connect(id, window, cx);
        })
    });
    let (outcome, _) = macro_done(&mut f, "hello");
    // It ran behind the SQL tab, which stays in front.
    f.ws.read_with(&f.cx, |w, _| {
        assert!(matches!(w.tabs[w.active_tab], super::MainTab::Query(_)));
    });
    assert!(
        matches!(outcome, olv_macro::Outcome::Finished { .. }),
        "{outcome:?}"
    );
    assert_eq!(count_items(&f), 5);
}

#[gpui::test]
fn new_macro_writes_the_template_and_saves(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    f.cx.dispatch_action(super::NewMacro);
    f.cx.run_until_parked();
    let path = f._dir.path().join("macros").join("new-macro.rhai");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("connect(\"test-db\")"), "{text}");
    // Typing marks it unsaved; Ctrl+S writes it.
    f.cx.simulate_input("// more\n");
    f.cx.run_until_parked();
    let dirty = f.cx.update(|_, cx| {
        macro_view(f.ws.read(cx), "new-macro", cx).is_some_and(|v| v.read(cx).dirty(cx))
    });
    assert!(dirty);
    f.cx.simulate_keystrokes("ctrl-s");
    f.cx.run_until_parked();
    assert!(std::fs::read_to_string(&path).unwrap().contains("// more"));
    // The Macros page lists it.
    f.cx.dispatch_action(super::ShowMacros);
    assert!(on_screen(&mut f, "macro-row-0"));
}

#[gpui::test]
fn a_macro_opens_a_terminal_and_a_results_tab(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    write_macro(
        &mut f,
        "tabs",
        "let db = connect(\"test-db\");\n\
         let r = run_sql(db, \"select * from items order by id\");\n\
         let t = open_terminal(\"local\");\n\
         run_shell(t, \"echo olv-$((40+2))\");\n\
         open_tab(r, \"Items\");\n\
         notify(\"all done\");\n",
    );
    run_macro(&mut f, "tabs");
    let (outcome, log) = macro_done(&mut f, "tabs");
    assert!(
        matches!(outcome, olv_macro::Outcome::Finished { .. }),
        "{outcome:?} {log:?}"
    );
    f.ws.read_with(&f.cx, |w, cx| {
        // The macro stays in front; the terminal and the rows wait beside it.
        assert!(
            matches!(&w.tabs[w.active_tab], super::MainTab::Macro(m) if m.read(cx).name == "tabs")
        );
        assert!(w
            .tabs
            .iter()
            .any(|t| matches!(t, super::MainTab::Terminal(_))));
        let items = w
            .parked
            .iter()
            .chain(std::iter::once(&w.doc))
            .find(|d| d.title == "Items")
            .expect("a results tab");
        assert_eq!(items.table.read(cx).delegate().result.rows.len(), 3);
        assert!(w.toast.as_ref().is_some_and(|t| t.contains("tabs")));
    });
}

/// A client key with a passphrase: the dialog takes it (masked), Test
/// connection uses it, Save puts it in the keychain (never in the file),
/// and it goes when the key file or the connection goes. The sign-in part
/// needs the TLS lab (`OLV_TEST_PG_TLS`) and openssl.
#[gpui::test]
fn a_key_passphrase_goes_to_the_keychain(cx: &mut TestAppContext) {
    use olv_core::SecretStore as _;
    let mut f = setup(cx, Environment::Local);
    let lab = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tls-lab");
    let lab_url = std::env::var("OLV_TEST_PG_TLS").ok();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let passphrase = format!("pp-{nanos:x}");
    let enc = std::env::temp_dir().join(format!("olv-journey-{nanos:x}.key"));
    let made = lab.join("client.key").exists()
        && std::process::Command::new("openssl")
            .args(["pkcs8", "-topk8", "-v2", "aes-256-cbc", "-in"])
            .arg(lab.join("client.key"))
            .arg("-out")
            .arg(&enc)
            .arg("-passout")
            .arg(format!("pass:{passphrase}"))
            .output()
            .is_ok_and(|o| o.status.success());
    if !made {
        // No lab certificates: any file stands in for the key.
        std::fs::write(&enc, "not used").unwrap();
    }
    let path = |p: &std::path::Path| p.to_string_lossy().into_owned();
    let (mut pg, password) = match &lab_url {
        Some(url) => pg_config(url),
        None => {
            // No lab: a complete address, so the form can save it.
            let mut c = ConnectionConfig::new("certs", olv_core::Engine::Postgres);
            c.host = Some("127.0.0.1".into());
            c.port = Some(5432);
            c.database = Some("postgres".into());
            (c, String::new())
        }
    };
    pg.user = Some("certuser".into());
    pg.tls = Some(olv_core::TlsSettings {
        mode: olv_core::TlsMode::VerifyFull,
        ca_file: Some(path(&enc)),
        cert_file: Some(path(&enc)),
        key_file: Some(path(&enc)),
        ..Default::default()
    });
    if made {
        let t = pg.tls.as_mut().unwrap();
        t.ca_file = Some(path(&lab.join("ca.crt")));
        t.cert_file = Some(path(&lab.join("client.crt")));
    }
    let secrets = Arc::new(MemorySecrets::default());
    let id = pg.id;
    let pp_id = olv_core::key_passphrase_id(id);
    f.ws.update(&mut f.cx, |w, _| {
        w.store.upsert(pg.clone()).unwrap();
        w.secrets = secrets.clone();
    });
    let _ = password;
    let ws = f.ws.clone();
    let edit = |f: &mut Fixture| {
        let ws = f.ws.clone();
        f.cx.update(|window, cx| ws.update(cx, |w, cx| w.edit_connection(id, window, cx)));
        f.cx.run_until_parked();
    };
    let field = |f: &Fixture| {
        f.ws.read_with(&f.cx, |w, _| {
            w.form.as_ref().unwrap().key_passphrase.clone()
        })
    };
    let hint = |f: &Fixture| {
        let e = field(f);
        f.ws.read_with(&f.cx, |_, cx| {
            e.read(cx).presentation().placeholder().to_string()
        })
    };
    edit(&mut f);
    assert!(on_screen(&mut f, "key-passphrase"));
    assert_eq!(hint(&f), "Only if the key has one");

    if made && lab_url.is_some() {
        // certuser signs in with the certificate alone: no password.
        click(&mut f, "form-test");
        wait(
            &mut f,
            "test failed",
            |w| matches!(&w.form.as_ref().unwrap().test, ConnTest::Failed(m) if m.contains("Key passphrase")),
        );
        let e = field(&f);
        let p = passphrase.clone();
        f.cx.update(|window, cx| e.update(cx, |s, cx| s.set_value(p, window, cx)));
        click(&mut f, "form-test");
        wait(
            &mut f,
            "test passed",
            |w| matches!(&w.form.as_ref().unwrap().test, ConnTest::Ok(m) if m.contains("· TLS ·")),
        );
    } else {
        let e = field(&f);
        let p = passphrase.clone();
        f.cx.update(|window, cx| e.update(cx, |s, cx| s.set_value(p, window, cx)));
    }
    click(&mut f, "form-save");
    assert!(f.ws.read_with(&f.cx, |w, _| w.form.is_none()), "saved");
    assert_eq!(
        secrets.get(pp_id).unwrap().as_deref(),
        Some(passphrase.as_str())
    );
    let saved = f.ws.read_with(&f.cx, |w, _| {
        std::fs::read_to_string(w.store.path()).unwrap()
    });
    assert!(!saved.contains(&passphrase), "never in the file");

    // Editing again: kept, and an empty field keeps it.
    edit(&mut f);
    assert_eq!(hint(&f), "Saved in the keychain (type to change)");
    click(&mut f, "form-save");
    assert_eq!(
        secrets.get(pp_id).unwrap().as_deref(),
        Some(passphrase.as_str())
    );

    // No client key any more: the passphrase goes too.
    edit(&mut f);
    let (cert, key) = f.ws.read_with(&f.cx, |w, _| {
        let form = w.form.as_ref().unwrap();
        (form.cert_file.clone(), form.key_file.clone())
    });
    f.cx.update(|window, cx| {
        cert.update(cx, |s, cx| s.set_value(String::new(), window, cx));
        key.update(cx, |s, cx| s.set_value(String::new(), window, cx));
    });
    click(&mut f, "form-save");
    assert_eq!(secrets.get(pp_id).unwrap(), None);

    // And with the connection.
    secrets.set(pp_id, "again").unwrap();
    f.cx.update(|_, cx| ws.update(cx, |w, cx| w.delete_connection(id, cx)));
    assert_eq!(secrets.get(pp_id).unwrap(), None);
    let _ = std::fs::remove_file(&enc);
}

/// The column's values as shown, top to bottom.
fn shown_column(f: &Fixture, col: usize) -> Vec<String> {
    f.ws.read_with(&f.cx, |w, cx| {
        let d = w.doc.table.read(cx).delegate();
        (0..d.shown())
            .map(|r| d.value(r, col).map(|v| v.to_string()).unwrap_or_default())
            .collect()
    })
}

fn footer_words(f: &Fixture) -> Vec<String> {
    f.ws.read_with(&f.cx, |w, cx| {
        w.view_footer(cx).into_iter().map(|(_, s)| s).collect()
    })
}

/// A header click sorts the rows here: ascending, descending, then back
/// to the server's order. Numbers by value, NULLs last both ways; the
/// arrow and the footer say so; copy takes the row as shown.
#[gpui::test]
fn clicking_a_header_sorts_the_rows(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "connected", |w| {
        matches!(w.doc.conn, ConnState::Connected { .. })
    });
    set_sql(
        &mut f,
        "select column1 as n, column2 as name from (values (10, 'b'), (2, null), (9.5, 'A'), (null, 'c'));",
    );
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "rows", finished);
    assert_eq!(shown_column(&f, 0), ["10", "2", "9.5", "NULL"]);
    assert!(!on_screen(&mut f, "sorted-0"));

    click(&mut f, "th-0");
    assert_eq!(shown_column(&f, 0), ["2", "9.5", "10", "NULL"]);
    assert!(on_screen(&mut f, "sorted-0"), "the arrow shows");
    assert_eq!(footer_words(&f), ["Sorted here by n, ascending"]);

    click(&mut f, "th-0");
    assert_eq!(shown_column(&f, 0), ["10", "9.5", "2", "NULL"]);
    assert_eq!(footer_words(&f), ["Sorted here by n, descending"]);

    // Copy follows what is on screen.
    f.cx.update(|_, cx| {
        f.ws.update(cx, |w, cx| {
            w.doc.table.update(cx, |t, cx| {
                t.set_selected_cell(1, crate::grid::grid_col(1), cx)
            })
        })
    });
    f.cx.simulate_keystrokes("ctrl-shift-c");
    let copied =
        f.cx.update(|_, cx| cx.read_from_clipboard().and_then(|c| c.text()));
    assert_eq!(copied.as_deref(), Some("9.5\tA"));

    click(&mut f, "th-0");
    assert_eq!(shown_column(&f, 0), ["10", "2", "9.5", "NULL"], "as sent");
    assert!(!on_screen(&mut f, "sorted-0"));
    assert!(footer_words(&f).is_empty());

    // Text ignores case; another column takes the sort over.
    click(&mut f, "th-1");
    assert_eq!(shown_column(&f, 1), ["A", "b", "c", "NULL"]);
    assert!(on_screen(&mut f, "sorted-1") && !on_screen(&mut f, "sorted-0"));

    // A new run starts unsorted.
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "rows", finished);
    assert_eq!(shown_column(&f, 0), ["10", "2", "9.5", "NULL"]);
    assert!(footer_words(&f).is_empty());
}

/// Many rows sort off the UI thread: the footer says "Sorting…" until the
/// rows are in order.
#[gpui::test]
fn a_big_sort_runs_in_the_background(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "connected", |w| {
        matches!(w.doc.conn, ConnState::Connected { .. })
    });
    // Bigger than the result, so all of it is loaded (no "more rows").
    f.ws.update(&mut f.cx, |w, _| w.page_rows = 40_000);
    set_sql(
        &mut f,
        "with recursive n(x) as (select 1 union all select x + 1 from n where x < 30000) select x from n;",
    );
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "rows", finished);
    assert_eq!(rows(&f), 30_000);
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.sort_column(0, window, cx)));
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.sort_column(0, window, cx)));
    assert!(
        f.ws.read_with(&f.cx, |w, _| w.doc.sorting),
        "off the UI thread"
    );
    assert_eq!(footer_words(&f), ["Sorting…"]);
    wait(&mut f, "sorted", |w| !w.doc.sorting);
    let top = shown_column(&f, 0);
    assert_eq!(
        &top[..3],
        ["30000", "29999", "29998"],
        "only the last sort counts"
    );
    assert_eq!(footer_words(&f), ["Sorted here by x, descending"]);
}

/// The filter row: Ctrl+F in the grid opens it with the cursor in it;
/// typing keeps the loaded rows that match (any column, ignoring case);
/// a column and "is NULL" narrow it; no match says so; Esc brings every
/// row back. With a sort, both apply.
#[gpui::test]
fn the_filter_row_keeps_matching_rows(cx: &mut TestAppContext) {
    use olv_grid::view::FilterOp;
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "connected", |w| {
        matches!(w.doc.conn, ConnState::Connected { .. })
    });
    set_sql(
        &mut f,
        "select column1 as id, column2 as name from (values (1, 'Alice Smith'), (2, null), (10, 'bob'), (11, 'Smithers'));",
    );
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "rows", finished);
    assert!(!on_screen(&mut f, "filter-bar"));
    assert!(on_screen(&mut f, "filter-results"), "the Filter button");

    // Ctrl+F from the grid.
    let ws = f.ws.clone();
    f.cx.update(|window, cx| {
        let focus = gpui_kit::Focusable::focus_handle(&ws.read(cx).doc.table, cx);
        focus.focus(window, cx);
    });
    f.cx.simulate_keystrokes("ctrl-f");
    assert!(on_screen(&mut f, "filter-bar"));
    f.cx.simulate_input("SMITH");
    f.cx.run_until_parked();
    assert_eq!(shown_column(&f, 0), ["1", "11"]);
    assert_eq!(footer_words(&f), ["2 of 4 shown"]);

    // Sorted too: both apply.
    click(&mut f, "th-0");
    click(&mut f, "th-0");
    assert_eq!(shown_column(&f, 0), ["11", "1"]);
    click(&mut f, "th-0");

    // One column: "1" in the id column only.
    let input = f.ws.read_with(&f.cx, |w, _| {
        w.doc.filter_bar.as_ref().unwrap().input.clone()
    });
    f.cx.update(|window, cx| input.update(cx, |s, cx| s.set_value("1".to_owned(), window, cx)));
    f.cx.update(|_, cx| ws.update(cx, |w, cx| w.set_filter_col(Some(0), cx)));
    assert_eq!(shown_column(&f, 0), ["1", "10", "11"]);
    f.cx.update(|window, cx| {
        ws.update(cx, |w, cx| {
            w.set_filter_col(Some(1), cx);
            w.set_filter_op(FilterOp::IsNull, window, cx)
        })
    });
    assert_eq!(shown_column(&f, 0), ["2"]);

    // Nothing matches: the grid says so.
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.set_filter_op(FilterOp::Equals, window, cx)));
    f.cx.update(|window, cx| {
        input.update(cx, |s, cx| s.set_value("nobody".to_owned(), window, cx))
    });
    f.cx.update(|_, cx| ws.update(cx, |w, cx| w.apply_filter(cx)));
    assert!(shown_column(&f, 0).is_empty());
    assert!(on_screen(&mut f, "no-match"));
    assert_eq!(footer_words(&f), ["0 of 4 shown"]);

    // Esc: the row closes, every row is back.
    f.cx.update(|window, cx| input.update(cx, |s, cx| s.focus(window, cx)));
    f.cx.simulate_keystrokes("escape");
    assert!(!on_screen(&mut f, "filter-bar"));
    assert_eq!(shown_column(&f, 0), ["1", "2", "10", "11"]);
    assert!(footer_words(&f).is_empty());

    // The button opens it; a new run closes it.
    click(&mut f, "filter-results");
    assert!(on_screen(&mut f, "filter-bar"));
    set_sql(&mut f, "select 1 as x;");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "rows", finished);
    assert!(!on_screen(&mut f, "filter-bar"));
}

/// More rows wait on the server: a header click asks. "Here" sorts the
/// loaded page; "on the server" runs the query again with ORDER BY (by
/// position) and the arrow and footer say the server sorted it; the third
/// click can run it again without the sort.
#[gpui::test]
fn a_partial_result_can_sort_on_the_server(cx: &mut TestAppContext) {
    use olv_grid::view::Sort;
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "connected", |w| {
        matches!(w.doc.conn, ConnState::Connected { .. })
    });
    let query = "with recursive n(x) as (select 1 union all select x + 1 from n where x < 1200) select x, 'r' || x as label from n;";
    set_sql(&mut f, query);
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "first page", finished);
    assert_eq!(rows(&f), 500);
    assert!(f.ws.read_with(&f.cx, |w, _| w.result_is_partial()));

    click(&mut f, "th-0");
    assert!(
        f.ws.read_with(&f.cx, |w, _| w.cell_menu.is_some()),
        "asks: here or on the server"
    );
    let ws = f.ws.clone();
    // Here: only the loaded 500.
    f.cx.update(|_, cx| {
        ws.update(cx, |w, cx| {
            w.cell_menu = None;
            w.sort_here(
                Some(Sort {
                    col: 0,
                    descending: true,
                }),
                cx,
            )
        })
    });
    assert_eq!(shown_column(&f, 0)[0], "500");
    f.cx.update(|_, cx| ws.update(cx, |w, cx| w.sort_here(None, cx)));

    // On the server: all 1,200, sorted there.
    f.cx.update(|window, cx| {
        ws.update(cx, |w, cx| {
            w.sort_on_server(
                Some(Sort {
                    col: 0,
                    descending: true,
                }),
                window,
                cx,
            )
        })
    });
    // Named while it runs, before the new columns come.
    assert_eq!(footer_words(&f), ["Sorted by the server by x, descending"]);
    wait(&mut f, "sorted run", finished);
    assert_eq!(&shown_column(&f, 0)[..2], ["1200", "1199"]);
    assert!(
        on_screen(&mut f, "sorted-0"),
        "the arrow shows the server's sort"
    );
    assert_eq!(footer_words(&f), ["Sorted by the server by x, descending"]);
    let sql =
        f.ws.read_with(&f.cx, |w, _| w.doc.result_sql.clone().unwrap());
    assert!(sql.ends_with("olv_sorted\norder by 1 desc"), "{sql}");

    // Another column on the server: wraps the user's query, not the last one.
    f.cx.update(|window, cx| {
        ws.update(cx, |w, cx| {
            w.sort_on_server(
                Some(Sort {
                    col: 1,
                    descending: false,
                }),
                window,
                cx,
            )
        })
    });
    wait(&mut f, "sorted run", finished);
    assert_eq!(
        &shown_column(&f, 1)[..3],
        ["r1", "r10", "r100"],
        "text order"
    );
    let sql =
        f.ws.read_with(&f.cx, |w, _| w.doc.result_sql.clone().unwrap());
    assert_eq!(sql.matches("olv_sorted").count(), 1, "{sql}");

    // Back to the query as written.
    click(&mut f, "th-1");
    click(&mut f, "th-1");
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.sort_on_server(None, window, cx)));
    wait(&mut f, "plain run", finished);
    assert_eq!(&shown_column(&f, 0)[..2], ["1", "2"]);
    assert!(!on_screen(&mut f, "sorted-1"));
    assert!(footer_words(&f).is_empty());
    assert_eq!(
        f.ws.read_with(&f.cx, |w, _| w.doc.result_sql.clone().unwrap()),
        query.trim_end_matches(';')
    );
}

/// Failure journey: the server refuses. One banner over the editor says it
/// plainly with Retry and Edit; the raw text is logged in Messages, not
/// repeated in the status bar, and the results tab is not switched away.
#[gpui::test]
fn a_refused_connection_shows_one_banner_with_the_fix(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    // Nothing listens on port 1.
    let mut pg = ConnectionConfig::new("down-pg", olv_core::Engine::Postgres);
    pg.host = Some("127.0.0.1".into());
    pg.port = Some(1);
    pg.user = Some("app".into());
    let id = pg.id;
    f.ws.update(&mut f.cx, |w, _| {
        w.store.upsert(pg).unwrap();
    });
    let ws = f.ws.clone();
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.open_connection(id, window, cx)));
    wait(&mut f, "connect failed", |w| {
        matches!(w.doc.conn, ConnState::Failed(_))
    });
    assert!(on_screen(&mut f, "conn-banner"));
    assert!(on_screen(&mut f, "conn-banner-retry"));
    assert!(on_screen(&mut f, "conn-banner-edit"));
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w.doc.output_tab == super::OutputTab::Results);
        assert!(w
            .doc
            .messages
            .iter()
            .any(|m| m.text.contains("Could not connect")));
    });

    // Edit connection opens the dialog on this connection.
    click(&mut f, "conn-banner-edit");
    assert_eq!(
        f.ws.read_with(&f.cx, |w, _| w.form.as_ref().and_then(|f| f.editing)),
        Some(id)
    );
}

/// Format lays the statement out one clause per line, and Ctrl+Z puts the
/// old text back. Nothing runs.
#[gpui::test]
fn format_lays_sql_out_and_undo_brings_it_back(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let sql = "select id, name from items where id > 1 order by name";
    set_sql(&mut f, sql);
    f.cx.simulate_keystrokes("shift-alt-f");
    let text = |f: &mut Fixture| {
        f.ws.read_with(&f.cx, |w, cx| w.doc.editor.read(cx).value().to_string())
    };
    let out = text(&mut f);
    assert!(out.contains("\nfrom items"), "{out}");
    assert!(out.contains("\nwhere"), "{out}");
    f.ws.read_with(&f.cx, |w, _| assert!(matches!(w.doc.run, RunState::Idle)));
    f.cx.simulate_keystrokes("ctrl-z");
    assert_eq!(text(&mut f), sql);
    click(&mut f, "format-sql");
    assert!(text(&mut f).contains("\nfrom items"));
}

/// "/" jumps to the side's find field, but in the editor it is just a "/".
#[gpui::test]
fn slash_jumps_to_find_but_types_in_the_editor(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    set_sql(&mut f, "");
    f.cx.simulate_keystrokes("/");
    let (value, filter) = f.ws.read_with(&f.cx, |w, cx| {
        (
            w.doc.editor.read(cx).value().to_string(),
            w.schema_filter.read(cx).value().to_string(),
        )
    });
    assert_eq!(value, "/", "typed into the editor");
    assert_eq!(filter, "");
    // From the result grid (not a text field) it jumps, even with the side hidden.
    set_sql(&mut f, "select 1 as n");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "the run", finished);
    f.cx.simulate_keystrokes("ctrl-b");
    select_cell(&mut f, 0, 0);
    f.cx.simulate_keystrokes("/");
    let focused = f.ws.update_in(&mut f.cx, |w, window, cx| {
        assert!(w.show_side, "the side opens");
        gpui::Focusable::focus_handle(w.schema_filter.read(cx), cx).is_focused(window)
    });
    assert!(focused, "the find field has the caret");
    f.cx.simulate_keystrokes("o r d");
    f.ws.read_with(&f.cx, |w, cx| assert_eq!(w.schema_filter.read(cx).value(), "ord"));
}

/// Explain reads the plan of the statement under the cursor; the statement
/// itself is not run and the editor is untouched.
#[gpui::test]
fn explain_shows_the_plan_without_running(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let sql = "delete from items where id = 1";
    set_sql(&mut f, sql);
    f.cx.simulate_keystrokes("ctrl-e");
    wait(&mut f, "the plan", finished);
    f.ws.read_with(&f.cx, |w, cx| {
        assert!(w.doc.log.last().is_some_and(|l| l.ok));
        assert!(w.doc.log.last().unwrap().sql.starts_with("EXPLAIN QUERY PLAN delete"));
        assert_eq!(w.doc.editor.read(cx).value().to_string(), sql);
    });
    assert!(rows(&f) >= 1, "the plan has rows");
    set_sql(&mut f, "select * from items");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "the rows", finished);
    assert_eq!(rows(&f), 3, "the delete was not run");
}

fn split(f: &mut Fixture) {
    f.cx.simulate_keystrokes("ctrl-1 ctrl-\\");
}

/// A narrow split pane on a read-only Prod database: the address bar had the
/// Run button drawn over the "Read-only" word. The word gives way now.
#[gpui::test]
fn narrow_pane_run_never_covers_read_only(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Prod);
    f.ws.update(&mut f.cx, |w, _| {
        let mut c = w.store.all()[0].clone();
        c.read_only = Some(true);
        w.store.upsert(c).unwrap();
    });
    for width in [1440., 1100., 900.] {
        f.cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(800.)));
        if f.ws.read_with(&f.cx, |w, _| w.split.is_none()) {
            split(&mut f);
        }
        f.cx.run_until_parked();
        let tag = f.cx.debug_bounds("read-only-tag").expect("read-only shown");
        let run = f.cx.debug_bounds("run").expect("run shown");
        assert!(
            tag.right() <= run.left(),
            "at {width}px the tag ends at {:?}, Run starts at {:?}",
            tag.right(),
            run.left()
        );
        assert_eq!(run.size.width, gpui::px(28.), "Run keeps its size at {width}px");
    }
}

/// Many tabs, then split: right away each pane shows its own "N tabs" list
/// when its tabs do not fit, without a click first.
#[gpui::test]
fn split_panes_each_list_their_own_tabs(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    for _ in 0..30 {
        f.cx.simulate_keystrokes("ctrl-t");
    }
    f.cx.run_until_parked();
    assert!(on_screen(&mut f, "all-tabs"));
    split(&mut f);
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| assert!(w.split.is_some()));
    let left = f.cx.debug_bounds("pane-left").unwrap();
    let lists = |f: &mut Fixture| {
        f.cx.run_until_parked();
        f.cx.debug_bounds("all-tabs").map(|b| b.origin.x)
    };
    let x = lists(&mut f).expect("the full pane shows its list after the split");
    assert!(x < left.right(), "the list is the left pane's: the right pane has one tab");
    f.ws.read_with(&f.cx, |w, _| assert_eq!(w.split.as_ref().unwrap().right.len(), 1));
}

/// Split right: a second pane with a new query on the same database. A
/// click in a pane gives it the keyboard; new tabs join the pane in use;
/// closing the last tab of a pane ends the split.
#[gpui::test]
fn split_right_opens_a_second_pane(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let (first, conn) = f.ws.read_with(&f.cx, |w, _| (w.doc.id(), w.doc.active));
    split(&mut f);
    let second = f.ws.read_with(&f.cx, |w, _| {
        let sp = w.split.as_ref().expect("split");
        assert!(sp.focus_right);
        assert_eq!(w.tabs.len(), 2);
        assert_ne!(w.doc.id(), first);
        assert_eq!(w.doc.active.or(w.doc.want), conn, "same database");
        w.doc.id()
    });
    assert!(on_screen(&mut f, "pane-left"));
    assert!(on_screen(&mut f, "pane-right"));

    // Each pane runs its own SQL.
    set_sql(&mut f, "select * from items");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "right run", finished);
    assert_eq!(rows(&f), 3);

    // A press in the left pane brings its tab to the front.
    click(&mut f, "pane-left");
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.doc.id(), first);
        assert!(!w.split.as_ref().unwrap().focus_right);
        assert!(matches!(w.doc.run, RunState::Idle), "left tab did not run");
    });

    // Ctrl+T in the left pane: the new tab stays on the left.
    f.cx.simulate_keystrokes("ctrl-t");
    f.ws.read_with(&f.cx, |w, _| {
        let sp = w.split.as_ref().unwrap();
        assert_eq!(w.tabs.len(), 3);
        assert!(!sp.right.contains(&w.doc.id()));
        assert_eq!(sp.right.len(), 1);
    });

    // Closing the right pane's only tab ends the split.
    click(&mut f, "pane-right");
    f.ws.read_with(&f.cx, |w, _| assert_eq!(w.doc.id(), second));
    f.cx.simulate_keystrokes("ctrl-w");
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w.split.is_none());
        assert_eq!(w.tabs.len(), 2);
    });
    assert!(!on_screen(&mut f, "pane-right"));
}

/// Closing the front tab of a pane brings the next tab of the same pane,
/// not one from the other pane.
#[gpui::test]
fn closing_a_tab_stays_in_its_pane(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let first = f.ws.read_with(&f.cx, |w, _| w.doc.id());
    split(&mut f);
    f.cx.simulate_keystrokes("ctrl-t");
    let (right_a, right_b) = f.ws.read_with(&f.cx, |w, _| {
        let sp = w.split.as_ref().unwrap();
        assert_eq!(sp.right.len(), 2);
        let mut r: Vec<_> = sp.right.iter().copied().collect();
        r.sort();
        (r[0], r[1])
    });
    f.cx.simulate_keystrokes("ctrl-w");
    f.ws.read_with(&f.cx, |w, _| {
        let sp = w.split.as_ref().expect("still split");
        assert!(sp.focus_right);
        assert!(w.doc.id() == right_a || w.doc.id() == right_b);
        assert_eq!(sp.other, first);
    });
}

// ---- DB-2 grid editing ------------------------------------------------------

fn run_and_wait(f: &mut Fixture, sql: &str) {
    set_sql(f, sql);
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(f, "the run", finished);
}

fn editable(w: &Workspace, cx: &gpui::App) -> bool {
    w.doc.table.read(cx).delegate().edit.is_some()
}

fn wait_editable(f: &mut Fixture) {
    for _ in 0..500 {
        f.cx.run_until_parked();
        if f.ws.read_with(&f.cx, |w, cx| editable(w, cx)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let note = f.ws.read_with(&f.cx, |w, _| w.doc.edit_note.clone());
    panic!("never editable: {note:?}");
}

/// Type into cell (`row`, `col`) the way a user does: open the editor, type,
/// Enter.
fn type_in_cell(f: &mut Fixture, row: usize, col: usize, text: &str) {
    f.ws.update_in(&mut f.cx, |w, window, cx| w.open_cell_editor(row, col, window, cx));
    assert!(on_screen(f, "cell-editor"));
    f.cx.simulate_keystrokes("ctrl-a backspace");
    f.cx.simulate_input(text);
    f.cx.simulate_keystrokes("enter");
}

fn item_names(db: &std::path::Path) -> Vec<String> {
    let c = rusqlite::Connection::open(db).unwrap();
    let mut st = c.prepare("select coalesce(name, '<null>') from items order by id").unwrap();
    st.query_map([], |r| r.get::<_, String>(0)).unwrap().map(|r| r.unwrap()).collect()
}

fn wait_saved(f: &mut Fixture) {
    wait(f, "the save", |w| !w.doc.saving);
}

/// Fix a value: double-click, type, Enter, Save. The table has it; the grid
/// shows no pending change after.
#[gpui::test]
fn edit_a_cell_and_save(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    run_and_wait(&mut f, "select * from items order by id");
    wait_editable(&mut f);
    assert!(on_screen(&mut f, "cell-0-1"));
    type_in_cell(&mut f, 1, 1, "bee");
    f.ws.read_with(&f.cx, |w, cx| assert_eq!(w.pending_edits(cx), 1));
    assert!(on_screen(&mut f, "changes-bar"));
    assert!(!on_screen(&mut f, "cell-editor"), "Enter closes the editor");
    // Nothing is written before Save.
    assert_eq!(item_names(&f.db), ["a", "b", "c"]);
    click(&mut f, "edits-save");
    wait_saved(&mut f);
    assert_eq!(item_names(&f.db), ["a", "bee", "c"]);
    f.ws.read_with(&f.cx, |w, cx| assert_eq!(w.pending_edits(cx), 0));
    assert!(!on_screen(&mut f, "changes-bar"));
}

/// Set NULL is its own button; delete and add rows; Preview SQL shows the
/// statements and saves from there.
#[gpui::test]
fn null_delete_and_add_rows(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    run_and_wait(&mut f, "select * from items order by id");
    wait_editable(&mut f);
    f.ws.update_in(&mut f.cx, |w, window, cx| {
        w.set_cell_null(0, 1, window, cx);
        w.toggle_delete_row(2, cx);
        w.add_grid_row(window, cx);
    });
    type_in_cell(&mut f, 3, 1, "d");
    f.ws.read_with(&f.cx, |w, cx| assert_eq!(w.pending_edits(cx), 3));
    click(&mut f, "edits-preview");
    let sql = f.ws.read_with(&f.cx, |w, _| w.confirm.as_ref().map(|c| c.message.clone()));
    let sql = sql.expect("the preview dialog");
    assert!(sql.contains("DELETE FROM items WHERE id = 3"), "{sql}");
    assert!(sql.contains("UPDATE items SET name = NULL WHERE id = 1 AND name = 'a'"), "{sql}");
    assert!(sql.contains("INSERT INTO items (name) VALUES ('d')"), "{sql}");
    click(&mut f, "confirm-yes");
    wait_saved(&mut f);
    assert_eq!(item_names(&f.db), ["<null>", "b", "d"]);
    assert_eq!(rows(&f), 3, "the deleted row left the grid");
}

/// Someone else changed the row since it was loaded: nothing is saved,
/// the edits stay, and Messages says why.
#[gpui::test]
fn a_row_changed_meanwhile_saves_nothing(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    run_and_wait(&mut f, "select * from items order by id");
    wait_editable(&mut f);
    type_in_cell(&mut f, 0, 1, "mine");
    type_in_cell(&mut f, 1, 1, "also mine");
    rusqlite::Connection::open(&f.db)
        .unwrap()
        .execute("update items set name = 'theirs' where id = 2", [])
        .unwrap();
    click(&mut f, "edits-save");
    wait_saved(&mut f);
    assert_eq!(item_names(&f.db), ["a", "theirs", "c"], "rolled back: not even row 1");
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(w.pending_edits(cx), 2, "edits kept");
        assert!(w.doc.messages.iter().any(|m| m.text.contains("someone else")));
    });
}

/// Results that cannot be written back say why, and double-click opens the
/// value viewer as before.
#[gpui::test]
fn read_only_results_say_why(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    run_and_wait(&mut f, "select name, count(*) as n from items group by name");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, cx| {
        assert!(!editable(w, cx));
        assert_eq!(w.doc.edit_note.as_deref(), Some("it groups rows"));
    });
    run_and_wait(&mut f, "select name from items");
    for _ in 0..200 {
        f.cx.run_until_parked();
        if f.ws.read_with(&f.cx, |w, _| w.doc.edit_note.is_some()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.doc.edit_note.as_deref(), Some("its key (id) is not in the result"));
    });
}

/// A new run with unsaved edits is refused, so the edits are not lost; the
/// tab will not close either.
#[gpui::test]
fn unsaved_edits_are_not_lost(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    run_and_wait(&mut f, "select * from items order by id");
    wait_editable(&mut f);
    type_in_cell(&mut f, 0, 1, "x");
    set_sql(&mut f, "select 1");
    f.cx.simulate_keystrokes("ctrl-enter");
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(w.pending_edits(cx), 1);
        assert_eq!(rows(&f), 3, "the old result stays");
        let _ = cx;
    });
    f.cx.simulate_keystrokes("ctrl-w");
    f.ws.read_with(&f.cx, |w, _| assert_eq!(w.tabs.len(), 1, "tab stays"));
    click(&mut f, "edits-discard");
    assert_eq!(item_names(&f.db), ["a", "b", "c"]);
    f.ws.read_with(&f.cx, |w, cx| assert_eq!(w.pending_edits(cx), 0));
}

/// On Prod, Save (here Ctrl+S) always shows the SQL first, with a red Save.
#[gpui::test]
fn saving_on_prod_shows_the_sql_first(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Prod);
    run_and_wait(&mut f, "select * from items order by id");
    wait_editable(&mut f);
    type_in_cell(&mut f, 0, 1, "prod value");
    f.cx.simulate_keystrokes("ctrl-s");
    f.ws.read_with(&f.cx, |w, _| {
        let c = w.confirm.as_ref().expect("asks first");
        assert!(c.title.contains("on Prod"), "{}", c.title);
        assert!(c.message.starts_with("UPDATE items SET name = 'prod value'"));
    });
    assert_eq!(item_names(&f.db), ["a", "b", "c"], "not saved yet");
    click(&mut f, "confirm-yes");
    wait_saved(&mut f);
    assert_eq!(item_names(&f.db), ["prod value", "b", "c"]);
}

/// DB-4: Generate SQL > DDL opens the table's CREATE in a new tab on the
/// same database; Copy DDL puts it on the clipboard.
#[gpui::test]
fn ddl_opens_in_a_new_tab_and_copies(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let items = olv_drivers::TableRef {
        schema: None,
        name: "items".into(),
        kind: olv_drivers::TableKind::Table,
    };
    let before = f.ws.read_with(&f.cx, |w, _| w.tabs.len());
    let t = items.clone();
    f.ws.update_in(&mut f.cx, |w, window, cx| w.table_ddl(t, false, window, cx));
    wait(&mut f, "the DDL tab", |w| w.tabs.len() == before + 1);
    wait(&mut f, "connected", |w| matches!(w.doc.conn, ConnState::Connected { .. }));
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(w.doc.title, "items DDL");
        let text = w.doc.editor.read(cx).value().to_string();
        assert!(text.starts_with("CREATE TABLE items (id integer primary key"), "{text}");
        assert!(text.trim_end().ends_with(';'));
    });
    // The DDL runs: drop the table, run the tab, it is back.
    rusqlite::Connection::open(&f.db).unwrap().execute("drop table items", []).unwrap();
    f.cx.simulate_keystrokes("ctrl-1 ctrl-enter");
    wait(&mut f, "the run", finished);
    let n: i64 = rusqlite::Connection::open(&f.db)
        .unwrap()
        .query_row("select count(*) from sqlite_master where name = 'items'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1);

    f.ws.update_in(&mut f.cx, |w, window, cx| w.table_ddl(items, true, window, cx));
    wait(&mut f, "copied", |w| w.doc.messages.iter().any(|m| m.text == "Copied the DDL of items"));
    let clip = f.cx.read_from_clipboard().and_then(|c| c.text()).unwrap_or_default();
    assert!(clip.starts_with("CREATE TABLE items"), "{clip}");

    // A table that is gone says so.
    let gone = olv_drivers::TableRef { schema: None, name: "nope".into(), kind: olv_drivers::TableKind::Table };
    f.ws.update_in(&mut f.cx, |w, window, cx| w.table_ddl(gone, true, window, cx));
    wait(&mut f, "the error", |w| {
        w.doc.messages.iter().any(|m| m.text.starts_with("Could not read the DDL of nope"))
    });
}

// ---- L9 Details tab ---------------------------------------------------------

/// Waits for `sel` to be drawn (Details reads in the background).
fn wait_drawn(f: &mut Fixture, sel: &'static str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        f.cx.executor().advance_clock(crate::io::TICK);
        if on_screen(f, sel) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("{sel} never showed");
}

fn front_details(w: &Workspace) -> Option<Entity<super::details_tab::DetailsView>> {
    match w.tabs.get(w.active_tab) {
        Some(super::MainTab::Details(v)) => Some(v.clone()),
        _ => None,
    }
}

/// Asha forgets how orders joins customers: Open details on orders,
/// Relations, Copy join; follows the link to customers and back; DDL and
/// Data read on demand; the database view lists the tables; one tab per
/// object; Ctrl+W closes it.
#[gpui::test]
fn details_tab_shows_a_table_and_its_relations(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    rusqlite::Connection::open(&f.db)
        .unwrap()
        .execute_batch(
            "create table customers (id integer primary key, name text not null);
             create table orders (id integer primary key,
               customer_id integer references customers(id), amount real);
             insert into customers values (1, 'Asha');
             insert into orders values (10, 1, 9.5);",
        )
        .unwrap();
    f.ws.update_in(&mut f.cx, |w, window, cx| w.refresh_tables(window, cx));
    wait(&mut f, "the new tables", |w| w.doc.tables.iter().any(|t| t.name == "orders"));
    let orders = f.ws.read_with(&f.cx, |w, _| {
        w.doc.tables.iter().find(|t| t.name == "orders").cloned().unwrap()
    });
    let tabs = f.ws.read_with(&f.cx, |w, _| w.tabs.len());
    let t = orders.clone();
    f.ws.update_in(&mut f.cx, |w, window, cx| {
        w.open_details(super::details_tab::Target::Table(t), window, cx)
    });
    wait_drawn(&mut f, "details-columns");
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(w.tabs.len(), tabs + 1);
        let v = front_details(w).expect("the Details tab is in front");
        assert_eq!(v.read(cx).title(), "orders");
    });
    // No editor, no results panel: the tab is the whole pane.
    assert!(!on_screen(&mut f, "editor"));

    // Relations: what orders points at, and the join for it.
    click(&mut f, "details-sub-Relations");
    wait_drawn(&mut f, "details-relations");
    click(&mut f, "copy-join-1");
    assert_eq!(clipboard(&mut f).unwrap_or_default(), "join customers on customers.id = orders.customer_id");

    // Follow the key to customers: what points at it is orders.
    let v = f.ws.read_with(&f.cx, |w, _| front_details(w).unwrap());
    let customers = olv_drivers::TableRef { schema: orders.schema.clone(), name: "customers".into(), kind: olv_drivers::TableKind::Table };
    v.update(&mut f.cx, |v, cx| v.go(super::details_tab::Target::Table(customers), cx));
    wait_drawn(&mut f, "details-columns");
    assert_eq!(v.read_with(&f.cx, |v, _| v.title()), "customers");
    click(&mut f, "details-sub-Relations");
    wait_drawn(&mut f, "details-relations");
    click(&mut f, "copy-join-1");
    assert_eq!(clipboard(&mut f).unwrap_or_default(), "join orders on orders.customer_id = customers.id");
    // Back: orders, on the tab it was left on.
    click(&mut f, "details-back");
    wait_drawn(&mut f, "details-relations");
    assert_eq!(v.read_with(&f.cx, |v, _| v.title()), "orders");

    // DDL and Data are read when first shown.
    click(&mut f, "details-sub-DDL");
    wait_drawn(&mut f, "details-ddl");
    click(&mut f, "details-sub-Data");
    wait_drawn(&mut f, "details-data");

    // The same table again: the same tab.
    let t = orders.clone();
    f.ws.update_in(&mut f.cx, |w, window, cx| {
        w.open_details(super::details_tab::Target::Table(t), window, cx)
    });
    f.ws.read_with(&f.cx, |w, _| assert_eq!(w.tabs.len(), tabs + 1));

    // The database: its tables, each a link.
    let id = f.ws.read_with(&f.cx, |w, _| w.doc.active.unwrap());
    // Opened from a SQL tab connected to it.
    f.ws.update_in(&mut f.cx, |w, window, cx| {
        let q = w.tabs.iter().position(|t| matches!(t, super::MainTab::Query(_))).unwrap();
        w.activate_tab(q, window, cx);
        w.open_database_details(id, window, cx)
    });
    wait_drawn(&mut f, "details-tables");
    assert!(on_screen(&mut f, "details-table-orders"));
    f.ws.read_with(&f.cx, |w, _| assert_eq!(w.tabs.len(), tabs + 2));
    click(&mut f, "details-table-orders");
    wait_drawn(&mut f, "details-columns");

    // Ctrl+W closes it like any tab.
    f.cx.simulate_keystrokes("ctrl-w");
    f.ws.read_with(&f.cx, |w, _| assert_eq!(w.tabs.len(), tabs + 1));
}

/// With the database's Details tab in front, a table's "Open details" from
/// the tree opens that table.
#[gpui::test]
fn open_table_details_from_the_tree_over_database_details(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    rusqlite::Connection::open(&f.db)
        .unwrap()
        .execute_batch("create table customers (id integer primary key); create table orders (id integer primary key);")
        .unwrap();
    f.ws.update_in(&mut f.cx, |w, window, cx| w.refresh_tables(window, cx));
    wait(&mut f, "the new tables", |w| w.doc.tables.iter().any(|t| t.name == "orders"));
    let id = f.ws.read_with(&f.cx, |w, _| w.doc.active.unwrap());
    f.ws.update_in(&mut f.cx, |w, window, cx| w.open_database_details(id, window, cx));
    wait_drawn(&mut f, "details-tables");
    right_click(&mut f, "tbl-orders");
    f.cx.simulate_keystrokes("down enter");
    f.cx.run_until_parked();
    eprintln!("tabs: {:?}", f.ws.read_with(&f.cx, |w, cx| front_details(w).map(|v| v.read(cx).title())));
    wait_drawn(&mut f, "details-columns");
    f.ws.read_with(&f.cx, |w, cx| assert_eq!(front_details(w).unwrap().read(cx).title(), "orders"));
}

/// Two databases. Details of the other one from its tree row: a SQL tab
/// connects to it, then its Details tab opens. With that tab in front but
/// the first database's SQL tab last used, the other database's tables
/// still have a menu and a details button that open the right table.
#[gpui::test]
fn details_of_another_database_from_the_tree(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("other.sqlite");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("create table customers (id integer primary key); create table orders (id integer primary key);")
        .unwrap();
    let mut cfg = ConnectionConfig::sqlite("other-db", path.to_string_lossy());
    cfg.read_only = Some(false);
    let other = cfg.id;
    let (first_tab, first) = f.ws.update(&mut f.cx, |w, cx| {
        w.store.upsert(cfg).unwrap();
        cx.notify();
        (w.active_tab, w.doc.active)
    });

    // The database row's details button: connects a new SQL tab first.
    hover(&mut f, "db-other-db");
    click(&mut f, "db-details-other-db");
    wait(&mut f, "other connected", |w| {
        w.doc.active == Some(other) && matches!(w.doc.conn, ConnState::Connected { .. })
    });
    wait_drawn(&mut f, "details-tables");
    let orders = f.ws.read_with(&f.cx, |w, _| w.doc.tables.iter().find(|t| t.name == "orders").cloned().unwrap());

    // Back to the first database's tab, then the Details tab again: the
    // tree now lists other-db's tables as a side browse.
    f.ws.update_in(&mut f.cx, |w, window, cx| w.activate_tab(first_tab, window, cx));
    f.ws.read_with(&f.cx, |w, _| assert_eq!(w.doc.active, first));
    let details = f.ws.read_with(&f.cx, |w, _| w.tabs.iter().position(|t| matches!(t, super::MainTab::Details(_))).unwrap());
    f.ws.update_in(&mut f.cx, |w, window, cx| {
        w.activate_tab(details, window, cx);
        w.side_toggled.insert(format!("d:{other}"));
    });
    let key = format!("tb:{other}:{}.orders", orders.schema.clone().unwrap_or_default());
    let row: &'static str = Box::leak(key.clone().into_boxed_str());
    right_click(&mut f, row);
    f.cx.simulate_keystrokes("down enter");
    wait_drawn(&mut f, "details-columns");
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(front_details(w).unwrap().read(cx).title(), "orders");
        assert_eq!(w.doc.active, Some(other), "read through other-db's tab");
    });

    // The hover button on a table opens it too (customers this time).
    f.ws.update_in(&mut f.cx, |w, window, cx| w.activate_tab(first_tab, window, cx));
    f.ws.update_in(&mut f.cx, |w, window, cx| w.activate_tab(details, window, cx));
    let key = format!("tbl-details-tb:{other}:{}.customers", orders.schema.clone().unwrap_or_default());
    let btn: &'static str = Box::leak(key.into_boxed_str());
    let row: &'static str = Box::leak(format!("tb:{other}:{}.customers", orders.schema.clone().unwrap_or_default()).into_boxed_str());
    hover(&mut f, row);
    click(&mut f, btn);
    wait_drawn(&mut f, "details-columns");
    f.ws.read_with(&f.cx, |w, cx| assert_eq!(front_details(w).unwrap().read(cx).title(), "customers"));
}

fn front_diagram(f: &Fixture) -> Entity<super::diagram_view::DiagramView> {
    f.ws.read_with(&f.cx, |w, _| w.diagram.clone().expect("diagram open"))
}

fn wait_diagram(f: &mut Fixture, what: &str, done: impl Fn(&super::diagram_view::DiagramView) -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        f.cx.executor().advance_clock(crate::io::TICK);
        f.cx.run_until_parked();
        let ok = f.ws.read_with(&f.cx, |w, cx| w.diagram.as_ref().is_some_and(|d| done(d.read(cx))));
        if ok {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for: {what}");
}

#[gpui::test]
fn er_diagram_opens_selects_focuses_and_closes(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    rusqlite::Connection::open(&f.db)
        .unwrap()
        .execute_batch(
            "create table customers (id integer primary key, email text);
             create table orders (id integer primary key,
               customer_id integer references customers(id), amount real);
             create index orders_customer on orders(customer_id);
             create view big_orders as select * from orders where amount > 100;",
        )
        .unwrap();
    f.ws.update_in(&mut f.cx, |w, window, cx| w.refresh_tables(window, cx));
    wait(&mut f, "the new tables", |w| w.doc.tables.iter().any(|t| t.name == "orders"));
    let id = f.ws.read_with(&f.cx, |w, _| w.doc.active.unwrap());
    f.ws.update_in(&mut f.cx, |w, window, cx| w.open_database_details(id, window, cx));
    wait_drawn(&mut f, "details-tables");

    // The button in the database header opens the map over the window.
    click(&mut f, "details-diagram");
    wait_diagram(&mut f, "the map", |d| d.test_ready());
    let d = front_diagram(&f);
    let mut names = d.read_with(&f.cx, |d, _| d.test_names());
    names.sort();
    assert_eq!(names, ["big_orders", "customers", "items", "orders"]);
    assert!(on_screen(&mut f, "dm-count"));
    assert!(on_screen(&mut f, "dm-mini"));
    assert!(!on_screen(&mut f, "dm-nokeys"), "orders points at customers");
    // The status bar and the tabs make room for it.
    assert!(!on_screen(&mut f, "editor"));

    // Zoom buttons change the zoom.
    let s0 = d.read_with(&f.cx, |d, _| d.test_scale());
    click(&mut f, "dm-zoom-in");
    assert!(d.read_with(&f.cx, |d, _| d.test_scale()) > s0);
    click(&mut f, "dm-fit");

    // Clicking a table selects it and shows its card.
    let at = d.read_with(&f.cx, |d, _| d.test_point_of("orders")).unwrap();
    f.cx.simulate_click(at, gpui::Modifiers::none());
    f.cx.run_until_parked();
    assert_eq!(d.read_with(&f.cx, |d, _| d.test_selected()).as_deref(), Some("orders"));
    assert!(on_screen(&mut f, "dm-card"));

    // f focuses on it; its card's Focus turns into Leave focus.
    f.cx.simulate_keystrokes("f");
    assert!(d.read_with(&f.cx, |d, _| d.test_in_focus()));
    assert!(on_screen(&mut f, "dm-focus-bar"));
    assert!(!on_screen(&mut f, "dm-card-focus"));
    click(&mut f, "dm-card-leave");
    assert!(!d.read_with(&f.cx, |d, _| d.test_in_focus()));
    assert!(on_screen(&mut f, "dm-card-focus"));
    click(&mut f, "dm-card-focus");
    assert!(d.read_with(&f.cx, |d, _| d.test_in_focus()));
    // Esc steps back out, one thing at a time.
    f.cx.simulate_keystrokes("escape");
    assert!(!d.read_with(&f.cx, |d, _| d.test_in_focus()));
    assert!(d.read_with(&f.cx, |d, _| d.test_selected()).is_some());
    f.cx.simulate_keystrokes("escape");
    assert!(d.read_with(&f.cx, |d, _| d.test_selected()).is_none());

    // The info button explains the marks; Esc closes it first.
    click(&mut f, "dm-info-btn");
    assert!(on_screen(&mut f, "dm-info"));
    f.cx.simulate_keystrokes("escape");
    assert!(f.ws.read_with(&f.cx, |w, _| w.diagram.is_some()));

    // Find: typing lists tables, Enter goes to the first one.
    f.cx.simulate_keystrokes("/");
    f.cx.simulate_input("cust");
    f.cx.run_until_parked();
    let q = d.read_with(&f.cx, |d, cx| d.test_query(cx));
    assert_eq!(q, "cust");
    assert!(on_screen(&mut f, "dm-sug-0"));
    f.cx.simulate_keystrokes("enter");
    f.cx.run_until_parked();
    assert_eq!(d.read_with(&f.cx, |d, _| d.test_selected()).as_deref(), Some("customers"));
    click(&mut f, "dm-card-close");

    // With Move tables off (the default), dragging a table moves the map.
    click(&mut f, "dm-fit");
    let drag = |f: &mut Fixture, at: gpui::Point<gpui::Pixels>| {
        f.cx.simulate_mouse_down(at, gpui::MouseButton::Left, gpui::Modifiers::none());
        for k in 1..=5 {
            let p = gpui::point(at.x + gpui::px(12. * k as f32), at.y + gpui::px(8. * k as f32));
            f.cx.simulate_mouse_move(p, gpui::MouseButton::Left, gpui::Modifiers::none());
        }
        let to = gpui::point(at.x + gpui::px(60.), at.y + gpui::px(40.));
        f.cx.simulate_mouse_up(to, gpui::MouseButton::Left, gpui::Modifiers::none());
        f.cx.run_until_parked();
    };
    let at = d.read_with(&f.cx, |d, _| d.test_point_of("items")).unwrap();
    drag(&mut f, at);
    assert!(!d.read_with(&f.cx, |d, _| d.test_kept("items")));
    let moved = d.read_with(&f.cx, |d, _| d.test_point_of("items")).unwrap();
    assert_eq!((moved.x - at.x, moved.y - at.y), (gpui::px(60.), gpui::px(40.)), "the map moved");

    // Move tables on: a dragged table stays there, also after closing and opening again.
    click(&mut f, "dm-move");
    let at = d.read_with(&f.cx, |d, _| d.test_point_of("items")).unwrap();
    drag(&mut f, at);
    assert!(d.read_with(&f.cx, |d, _| d.test_kept("items")));
    assert!(on_screen(&mut f, "dm-toast"));

    // Esc with nothing open closes the map; the Details tab is back.
    f.cx.simulate_keystrokes("escape");
    f.cx.run_until_parked();
    assert!(f.ws.read_with(&f.cx, |w, _| w.diagram.is_none()));
    assert!(on_screen(&mut f, "details-tables"));
    click(&mut f, "details-diagram");
    wait_diagram(&mut f, "the map again", |d| d.test_ready());
    let d = front_diagram(&f);
    assert!(d.read_with(&f.cx, |d, _| d.test_kept("items")));

    // Tidy up lays it out again, with Undo.
    click(&mut f, "dm-tidy");
    assert!(!d.read_with(&f.cx, |d, _| d.test_kept("items")));
    click(&mut f, "dm-undo");
    assert!(d.read_with(&f.cx, |d, _| d.test_kept("items")));

    // Open details on the side card goes to the table's Details tab.
    let at = d.read_with(&f.cx, |d, _| d.test_point_of("orders")).unwrap();
    f.cx.simulate_click(at, gpui::Modifiers::none());
    f.cx.run_until_parked();
    click(&mut f, "dm-card-open");
    assert!(f.ws.read_with(&f.cx, |w, _| w.diagram.is_none()));
    wait_drawn(&mut f, "details-columns");
}

// ---- Change structure (ALTER from Details) ---------------------------------------------

/// Opens the Details tab of `table` (made by `sql`) and switches on
/// Change structure.
fn change_structure_of(f: &mut Fixture, sql: &str, table: &str) -> Entity<super::details_tab::DetailsView> {
    rusqlite::Connection::open(&f.db).unwrap().execute_batch(sql).unwrap();
    f.ws.update_in(&mut f.cx, |w, window, cx| w.refresh_tables(window, cx));
    let name = table.to_string();
    wait(f, "the new table", move |w| w.doc.tables.iter().any(|t| t.name == name));
    let t = f.ws.read_with(&f.cx, |w, _| w.doc.tables.iter().find(|t| t.name == table).cloned().unwrap());
    f.ws.update_in(&mut f.cx, |w, window, cx| {
        w.open_details(super::details_tab::Target::Table(t), window, cx)
    });
    wait_drawn(f, "details-columns");
    // The quiet way in: the footer says the view is read-only.
    assert!(on_screen(f, "footer-change"));
    click(f, "details-change");
    assert!(on_screen(f, "struct-add"));
    assert!(!on_screen(f, "details-change"), "the button hides while changing");
    f.ws.read_with(&f.cx, |w, _| front_details(w).unwrap())
}

fn table_columns(f: &Fixture, table: &str) -> Vec<String> {
    let c = rusqlite::Connection::open(&f.db).unwrap();
    let mut st = c.prepare(&format!("select name from pragma_table_info('{table}')")).unwrap();
    st.query_map([], |r| r.get::<_, String>(0)).unwrap().map(Result::unwrap).collect()
}

/// Kiran renames a column, drops one and adds one, by clicking cells in
/// the Columns table; a dropped column shows the ALTER first; Apply runs
/// it and the table reads again. SQLite cannot change a type in place:
/// that cell does not open. Closing the tab with changes waiting is held.
#[gpui::test]
fn change_structure_renames_adds_and_drops(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let v = change_structure_of(
        &mut f,
        "create table orders (id integer primary key, amount real, note text);
         insert into orders values (1, 9.5, 'x');",
        "orders",
    );

    // A locked cell says why on hover and does not open.
    click(&mut f, "struct-type-amount");
    assert!(!on_screen(&mut f, "struct-input-1"));

    // Rename: click, type, Enter.
    click(&mut f, "struct-name-amount");
    wait_drawn(&mut f, "struct-input-1");
    f.cx.simulate_input("total");
    f.cx.simulate_keystrokes("enter");
    assert!(on_screen(&mut f, "struct-name-total"));
    assert_eq!(v.read_with(&f.cx, |v, _| v.unapplied()), 1);

    // Esc leaves a cell as it was.
    click(&mut f, "struct-name-note");
    f.cx.simulate_input("oops");
    f.cx.simulate_keystrokes("escape");
    assert!(on_screen(&mut f, "struct-name-note"));
    assert_eq!(v.read_with(&f.cx, |v, _| v.unapplied()), 1);

    // Drop note; keep it; drop it again.
    click(&mut f, "struct-drop-note");
    assert_eq!(v.read_with(&f.cx, |v, _| v.unapplied()), 2);
    click(&mut f, "struct-drop-note");
    assert_eq!(v.read_with(&f.cx, |v, _| v.unapplied()), 1);
    click(&mut f, "struct-drop-note");

    // A new column: its name opens for typing; Tab goes on to its type.
    click(&mut f, "struct-add");
    wait_drawn(&mut f, "struct-input-3");
    f.cx.simulate_input("gift_wrap");
    f.cx.simulate_keystrokes("tab");
    f.cx.simulate_input("INTEGER");
    f.cx.simulate_keystrokes("enter");
    assert!(on_screen(&mut f, "struct-type-gift_wrap"));
    assert_eq!(v.read_with(&f.cx, |v, _| v.unapplied()), 3);
    assert!(on_screen(&mut f, "struct-count"));

    // Closing the tab now would lose them: it stays.
    let (ix, n) = f.ws.read_with(&f.cx, |w, _| (w.active_tab, w.tabs.len()));
    f.cx.update(|window, cx| f.ws.update(cx, |w, cx| w.close_tab(ix, window, cx)));
    assert_eq!(f.ws.read_with(&f.cx, |w, _| w.tabs.len()), n);

    // A drop shows the SQL before it runs.
    click(&mut f, "struct-apply");
    wait_drawn(&mut f, "confirm-sql");
    let (msg, notes) = f.ws.read_with(&f.cx, |w, _| {
        let c = w.confirm.as_ref().unwrap();
        let notes = match &c.action {
            super::ConfirmAction::ApplyAlter { notes, .. } => notes.clone(),
            _ => panic!("an ALTER dialog"),
        };
        (c.message.clone(), notes)
    });
    assert_eq!(
        msg,
        "ALTER TABLE orders DROP COLUMN note;\n\
         ALTER TABLE orders RENAME COLUMN amount TO total;\n\
         ALTER TABLE orders ADD COLUMN gift_wrap INTEGER"
            .to_string()
            + ";"
    );
    assert_eq!(notes[0], "Dropping note deletes its data in every row.");
    assert!(on_screen(&mut f, "confirm-copy"));
    click(&mut f, "confirm-yes");
    wait_drawn(&mut f, "details-change");
    assert_eq!(table_columns(&f, "orders"), ["id", "total", "gift_wrap"]);
    assert_eq!(v.read_with(&f.cx, |v, _| v.unapplied()), 0);
    // The read-only table shows the new shape.
    wait_drawn(&mut f, "details-columns");
    assert!(!on_screen(&mut f, "struct-add"));
}

/// On Prod, Apply always shows the ALTER first, the button red. A mistake
/// the app can see is named before anything runs; one the server finds
/// leaves the table as it was and the edits in place.
#[gpui::test]
fn change_structure_on_prod_previews_and_keeps_edits_on_error(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Prod);
    let v = change_structure_of(&mut f, "create table tags (id integer primary key, label text); insert into tags values (1, 'a');", "tags");

    // Two columns with one name: said at once, nothing runs.
    click(&mut f, "struct-name-label");
    f.cx.simulate_input("ID");
    f.cx.simulate_keystrokes("enter");
    click(&mut f, "struct-preview");
    wait_drawn(&mut f, "struct-error");
    assert!(f.ws.read_with(&f.cx, |w, _| w.confirm.is_none()));
    click(&mut f, "struct-name-ID");
    f.cx.simulate_input("label");
    f.cx.simulate_keystrokes("enter");
    assert_eq!(v.read_with(&f.cx, |v, _| v.unapplied()), 0);

    // SQLite refuses a new column with a default that is not a constant
    // (on a table with rows).
    click(&mut f, "struct-add");
    f.cx.simulate_input("seen");
    f.cx.simulate_keystrokes("tab");
    f.cx.simulate_input("INTEGER");
    f.cx.simulate_keystrokes("tab");
    f.cx.simulate_input("(random())");
    f.cx.simulate_keystrokes("enter");
    click(&mut f, "struct-apply");
    wait_drawn(&mut f, "confirm-sql");
    f.ws.read_with(&f.cx, |w, _| {
        let c = w.confirm.as_ref().unwrap();
        assert_eq!(c.title, "Apply 1 change to tags on Prod?");
        assert_eq!(c.yes, "Apply on Prod");
        assert!(matches!(c.action, super::ConfirmAction::ApplyAlter { prod: true, .. }));
    });
    click(&mut f, "confirm-yes");
    wait_drawn(&mut f, "struct-error");
    assert_eq!(table_columns(&f, "tags"), ["id", "label"]);
    assert_eq!(v.read_with(&f.cx, |v, _| v.unapplied()), 1, "the edits are still here");
    assert!(on_screen(&mut f, "struct-add"));

    // Discard ends it.
    click(&mut f, "struct-discard");
    assert!(on_screen(&mut f, "details-change"));
}

/// A table's triggers: a Triggers tab only where there are some, with when,
/// on what and how often; SQLite keeps no functions, so the trigger's body
/// is its own and there is no link to follow.
#[gpui::test]
fn a_tables_triggers_have_their_own_tab(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    rusqlite::Connection::open(&f.db)
        .unwrap()
        .execute_batch(
            "create table orders (id integer primary key, status text, seen text);
             create table notes (id integer primary key);
             create trigger orders_seen after update of status on orders
               begin update orders set seen = 'y' where id = new.id; end;",
        )
        .unwrap();
    f.ws.update_in(&mut f.cx, |w, window, cx| w.refresh_tables(window, cx));
    wait(&mut f, "the new tables", |w| w.doc.tables.iter().any(|t| t.name == "orders"));
    let table = |f: &mut Fixture, name: &str| {
        f.ws.read_with(&f.cx, |w, _| w.doc.tables.iter().find(|t| t.name == name).cloned().unwrap())
    };
    let notes = table(&mut f, "notes");
    f.ws.update_in(&mut f.cx, |w, window, cx| {
        w.open_details(super::details_tab::Target::Table(notes), window, cx)
    });
    wait_drawn(&mut f, "details-columns");
    // Give the trigger read time to land: still no tab for a table with none.
    for _ in 0..20 {
        f.cx.executor().advance_clock(crate::io::TICK);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!on_screen(&mut f, "details-sub-Triggers"));
    let orders = table(&mut f, "orders");
    let v = f.ws.read_with(&f.cx, |w, _| front_details(w).unwrap());
    v.update(&mut f.cx, |v, cx| v.go(super::details_tab::Target::Table(orders), cx));
    wait_drawn(&mut f, "details-sub-Triggers");
    click(&mut f, "details-sub-Triggers");
    wait_drawn(&mut f, "details-triggers");
    // Its CREATE TRIGGER copies whole.
    click(&mut f, "trigger-copy-orders_seen");
    assert!(clipboard(&mut f).unwrap_or_default().contains("set seen = 'y'"));
    // Back keeps the tab it was on: the table before was on Columns.
    click(&mut f, "details-back");
    wait_drawn(&mut f, "details-columns");
}

/// Ravi looks for the function a trigger calls on the lab PostgreSQL:
/// Functions tab, filter, its page with source and who uses it, the trigger
/// it fires from, the link back to the function, and the roles with You.
#[gpui::test]
fn functions_and_roles_on_a_database(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    if connect_lab_pg(&mut f).is_none() {
        return;
    }
    let s = format!("olv_ui_fn_{}", std::process::id());
    run_all_confirmed(
        &mut f,
        &format!(
            "drop schema if exists {s} cascade; create schema {s}; \
             create table {s}.orders (id int primary key, seen timestamptz); \
             create function {s}.olv_stamp() returns trigger language plpgsql as \
               $$ begin new.seen := now(); return new; end $$; \
             create trigger stamp_it before update on {s}.orders \
               for each row execute function {s}.olv_stamp();"
        ),
    );
    let id = f.ws.read_with(&f.cx, |w, _| w.doc.active.unwrap());
    f.ws.update_in(&mut f.cx, |w, window, cx| w.open_database_details(id, window, cx));
    wait_drawn(&mut f, "details-tables");
    click(&mut f, "details-sub-Functions");
    wait_drawn(&mut f, "details-functions");
    // Many functions in the lab: the filter finds it.
    let v = f.ws.read_with(&f.cx, |w, _| front_details(w).unwrap());
    let input = v.read_with(&f.cx, |v, _| v.fn_filter.clone().expect("the filter is made on first draw"));
    f.cx.update(|window, cx| input.update(cx, |i, cx| i.set_value("olv_stamp", window, cx)));
    wait_drawn(&mut f, "details-fn-olv_stamp()");
    click(&mut f, "details-fn-olv_stamp()");
    wait_drawn(&mut f, "details-source");
    click(&mut f, "fn-copy");
    assert!(clipboard(&mut f).unwrap_or_default().contains("new.seen := now()"));
    // Used by: the trigger, on its table's Triggers tab.
    wait_drawn(&mut f, "fn-caller-orders.stamp_it");
    click(&mut f, "fn-caller-orders.stamp_it");
    wait_drawn(&mut f, "details-triggers");
    // And the trigger's Calls link goes to the function again.
    click(&mut f, "trigger-calls-stamp_it");
    wait_drawn(&mut f, "details-source");
    // Back: the table on Triggers, then the function, then the list.
    click(&mut f, "details-back");
    wait_drawn(&mut f, "details-triggers");
    click(&mut f, "details-back");
    wait_drawn(&mut f, "details-source");
    click(&mut f, "details-back");
    wait_drawn(&mut f, "details-functions");
    // Roles: the one this tab signed in as is marked.
    click(&mut f, "details-sub-Roles");
    wait_drawn(&mut f, "details-roles");
    let me = f.ws.read_with(&f.cx, |w, _| match &w.doc.conn {
        ConnState::Connected { role: Some(r), .. } => r.name.clone(),
        _ => panic!("connected with a role"),
    });
    assert!(on_screen(&mut f, Box::leak(format!("role-{me}").into_boxed_str())));
    f.cx.simulate_keystrokes("ctrl-w");
    run_all_confirmed(&mut f, &format!("drop schema {s} cascade;"));
}
