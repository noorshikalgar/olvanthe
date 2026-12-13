//! Headless UI tests: a real Workspace in a test window, driven by key
//! presses, against a temporary SQLite database.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{Entity, TestAppContext, VisualTestContext};
use olv_core::{CommitMode, ConnectionConfig, ConnectionStore, Environment, MemorySecrets};

// Explicit imports: a glob from the parent would bring GPUI's `test` macro
// into scope and shadow the built-in `#[test]` that `#[gpui::test]` emits.
use super::{run_target, ConnState, Level, RunState, RunTarget, Workspace};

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
        matches!(w.conn, ConnState::Connected { .. })
    });
    f
}

/// Runs the UI until `done` holds, letting the Tokio runtime work in between.
fn wait(f: &mut Fixture, what: &str, done: impl Fn(&Workspace) -> bool) {
    for _ in 0..300 {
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
    let editor = f.ws.read_with(&f.cx, |w, _| w.editor.clone());
    f.cx.update(|window, cx| {
        editor.update(cx, |e, cx| e.set_value(sql.to_owned(), window, cx));
    });
    // Ctrl+1 focuses the editor, so the keys below go through its "Input" context.
    f.cx.simulate_keystrokes("ctrl-1");
}

fn finished(w: &Workspace) -> bool {
    matches!(w.run, RunState::Done(_) | RunState::Failed(_))
}

fn rows(f: &Fixture) -> usize {
    f.ws.read_with(&f.cx, |w, cx| w.table.read(cx).delegate().result.rows.len())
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
        assert_eq!(w.log.len(), 1);
        assert!(w.log[0].ok);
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
        w.log.len() == 2 && finished(w)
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
        matches!(w.run, RunState::Failed(_))
    });
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w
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
        let p = w.pending.as_ref().expect("danger guard should be showing");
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
        .read_with(&f.cx, |w, _| w.commit_mode == CommitMode::Manual));

    set_sql(&mut f, "insert into items (name) values ('x')");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "insert finished", |w| finished(w) && w.tx_open);
    f.cx.simulate_keystrokes("ctrl-alt-backspace");
    wait(&mut f, "rolled back", |w| !w.tx_open);
    assert_eq!(count_items(&f), 3);

    set_sql(&mut f, "insert into items (name) values ('y')");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "insert finished", |w| w.tx_open && w.log.len() == 2);
    f.cx.simulate_keystrokes("ctrl-alt-enter");
    wait(&mut f, "committed", |w| !w.tx_open);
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
        .read_with(&f.cx, |w, _| matches!(w.conn, ConnState::Disconnected)));
    f.cx.simulate_keystrokes("ctrl-r");
    wait(&mut f, "reconnected", |w| {
        matches!(w.conn, ConnState::Connected { .. })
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
                .messages
                .iter()
                .any(|m| m.text.contains("sqlite3 is not installed")));
        }
    });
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
            &w.conn,
            ConnState::Connected {
                tunnel: Some(_),
                ..
            }
        ) || matches!(w.conn, ConnState::Failed(_))
    });
    f.ws.read_with(&f.cx, |w, _| {
        if let ConnState::Failed(e) = &w.conn {
            panic!("tunnel connect failed: {e}");
        }
    });
    set_sql(&mut f, "select 40 + 2 as answer, current_user");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "query finished", finished);
    f.ws.read_with(&f.cx, |w, cx| {
        let r = &w.table.read(cx).delegate().result;
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.rows[0][0], olv_drivers::Value::Int(42));
    });
}

// ---- intent audit -----------------------------------------------------------

fn editor_text(f: &Fixture) -> String {
    f.ws.read_with(&f.cx, |w, cx| w.editor.read(cx).value().to_string())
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
    assert!(f.ws.read_with(&f.cx, |w, _| w.pending.is_none()));
    assert_eq!(count_items(&f), 3, "Esc must not run it");

    f.cx.simulate_keystrokes("ctrl-enter");
    f.cx.run_until_parked();
    f.cx.simulate_keystrokes("enter");
    wait(&mut f, "delete finished", finished);
    assert_eq!(count_items(&f), 0, "Enter confirms");
}

#[gpui::test]
fn prod_guard_enter_needs_the_typed_name(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Prod);
    // Prod opens read-only; switch it off for this test.
    f.ws.update(&mut f.cx, |w, _| {
        let id = w.active.unwrap();
        let mut c = w.store.get(id).unwrap().clone();
        c.read_only = Some(false);
        w.store.upsert(c).unwrap();
    });
    // The open session is still read-only: reconnect to pick up the change.
    f.cx.simulate_keystrokes("ctrl-r");
    wait(&mut f, "reconnected", |w| {
        matches!(w.conn, ConnState::Connected { .. })
    });
    set_sql(&mut f, "delete from items");
    f.cx.simulate_keystrokes("ctrl-enter");
    f.cx.run_until_parked();
    f.cx.simulate_keystrokes("enter");
    f.cx.run_until_parked();
    assert!(
        f.ws.read_with(&f.cx, |w, _| w.pending.is_some()),
        "Enter with no name does nothing"
    );
    f.cx.simulate_input("test-db");
    f.cx.simulate_keystrokes("enter");
    wait(&mut f, "delete finished", |w| finished(w) && w.tx_open);
    // Prod uses manual commit: nothing is gone until the user commits.
    assert_eq!(count_items(&f), 3);
    f.cx.simulate_keystrokes("ctrl-alt-enter");
    wait(&mut f, "committed", |w| !w.tx_open);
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
            w.run_origins = vec![Some(10)];
            w.run_index = 0;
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
        f.ws.read_with(&f.cx, |w, _| w.error_at)
            .expect("error located");
    assert_eq!(at, 17, "byte offset of `nope` in the editor");
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.jump_to(at, window, cx)));
    let cursor = f.ws.read_with(&f.cx, |w, cx| w.editor.read(cx).cursor());
    assert_eq!(cursor, 17);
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
    let editor = f.ws.read_with(&f.cx, |w, _| w.editor.clone());
    let second = sql.find("select name").unwrap();
    f.cx.update(|_, cx| {
        editor.update(cx, |e, cx| e.set_selected_range(second + 2..second + 2, cx))
    });
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(
            w.target,
            Some((RunTarget::Statement, second..sql.len() - 1))
        );
        assert_eq!(w.target_mark.get_ranges(cx), vec![second..sql.len() - 1]);
    });
    f.cx.update(|_, cx| editor.update(cx, |e, cx| e.set_selected_range(second..second + 22, cx)));
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.target, Some((RunTarget::Selection, second..second + 22)));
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
        assert_eq!(w.flash_mark.get_ranges(cx), vec![0..8]);
    });
    f.cx.executor().advance_clock(super::FLASH);
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, cx| {
        assert!(w.flash_mark.get_ranges(cx).is_empty())
    });
    // Run all flashes every statement.
    f.cx.simulate_keystrokes("ctrl-shift-enter");
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(w.flash_mark.get_ranges(cx).len(), 2)
    });
}

/// A failed statement gets a red squiggle under the bad word; the next run clears it.
#[gpui::test]
fn errors_are_underlined_in_the_editor(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let sql = "select 1;\nselect nope from items;";
    set_sql(&mut f, sql);
    let editor = f.ws.read_with(&f.cx, |w, _| w.editor.clone());
    f.cx.simulate_keystrokes("ctrl-shift-enter");
    wait(&mut f, "script failed", |w| {
        matches!(w.run, RunState::Failed(_))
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
        !w.schema.borrow().tables.is_empty()
    });
    let sql = "select * from items where ";
    set_sql(&mut f, sql);
    let editor = f.ws.read_with(&f.cx, |w, _| w.editor.clone());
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

/// Clicking the status-bar connection opens the tree and outlines the row.
#[gpui::test]
fn status_bar_connection_reveals_it(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "connected", |w| {
        matches!(w.conn, ConnState::Connected { .. })
    });
    f.cx.simulate_keystrokes("ctrl-b");
    let id = f.ws.read_with(&f.cx, |w, _| {
        assert!(!w.show_side);
        w.active.unwrap()
    });
    f.cx.update(|window, cx| f.ws.update(cx, |w, cx| w.reveal_connection(id, window, cx)));
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w.show_side);
        assert_eq!(w.reveal, Some(id));
    });
    f.cx.executor().advance_clock(super::REVEAL);
    f.cx.run_until_parked();
    f.ws.read_with(&f.cx, |w, _| assert_eq!(w.reveal, None));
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
        w.active == Some(id) && matches!(w.conn, ConnState::Connected { .. })
    });

    // Learn our backend's pid, then end it from a second session.
    set_sql(&mut f, "select pg_backend_pid()");
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "pid", finished);
    let pid = f.ws.read_with(&f.cx, |w, cx| {
        w.table.read(cx).delegate().result.rows[0][0].to_string()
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
        matches!(w.conn, ConnState::Connected { .. })
            && w.lost_run.as_deref() == Some(&["select 40 + 2".to_string()][..])
    });
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w
            .messages
            .iter()
            .any(|m| m.text.contains("Connection lost")));
    });
    f.cx.update(|window, cx| ws.update(cx, |w, cx| w.run_again(window, cx)));
    wait(&mut f, "rerun finished", |w| {
        matches!(w.run, RunState::Done(_))
    });
    f.ws.read_with(&f.cx, |w, cx| {
        assert_eq!(
            w.table.read(cx).delegate().result.rows[0][0],
            olv_drivers::Value::Int(42)
        );
        assert!(w.lost_run.is_none());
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
        w.active == Some(other_id) && matches!(w.conn, ConnState::Connected { .. })
    });

    set_sql(&mut f, "select 1;");
    let editor = f.ws.read_with(&f.cx, |w, _| w.editor.clone());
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
            w.editor.read(cx).value().to_string(),
            "select 1;\nselect name from items"
        );
        assert_eq!(
            w.editor.read(cx).cursor(),
            "select 1;\nselect name from items".len()
        );
        assert!(!w.show_output);
        assert_eq!(w.active, Some(other_id));
    });
}

// ---- schema browser -------------------------------------------------------------

fn detail_columns(w: &Workspace) -> Option<Vec<(String, bool)>> {
    match w.expanded.get(&(None, "items".to_string()))? {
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
    wait(&mut f, "tables", |w| !w.tables.is_empty());
    let items = f.ws.read_with(&f.cx, |w, _| {
        w.tables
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
    assert!(f.ws.read_with(&f.cx, |w, _| w.pending.is_some()));
    f.cx.simulate_keystrokes("enter");
    wait(&mut f, "reloaded", |w| {
        detail_columns(w).is_some_and(|c| c.len() == 3)
    });

    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| w.toggle_table(items.clone(), window, cx))
    });
    f.ws.read_with(&f.cx, |w, _| assert!(w.expanded.is_empty()));
}

// ---- query history ---------------------------------------------------------------

/// What ran is kept (also on disk), searchable; a past statement opens at the
/// end of the editor without losing what is there, and runs again in place.
#[gpui::test]
fn history_keeps_what_ran(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "connected", |w| {
        matches!(w.conn, ConnState::Connected { .. })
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

    set_sql(&mut f, "select 1;");
    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| {
            w.open_from_history("select name from items".into(), window, cx)
        })
    });
    f.ws.read_with(&f.cx, |w, cx| {
        let text = w.editor.read(cx).value().to_string();
        assert_eq!(text, "select 1;\n\nselect name from items;\n");
        let (_, range) = w.target.clone().expect("a run target");
        assert_eq!(&text[range], "select name from items");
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

/// Pinned tabs move next to the SQL tab and survive "close others / to the
/// right"; closed terminals come back with Reopen (also Ctrl+Alt+T).
#[gpui::test]
fn tabs_pin_close_others_and_reopen(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    let t1 = open_cmd(&mut f).entity_id();
    let t2 = open_cmd(&mut f).entity_id();
    let t3 = open_cmd(&mut f).entity_id();
    assert_eq!(tab_ids(&f), [None, Some(t1), Some(t2), Some(t3)]);

    f.cx.update(|_, cx| f.ws.update(cx, |w, cx| w.toggle_pin(t3, cx)));
    assert_eq!(tab_ids(&f), [None, Some(t3), Some(t1), Some(t2)]);
    f.ws.read_with(&f.cx, |w, _| {
        assert!(w.is_pinned(1));
        assert_eq!(
            w.tab_id(w.active_tab),
            Some(t3),
            "the active tab moves with its pin"
        );
    });

    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| w.close_other_tabs(Some(t1), window, cx))
    });
    assert_eq!(tab_ids(&f), [None, Some(t3), Some(t1)], "pinned tabs stay");
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.closed_tabs.len(), 1);
        assert_eq!(w.tab_id(w.active_tab), Some(t1));
    });

    // Reopen from the SQL tab with the shortcut.
    f.cx.update(|window, cx| f.ws.update(cx, |w, cx| w.activate_tab(0, window, cx)));
    f.cx.simulate_keystrokes("ctrl-alt-t");
    f.ws.read_with(&f.cx, |w, _| {
        assert_eq!(w.tabs.len(), 4);
        assert!(w.closed_tabs.is_empty());
        assert_eq!(w.active_tab, 3, "the reopened tab is focused");
    });

    // From the SQL tab, "close to the right" leaves only pinned tabs.
    f.cx.update(|window, cx| {
        f.ws.update(cx, |w, cx| w.close_tabs_to_right(None, window, cx))
    });
    assert_eq!(tab_ids(&f), [None, Some(t3)]);

    f.cx.update(|_, cx| f.ws.update(cx, |w, cx| w.toggle_pin(t3, cx)));
    f.ws.read_with(&f.cx, |w, _| assert!(!w.is_pinned(1)));
}

// ---- command palette ---------------------------------------------------------------

fn names(hits: Vec<usize>) -> Vec<&'static str> {
    let all = super::commands();
    hits.into_iter().map(|i| all[i].0).collect()
}

#[test]
fn palette_matches_every_word_in_any_order() {
    assert_eq!(super::palette_matches("").len(), super::commands().len());
    assert_eq!(names(super::palette_matches("theme")), ["Next theme"]);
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

/// Ctrl+Shift+P opens it; Enter runs the picked command where focus was;
/// Esc closes it.
#[gpui::test]
fn palette_runs_commands(cx: &mut TestAppContext) {
    let mut f = setup(cx, Environment::Local);
    wait(&mut f, "connected", |w| {
        matches!(w.conn, ConnState::Connected { .. })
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
    let editor = f.ws.read_with(&f.cx, |w, _| w.editor.clone());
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
    let table = f.ws.read_with(&f.cx, |w, _| w.table.clone());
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
        matches!(w.conn, ConnState::Connected { .. })
    });
    set_sql(
        &mut f,
        r#"select name, '{"tags":["a","b"],"n":1}' as meta from items order by id;"#,
    );
    f.cx.simulate_keystrokes("ctrl-enter");
    wait(&mut f, "rows", finished);

    emit(&mut f, TableEvent::DoubleClickedCell(1, 0));
    f.ws.read_with(&f.cx, |w, _| {
        let p = w.value_panel.as_ref().expect("viewer open");
        assert_eq!((p.row, p.col, p.mode), (1, 0, Mode::Text));
    });

    emit(&mut f, TableEvent::SelectCell(2, 1));
    f.ws.read_with(&f.cx, |w, _| {
        let p = w.value_panel.as_ref().unwrap();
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
    assert!(f.ws.read_with(&f.cx, |w, _| w.value_panel.is_none()));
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
        matches!(w.conn, ConnState::Connected { .. })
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
        w.result_sql = Some("delete from items".into())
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
        w.result_sql = Some(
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
        matches!(w.conn, ConnState::Connected { .. })
    });
    set_sql(
        &mut f,
        "select id from items;\nupdate items set name = name where id = 1;\nselect name from items where id < 3;\nselect 1 as x;",
    );
    f.cx.simulate_keystrokes("ctrl-shift-enter");
    wait(&mut f, "all ran", |w| {
        matches!(w.run, RunState::Done(_)) && w.result_tabs.len() == 3
    });
    f.ws.read_with(&f.cx, |w, _| {
        let names: Vec<_> = w.result_tabs.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["items", "items", "result"]);
        assert_eq!(w.shown_result, 2, "the last result shows first");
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
            w.result_sql.as_deref(),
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
