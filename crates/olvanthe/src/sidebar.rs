//! The Databases side (docs/design/fresh/mockup.html): every database as a
//! tree, database → schema → Tables / Views → table → columns, plus the
//! connection switcher that drops under the address bar's database chip.
//!
//! A child of `workspace`, so it reads the workspace's own fields. The side
//! never changes what a tab runs on: a click opens or closes a row, the hover
//! icons open a new query, and the rest is in the right-click menu.

use std::collections::HashSet;

use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::{h_flex, v_flex, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::*;
use olv_core::{ConnectionConfig, Engine, Environment};
use olv_drivers::{ColumnInfo, TableDetail, TableKind, TableRef};
use uuid::Uuid;

use super::{
    button, colors, connection_menu, engine_short, env_dot, icons, mod_key, small_text, table_key,
    ts, ConnState, Detail, Level, NewConnection, PaletteClose, PaletteDown, PaletteRun, PaletteUp,
    TableKey, Workspace,
};

/// The tree shows this many columns under a table; the rest are one row
/// that opens the table's details.
pub(super) const TREE_COLUMNS: usize = 12;

/// The open connection switcher: a filter and the row the keys move.
pub(super) struct Switcher {
    pub(super) filter: Entity<InputState>,
    pub(super) highlight: usize,
    before: Option<FocusHandle>,
    _changes: Subscription,
}

/// Statement shapes "Generate SQL" writes into the editor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Generate {
    Select,
    Insert,
    Update,
    Delete,
}

/// A statement for `table` (already quoted) over `columns`, left for the user
/// to finish: values are `/* name type */` placeholders, never guesses.
/// `top`: the engine caps rows with `TOP` (SQL Server), not `LIMIT`.
pub(crate) fn generate_sql(
    kind: Generate,
    table: &str,
    columns: &[ColumnInfo],
    quote: impl Fn(&str) -> String,
    top: bool,
) -> String {
    let names: Vec<String> = columns.iter().map(|c| quote(&c.name)).collect();
    let hole = |c: &ColumnInfo| format!("/* {} {} */", c.name, c.data_type.to_lowercase());
    let keys: Vec<&ColumnInfo> = columns.iter().filter(|c| c.primary_key).collect();
    let filter = if keys.is_empty() {
        "/* condition */".to_owned()
    } else {
        keys.iter()
            .map(|c| format!("{} = {}", quote(&c.name), hole(c)))
            .collect::<Vec<_>>()
            .join(" and ")
    };
    match kind {
        Generate::Select => {
            let list = if names.is_empty() {
                "*".to_owned()
            } else {
                names.join(", ")
            };
            if top {
                format!("select top (100) {list}\nfrom {table};")
            } else {
                format!("select {list}\nfrom {table}\nlimit 100;")
            }
        }
        Generate::Insert => format!(
            "insert into {table} ({})\nvalues ({});",
            names.join(", "),
            columns.iter().map(hole).collect::<Vec<_>>().join(", ")
        ),
        Generate::Update => {
            let set: Vec<String> = columns
                .iter()
                .filter(|c| !c.primary_key)
                .map(|c| format!("{} = {}", quote(&c.name), hole(c)))
                .collect();
            format!(
                "update {table}\nset {}\nwhere {filter};",
                set.join(",\n    ")
            )
        }
        Generate::Delete => format!("delete from {table}\nwhere {filter};"),
    }
}

/// Every word of `query` appears somewhere in `text` (any order, any case).
fn matches_words(text: &str, query: &str) -> bool {
    if query.trim().is_empty() {
        return true;
    }
    let text = text.to_lowercase();
    query
        .split_whitespace()
        .all(|w| text.contains(&w.to_lowercase()))
}

/// One row of the database tree, or one table with what is open under it.
/// Plain data: the tree is a virtual list that builds elements only for
/// the items on screen, so 1,400 tables cost what 30 do.
#[derive(Clone)]
pub(super) enum TreeItem {
    /// A connection's row.
    Db { id: Uuid, open: bool, front: bool },
    /// Under an open connection whose tables are not there: connecting,
    /// failed, or not read yet.
    DbStatus { id: Uuid },
    /// Under an open connection that has no tables.
    NoTables,
    /// A schema folder.
    Folder { key: String, label: String, open: bool },
    /// Tables or Views under a schema (or the connection).
    Group {
        key: String,
        sel: String,
        level: usize,
        open: bool,
        view: bool,
        count: usize,
    },
    /// A table of the front tab's database: the full row and its children.
    Table { t: TableRef, level: usize },
    /// A table of a database no front tab uses: its columns from the list.
    BrowseTable { id: Uuid, t: TableRef, level: usize },
    /// The find matched nothing.
    NoMatch(String),
    /// The find could not look in these databases (tables not read).
    NotSearched(String),
}

impl TreeItem {
    /// What decides the item's height, for knowing when the list's cached
    /// heights went stale.
    fn shape(&self, h: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        std::mem::discriminant(self).hash(h);
        match self {
            TreeItem::Db { id, open, .. } => (id, open).hash(h),
            TreeItem::DbStatus { id } => id.hash(h),
            TreeItem::Folder { key, open, .. } => (key, open).hash(h),
            TreeItem::Group { key, open, .. } => (key, open).hash(h),
            TreeItem::Table { t, .. } | TreeItem::BrowseTable { t, .. } => {
                (&t.schema, &t.name).hash(h)
            }
            TreeItem::NoMatch(q) => q.hash(h),
            TreeItem::NotSearched(n) => n.hash(h),
            TreeItem::NoTables => {}
        }
    }
}

/// An order-free hash of a set, for the tree's shape.
fn set_hash<'a, T: std::hash::Hash + 'a>(items: impl Iterator<Item = T>) -> u64 {
    use std::hash::Hasher;
    let (mut x, mut n) = (0u64, 0u64);
    for i in items {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        i.hash(&mut h);
        x ^= h.finish();
        n += 1;
    }
    x ^ n.rotate_left(32)
}

impl Workspace {
    // ---- switcher -----------------------------------------------------------

    /// The databases the switcher lists, filtered, most dangerous first.
    pub(super) fn switcher_items(&self, cx: &App) -> Vec<&ConnectionConfig> {
        let query = self
            .switcher
            .as_ref()
            .map(|s| s.filter.read(cx).value().to_string())
            .unwrap_or_default();
        let mut items: Vec<&ConnectionConfig> = self
            .store
            .all()
            .iter()
            .filter(|c| c.engine != Engine::Ssh)
            .filter(|c| {
                matches_words(
                    &format!(
                        "{} {} {} {}",
                        c.name,
                        c.environment.label(),
                        engine_short(c.engine),
                        conn_database(c).unwrap_or_default()
                    ),
                    &query,
                )
            })
            .collect();
        let rank = |e: Environment| match e {
            Environment::Prod => 0,
            Environment::Staging => 1,
            Environment::Dev => 2,
            Environment::Local => 3,
        };
        items.sort_by_key(|c| rank(c.environment));
        items
    }

    pub(super) fn open_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.switcher.is_some() {
            return;
        }
        let before = window.focused(cx);
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Find a connection"));
        let changes = cx.subscribe(&filter, |this, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                if let Some(s) = &mut this.switcher {
                    s.highlight = 0;
                }
                cx.notify();
            }
        });
        filter.update(cx, |s, cx| s.focus(window, cx));
        // Start on the connection in use, so Enter keeps it.
        let current = self.doc.active;
        self.switcher = Some(Switcher {
            filter,
            highlight: 0,
            before,
            _changes: changes,
        });
        let at = self
            .switcher_items(cx)
            .iter()
            .position(|c| Some(c.id) == current)
            .unwrap_or(0);
        if let Some(s) = &mut self.switcher {
            s.highlight = at;
        }
        cx.notify();
    }

    pub(super) fn close_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(s) = self.switcher.take() {
            if let Some(h) = s.before {
                h.focus(window, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn toggle_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.switcher.is_some() {
            self.close_switcher(window, cx);
        } else {
            self.open_switcher(window, cx);
        }
    }

    fn switcher_move(&mut self, by: isize, cx: &mut Context<Self>) {
        let n = self.switcher_items(cx).len();
        if let Some(s) = &mut self.switcher {
            if n > 0 {
                s.highlight = (s.highlight as isize + by).rem_euclid(n as isize) as usize;
            }
        }
        cx.notify();
    }

    /// Points this tab at the picked database (Prod asks first).
    pub(super) fn switcher_pick(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        self.close_switcher(window, cx);
        self.pick_connection(id, window, cx);
    }

    fn switcher_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let at = self.switcher.as_ref().map_or(0, |s| s.highlight);
        let id = self.switcher_items(cx).get(at).map(|c| c.id);
        match id {
            Some(id) => self.switcher_pick(id, window, cx),
            None => cx.notify(),
        }
    }

    pub(super) fn render_switcher(&self, s: &Switcher, cx: &mut Context<Self>) -> impl IntoElement {
        let items = self.switcher_items(cx);
        let current = self.doc.active;
        let mut list = v_flex().p_1();
        if items.is_empty() {
            list = list.child(div().px_2().py_2().child(small_text(
                if self.store.all().iter().any(|c| c.engine != Engine::Ssh) {
                    "No connection matches."
                } else {
                    "No databases yet. Add one below."
                },
            )));
        }
        for (i, c) in items.iter().enumerate() {
            let id = c.id;
            let on = i == s.highlight;
            let name = c.name.clone();
            list = list.child(
                h_flex()
                    .id(SharedString::from(format!("sw-{id}")))
                    .debug_selector(move || format!("conn-{name}"))
                    .h(px(44.))
                    .px_2()
                    .gap_3()
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_size(px(ts::BODY))
                    .when(on, |d| d.bg(colors::bg_selected()))
                    .hover(|d| d.bg(colors::bg_selected()))
                    .border_1()
                    .border_color(if self.reveal == Some(id) {
                        colors::accent()
                    } else {
                        gpui_kit::transparent_black().into()
                    })
                    // The same two lines as the card above: the name gets the
                    // whole width, where it is and what it is go under it.
                    .child(env_dot(c.environment, self.is_open(id)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().child(c.name.clone()))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(ts::SMALL))
                                    .text_color(colors::text_muted())
                                    .child(match conn_database(c) {
                                        Some(d) => format!("{} · {} · {d}", c.environment.label(), engine_short(c.engine)),
                                        None => format!("{} · {}", c.environment.label(), engine_short(c.engine)),
                                    }),
                            ),
                    )
                    // The one in use: a check in its own column at the end.
                    .child(
                        div()
                            .w(px(16.))
                            .flex_shrink_0()
                            .when(current == Some(id), |d| {
                                d.child(icons::commit().size(px(14.)).text_color(colors::accent()))
                            }),
                    )
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.switcher_pick(id, window, cx)),
                    )
                    .context_menu(connection_menu(cx.entity().downgrade(), id, false)),
            );
        }
        // Drawn over everything, anchored under the address bar's chip.
        let width = 380.;
        let list_el = v_flex()
            .id("switcher")
            .debug_selector(|| "switcher".into())
            .key_context("Switcher")
            .on_action(cx.listener(|this, _: &PaletteUp, _, cx| this.switcher_move(-1, cx)))
            .on_action(cx.listener(|this, _: &PaletteDown, _, cx| this.switcher_move(1, cx)))
            .on_action(cx.listener(|this, _: &PaletteRun, w, cx| this.switcher_enter(w, cx)))
            .on_action(cx.listener(|this, _: &PaletteClose, w, cx| this.close_switcher(w, cx)))
            // A row's right-click menu draws outside the list: a press on
            // it must not close the list (that would take the menu with it
            // before its item runs).
            .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                if !crate::menu_state::menu_open() {
                    this.close_switcher(window, cx)
                }
            }))
            .w(px(width))
            .max_h(px(520.))
            .occlude()
            .bg(colors::bg_elevated())
            .border_1()
            .border_color(colors::border())
            .rounded(px(8.))
            .shadow_lg()
            .child(
                div()
                    .p_2()
                    .border_b_1()
                    .border_color(colors::border())
                    .child(
                        Input::new(&s.filter).small().cleanable(true).prefix(
                            icons::search()
                                .size(px(14.))
                                .text_color(colors::text_muted()),
                        ),
                    ),
            )
            .child(
                div()
                    .px_3()
                    .pt_2()
                    .text_size(px(ts::SMALL))
                    .text_color(colors::text_muted())
                    .child("Connections"),
            )
            .child(
                div()
                    .id("switcher-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(list),
            )
            .child(
                h_flex()
                    .id("switcher-new")
                    .debug_selector(|| "switcher-new".into())
                    .mx_1()
                    .mb_1()
                    .mt_1()
                    .h(px(32.))
                    .px_2()
                    .gap_2()
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_size(px(ts::BODY))
                    .hover(|d| d.bg(colors::bg_selected()))
                    .child(icons::plus().size(px(14.)).text_color(colors::text_muted()))
                    .child(div().flex_1().child("New connection"))
                    .child(small_text(format!("{}+N", mod_key())))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_switcher(window, cx);
                        this.open_form(&NewConnection, window, cx);
                    })),
            );
        div().absolute().top(px(38.)).left_2().child(
            deferred(anchored().snap_to_window_with_margin(px(8.)).child(list_el)).with_priority(1),
        )
    }

    // ---- tree actions ---------------------------------------------------------

    /// The table as SQL should name it: quoted, schema only when it is not
    /// the default one.
    pub(super) fn qualified_name(&self, t: &TableRef) -> String {
        let (style, current_db) = self.quote_style();
        let name = olv_sql::quote_ident(&t.name, style);
        match &t.schema {
            Some(s)
                if s != "public" && s != "main" && s != "dbo" && Some(s) != current_db.as_ref() =>
            {
                format!("{}.{name}", olv_sql::quote_ident(s, style))
            }
            _ => name,
        }
    }

    fn quote_style(&self) -> (olv_sql::QuoteStyle, Option<String>) {
        match self.active_config() {
            Some(c) if c.engine == Engine::Mysql => {
                (olv_sql::QuoteStyle::Backtick, c.database.clone())
            }
            Some(c) if c.engine == Engine::SqlServer => (olv_sql::QuoteStyle::Bracket, None),
            Some(c) if c.engine == Engine::ClickHouse => (olv_sql::QuoteStyle::ClickHouse, None),
            _ => (olv_sql::QuoteStyle::Double, None),
        }
    }

    /// A click on a table: it becomes the selected one. Runs nothing.
    pub(super) fn select_table(
        &mut self,
        t: TableRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = table_key(&t);
        if !self.doc.expanded.contains_key(&key) {
            self.doc.expanded.insert(key.clone(), Detail::Loading);
            self.load_detail(t, window, cx);
        }
        self.doc.selected_table = Some(key);
        self.picked(window, cx);
        cx.notify();
    }

    /// Puts text at the editor's caret and focuses the editor.
    pub(super) fn insert_at_caret(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = text.to_owned();
        self.doc.editor.update(cx, |e, cx| {
            let value = e.value().to_string();
            let at = e.cursor().min(value.len());
            let new = format!("{}{text}{}", &value[..at], &value[at..]);
            let caret = super::position_of(&new, at + text.len());
            e.set_value(new, window, cx);
            e.set_cursor_position(caret, window, cx);
            e.focus(window, cx);
        });
        self.refresh_target(cx);
        cx.notify();
    }

    /// Generate SQL: written at the caret, never run. Waits for the table's
    /// columns if they are not loaded yet.
    pub(super) fn generate(
        &mut self,
        t: TableRef,
        kind: Generate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = table_key(&t);
        match self.doc.expanded.get(&key) {
            Some(Detail::Ready(d)) => {
                let sql = self.generated(&t, kind, d);
                self.insert_at_caret(&sql, window, cx);
            }
            Some(Detail::Failed(e)) => {
                let e = e.clone();
                self.info(Level::Error, format!("Could not read {}: {e}", t.name));
                cx.notify();
            }
            _ => {
                self.doc.pending_generate = Some((key.clone(), kind));
                if let std::collections::hash_map::Entry::Vacant(e) = self.doc.expanded.entry(key) {
                    e.insert(Detail::Loading);
                    self.load_detail(t, window, cx);
                }
            }
        }
    }

    pub(super) fn generated(&self, t: &TableRef, kind: Generate, d: &TableDetail) -> String {
        let (style, _) = self.quote_style();
        let top = self.active_config().map(|c| c.engine) == Some(Engine::SqlServer);
        generate_sql(
            kind,
            &self.qualified_name(t),
            &d.columns,
            |n| olv_sql::quote_ident(n, style),
            top,
        )
    }

    /// Called when a table's columns arrive: finishes a waiting Generate.
    pub(super) fn detail_arrived(
        &mut self,
        key: &TableKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((want, kind)) = self.doc.pending_generate.clone() else {
            return;
        };
        if &want != key {
            return;
        }
        self.doc.pending_generate = None;
        let Some(t) = self
            .doc
            .tables
            .iter()
            .find(|t| &table_key(t) == key)
            .cloned()
        else {
            return;
        };
        self.generate(t, kind, window, cx);
    }

    pub(super) fn preview_table(
        &mut self,
        t: &TableRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sql = self.first_rows_sql(t, " ");
        self.preview(sql, window, cx);
    }

    fn table_in_new_tab(&mut self, t: &TableRef, window: &mut Window, cx: &mut Context<Self>) {
        let sql = self.first_rows_sql(t, "\n");
        let conn = self.doc.active;
        self.open_query_tab(conn, &sql, window, cx);
    }

    /// The statements that create a table or view (DB-4), read from the
    /// server in the background: into a new SQL tab, or to the clipboard.
    pub(crate) fn table_ddl(
        &mut self,
        t: TableRef,
        copy: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ConnState::Connected { session, .. } = &self.doc.conn else {
            self.info(Level::Warning, "Not connected: connect to read the DDL.");
            cx.notify();
            return;
        };
        let session = session.clone();
        let doc_id = self.doc.id();
        let conn = self.doc.active;
        let name = t.name.clone();
        let pending = crate::io::spawn(async move {
            let mut s = session.lock().await;
            s.table_ddl(&t).await
        });
        cx.spawn_in(window, async move |this, cx| {
            let executor = cx.background_executor().clone();
            let ddl: Result<String, String> = match pending.wait(&executor).await {
                Ok(Ok(d)) => Ok(d),
                Ok(Err(e)) => Err(e.message),
                Err(e) => Err(e.to_string()),
            };
            let _ = this.update_in(cx, |this, window, cx| match ddl {
                Ok(ddl) if copy => {
                    cx.write_to_clipboard(ClipboardItem::new_string(ddl));
                    this.in_doc(doc_id, |this| {
                        this.info(Level::Info, format!("Copied the DDL of {name}"));
                    });
                    cx.notify();
                }
                Ok(ddl) => {
                    this.open_query_tab(conn, &format!("{ddl}\n"), window, cx);
                    this.doc.title = format!("{name} DDL");
                    cx.notify();
                }
                Err(e) => {
                    this.in_doc(doc_id, |this| {
                        this.info(Level::Error, format!("Could not read the DDL of {name}: {e}"));
                    });
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The first 100 rows of a table: SQL Server says `TOP`, the rest `LIMIT`.
    fn first_rows_sql(&self, t: &TableRef, gap: &str) -> String {
        let name = self.qualified_name(t);
        match self.active_config().map(|c| c.engine) {
            Some(Engine::SqlServer) => format!("select top (100) *{gap}from {name};"),
            _ => format!("select * from {name}{gap}limit 100;"),
        }
    }

    fn copy_text(&mut self, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        self.info(Level::Info, format!("Copied {text}"));
        cx.notify();
    }

    // ---- tree -----------------------------------------------------------------

    /// Right-click on a table or view.
    fn table_menu(
        &self,
        t: TableRef,
        cx: &mut Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        let ws = cx.entity().downgrade();
        let is_view = t.kind == TableKind::View;
        let row = format!("tf:{}", self.qualified_name(&t));
        move |menu, window, cx| {
            let menu = crate::menu_state::track_menu_for(menu, row.clone(), cx).min_w(px(super::MENU_MIN_W));
            type Act = fn(&mut Workspace, &TableRef, &mut Window, &mut Context<Workspace>);
            let item = |label: &'static str, icon: gpui_kit::component::Icon, f: Act| {
                let (ws, t) = (ws.clone(), t.clone());
                PopupMenuItem::new(label)
                    .icon(icons::in_menu(icon))
                    .on_click(move |_, window, cx| {
                        let _ = ws.update(cx, |this, cx| f(this, &t, window, cx));
                    })
            };
            let gen = |kind: Generate| {
                let (ws, t) = (ws.clone(), t.clone());
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    let _ = ws.update(cx, |this, cx| this.generate(t.clone(), kind, window, cx));
                }
            };
            let ddl = {
                let (ws, t) = (ws.clone(), t.clone());
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    let _ = ws.update(cx, |this, cx| this.table_ddl(t.clone(), false, window, cx));
                }
            };
            let (g1, g2, g3, g4) = (
                gen(Generate::Select),
                gen(Generate::Insert),
                gen(Generate::Update),
                gen(Generate::Delete),
            );
            menu.item(
                item("Open details", icons::table(), |this, t, w, cx| {
                    this.open_details(super::details_tab::Target::Table(t.clone()), w, cx)
                })
                .action(Box::new(super::ToggleDetails)),
            )
            .item(item("Preview 100 rows", icons::view(), |this, t, w, cx| {
                this.preview_table(t, w, cx)
            }))
            .item(item(
                "Open in new SQL tab",
                icons::sql_file(),
                |this, t, w, cx| this.table_in_new_tab(t, w, cx),
            ))
            .submenu_with_icon(
                Some(icons::in_menu(icons::generate())),
                "Generate SQL",
                window,
                cx,
                move |m, _, cx| {
                    let m = crate::menu_state::track_menu(m, cx).min_w(px(super::MENU_MIN_W));
                    let m = m
                        .item(PopupMenuItem::new("DDL (CREATE)").on_click(ddl.clone()))
                        .separator()
                        .item(PopupMenuItem::new("SELECT").on_click(g1.clone()));
                    if is_view {
                        return m;
                    }
                    m.item(PopupMenuItem::new("INSERT").on_click(g2.clone()))
                        .item(PopupMenuItem::new("UPDATE").on_click(g3.clone()))
                        .item(PopupMenuItem::new("DELETE").on_click(g4.clone()))
                },
            )
            .separator()
            .item(item("Copy name", icons::copy(), |this, t, _, cx| {
                let name = this.qualified_name(t);
                this.copy_text(name, cx)
            }))
            .item(item("Copy DDL", icons::copy(), |this, t, w, cx| {
                this.table_ddl(t.clone(), true, w, cx)
            }))
            .item(item("Refresh", icons::reconnect(), |this, _, w, cx| {
                this.refresh_tables(w, cx)
            }))
        }
    }

    /// A group row: chevron, label, count on the right.
    /// A group row under a table (Columns, Indexes, Keys): the tree's look.
    fn group_row(
        id: SharedString,
        label: &'static str,
        count: String,
        open: bool,
        indent: f32,
    ) -> Stateful<Div> {
        let icon = match label {
            "Columns" => Some(icons::column()),
            "Indexes" => Some(icons::index()),
            "Keys" => Some(icons::key()),
            _ => None,
        };
        let sel = id.clone();
        h_flex()
            .id(id)
            .debug_selector(move || sel.to_string())
            .h(px(28.))
            .pl(px(indent))
            .pr(px(6.))
            .gap(px(6.))
            .cursor_pointer()
            .text_color(colors::text_soft())
            .hover(|d| d.bg(colors::bg_selected()).text_color(colors::text()))
            .child(
                div()
                    .w(px(14.))
                    .flex_shrink_0()
                    .flex()
                    .justify_center()
                    .text_color(colors::text_muted())
                    .child(
                        if open {
                            icons::chevron_down()
                        } else {
                            icons::chevron_right()
                        }
                        .size(px(14.)),
                    ),
            )
            .children(icon.map(|i| {
                div()
                    .flex_shrink_0()
                    .text_color(colors::text_muted())
                    .child(i.size(px(15.)))
            }))
            .child(div().flex_1().child(label))
            .child(
                div()
                    .text_size(px(ts::SMALL))
                    .text_color(colors::text_muted())
                    .child(count),
            )
    }

    fn render_table_row(&self, t: &TableRef, level: usize, cx: &mut Context<Self>) -> Div {
        let key = table_key(t);
        let q = self.qualified_name(t);
        let open = self.doc.open_tables.contains(&key);
        // Picked, or its right-click menu is open: the menu's row is marked.
        let selected = self.doc.selected_table.as_ref() == Some(&key)
            || crate::menu_state::menu_for(&format!("tf:{q}"));
        let (toggle, pick, show) = (t.clone(), t.clone(), t.clone());
        let group: SharedString = format!("tbl-row-{q}").into();
        let row = h_flex()
            .id(SharedString::from(format!("tbl-{q}")))
            .group(group.clone())
            .relative()
            .debug_selector({
                let q = q.clone();
                move || format!("tbl-{q}")
            })
            .h(px(28.))
            .pl(px(8. + level as f32 * 16.))
            .pr(px(6.))
            .gap(px(6.))
            .cursor_pointer()
            .text_color(colors::text_soft())
            .when(selected, |d| d.bg(colors::bg_selected()).text_color(colors::text()))
            .when(!selected, |d| {
                d.hover(|d| d.bg(colors::bg_selected()).text_color(colors::text()))
            })
            .child(
                div()
                    .id(SharedString::from(format!("tbl-open-{q}")))
                    .debug_selector({
                        let q = q.clone();
                        move || format!("tbl-open-{q}")
                    })
                    .size(px(14.))
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .text_color(colors::text_muted())
                    .hover(|d| d.bg(colors::bg_selected()).text_color(colors::text()))
                    .child(
                        if open {
                            icons::chevron_down()
                        } else {
                            icons::chevron_right()
                        }
                        .size(px(14.)),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.toggle_table(toggle.clone(), window, cx)
                    })),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(colors::text_muted())
                    .child(
                        if t.kind == TableKind::View {
                            icons::view()
                        } else {
                            icons::table()
                        }
                        .size(px(15.)),
                    ),
            )
            // Inside a schema folder the folder already names the schema.
            .child(div().min_w_0().truncate().child(if level >= 3 { t.name.clone() } else { q.clone() }))
            .child(
                div()
                    .absolute()
                    .right(px(4.))
                    .invisible()
                    .group_hover(group, |s| s.visible())
                    .bg(colors::bg_selected())
                    .child(details_button(format!("tbl-details-{q}"), &t.name, cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.open_details(super::details_tab::Target::Table(show.clone()), window, cx)
                    }))),
            )
            .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                if ev.click_count() >= 2 {
                    this.toggle_table(pick.clone(), window, cx);
                } else {
                    this.select_table(pick.clone(), window, cx);
                }
            }))
            .context_menu(self.table_menu(t.clone(), cx));
        let mut out = v_flex().child(row);
        if open {
            out = out.child(self.render_table_children(t, &q, level, cx));
        }
        out
    }

    /// Under an open table: its first columns, then Indexes and Foreign keys
    /// as closed groups.
    fn render_table_children(
        &self,
        t: &TableRef,
        q: &str,
        level: usize,
        cx: &mut Context<Self>,
    ) -> Div {
        // Under the table's name: its chevron and icon slots, one step in.
        let x = 8. + (level + 1) as f32 * 16.;
        let key = table_key(t);
        let body = v_flex();
        let d = match self.doc.expanded.get(&key) {
            None | Some(Detail::Loading) => {
                return body.child(
                    div()
                        .pl(px(x + 20.))
                        .pr_2()
                        .h(px(28.))
                        .flex()
                        .items_center()
                        .min_w_0()
                        .child(
                            div()
                                .truncate()
                                .child(small_text(self.loading_columns_text())),
                        ),
                )
            }
            Some(Detail::Failed(e)) => {
                return body.child(
                    h_flex()
                        .pl(px(x + 20.))
                        .py_1()
                        .gap_2()
                        .text_color(colors::warn())
                        .child(icons::warning().size(px(13.)))
                        .child(
                            div()
                                .text_size(px(ts::SMALL))
                                .child(format!("Could not load: {e}")),
                        ),
                )
            }
            Some(Detail::Ready(d)) => d,
        };
        let fk_cols: HashSet<&str> = d
            .foreign_keys
            .iter()
            .flat_map(|f| f.columns.iter().map(String::as_str))
            .collect();
        let (style, _) = self.quote_style();
        let mut body = body;
        // Columns, Indexes, Keys: three groups, Columns open by default.
        let cols_id = format!("cols-{q}");
        let cols_open = !self.doc.groups_open.contains(&cols_id);
        {
            let g = cols_id.clone();
            body = body.child(
                Self::group_row(cols_id.into(), "Columns", d.columns.len().to_string(), cols_open, x)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.doc.groups_open.remove(&g) {
                            this.doc.groups_open.insert(g.clone());
                        }
                        cx.notify();
                    })),
            );
        }
        if d.columns.is_empty() && cols_open {
            body = body.child(
                div()
                    .pl(px(x + 36.))
                    .h(px(28.))
                    .child(small_text("No columns.")),
            );
        }
        for c in d.columns.iter().take(if cols_open { TREE_COLUMNS } else { 0 }) {
            let name = olv_sql::quote_ident(&c.name, style);
            let (n1, n2) = (name.clone(), name.clone());
            let is_fk = fk_cols.contains(c.name.as_str());
            let ws = cx.entity().downgrade();
            body = body.child(
                h_flex()
                    .id(SharedString::from(format!("col-{q}-{}", c.name)))
                    .debug_selector({
                        let s = format!("col-{q}-{}", c.name);
                        move || s.clone()
                    })
                    .h(px(28.))
                    .pl(px(x + 16.))
                    .pr_2()
                    .gap_2()
                    .hover(|d| d.bg(colors::bg_selected()))
                    .child(
                        div()
                            .w(px(14.))
                            .flex_shrink_0()
                            .text_color(if c.primary_key {
                                colors::accent()
                            } else {
                                colors::text_muted()
                            })
                            .when(c.primary_key, |d| d.child(icons::key().size(px(13.))))
                            .when(!c.primary_key && is_fk, |d| {
                                d.child(icons::link().size(px(13.)))
                            }),
                    )
                    .child(div().min_w_0().truncate().child(c.name.clone()))
                    .child(div().flex_1())
                    .child(
                        div()
                            .flex_shrink_0()
                            .max_w(px(110.))
                            .truncate()
                            .text_size(px(ts::SMALL))
                            .font_family(crate::fonts::mono())
                            .text_color(colors::text_muted())
                            .child(super::short_type(&c.data_type)),
                    )
                    .tooltip({
                        let mut tip = format!(
                            "{} {}{}  ·  double-click to insert",
                            c.name,
                            c.data_type.to_lowercase(),
                            if c.primary_key { ", primary key" } else { "" }
                        );
                        if let Some(note) = &c.comment {
                            tip.push_str(&format!("\n{note}"));
                        }
                        move |window, cx| crate::menu_state::Tip::new(tip.clone()).build(window, cx)
                    })
                    .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                        if ev.click_count() >= 2 {
                            this.insert_at_caret(&n1, window, cx);
                        }
                    }))
                    .context_menu(move |menu, _, cx| {
                        let menu =
                            crate::menu_state::track_menu(menu, cx).min_w(px(super::MENU_MIN_W));
                        let (a, b) = (ws.clone(), ws.clone());
                        let (x, y) = (n2.clone(), n2.clone());
                        menu.item(
                            PopupMenuItem::new("Insert at cursor")
                                .icon(icons::in_menu(icons::insert()))
                                .on_click(move |_, window, cx| {
                                    let _ = a.update(cx, |this, cx| {
                                        this.insert_at_caret(&x, window, cx)
                                    });
                                }),
                        )
                        .item(
                            PopupMenuItem::new("Copy name")
                                .icon(icons::in_menu(icons::copy()))
                                .on_click(move |_, _, cx| {
                                    let _ = b.update(cx, |this, cx| this.copy_text(y.clone(), cx));
                                }),
                        )
                    }),
            );
        }
        let more = d.columns.len().saturating_sub(TREE_COLUMNS);
        if more > 0 && cols_open {
            let pick = t.clone();
            body = body.child(
                h_flex()
                    .id(SharedString::from(format!("more-{q}")))
                    .debug_selector({
                        let s = format!("more-{q}");
                        move || s.clone()
                    })
                    .h(px(28.))
                    .pl(px(x + 36.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_size(px(ts::SMALL))
                    .text_color(colors::accent())
                    .hover(|d| d.bg(colors::bg_selected()))
                    .child(format!(
                        "{more} more column{}",
                        if more == 1 { "" } else { "s" }
                    ))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_table(pick.clone(), window, cx)
                    })),
            );
        }
        for (gid, label, count) in [
            ("idx", "Indexes", d.indexes.len()),
            ("fk", "Keys", d.foreign_keys.len()),
            ("chk", "Checks", d.checks.len()),
        ] {
            if count == 0 {
                continue;
            }
            let id = format!("{gid}-{q}");
            let open = self.doc.groups_open.contains(&id);
            let g = id.clone();
            body = body.child(
                Self::group_row(id.clone().into(), label, count.to_string(), open, x).on_click(
                    cx.listener(move |this, _, _, cx| {
                        if !this.doc.groups_open.remove(&g) {
                            this.doc.groups_open.insert(g.clone());
                        }
                        cx.notify();
                    }),
                ),
            );
            if !open {
                continue;
            }
            let lines: Vec<(String, String)> = if gid == "idx" {
                d.indexes
                    .iter()
                    .map(|i| {
                        let kind = if i.primary {
                            "  primary key"
                        } else if i.unique {
                            "  unique"
                        } else {
                            ""
                        };
                        (i.name.clone(), format!("({}){kind}", i.columns.join(", ")))
                    })
                    .collect()
            } else if gid == "chk" {
                d.checks
                    .iter()
                    .map(|k| (k.name.clone(), k.expr.clone()))
                    .collect()
            } else {
                d.foreign_keys
                    .iter()
                    .map(|f| {
                        let cols = if f.ref_columns.is_empty() {
                            String::new()
                        } else {
                            format!("({})", f.ref_columns.join(", "))
                        };
                        (f.columns.join(", "), format!("→ {}{cols}", f.ref_table))
                    })
                    .collect()
            };
            for (name, fact) in lines {
                let tip = format!("{name} {fact}");
                body = body.child(
                    h_flex()
                        .id(SharedString::from(format!("{gid}-{q}-{name}")))
                        .h(px(28.))
                        .pl(px(x + 36.))
                        .pr_2()
                        .gap_2()
                        .child(div().flex_shrink_0().max_w(px(140.)).truncate().child(name))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(ts::SMALL))
                                .font_family(crate::fonts::mono())
                                .text_color(colors::text_muted())
                                .child(fact),
                        )
                        .tooltip(move |window, cx| {
                            crate::menu_state::Tip::new(tip.clone()).build(window, cx)
                        }),
                );
            }
        }
        body
    }

    // ---- the database tree ------------------------------------------------

    /// One tree row: indent, chevron slot, icon, name. Callers add what sits
    /// on the right and what a click does.
    fn tree_row(
        id: SharedString,
        sel: String,
        level: usize,
        open: Option<bool>,
        icon: Option<gpui_kit::component::Icon>,
        name: String,
    ) -> Stateful<Div> {
        let group: SharedString = format!("row-{id}").into();
        h_flex()
            .id(id)
            .debug_selector(move || sel.clone())
            .group(group)
            .h(px(28.))
            .pl(px(8. + level as f32 * 16.))
            .pr(px(6.))
            .gap(px(6.))
            .flex_shrink_0()
            .cursor_pointer()
            .text_color(colors::text_soft())
            .hover(|d| d.bg(colors::bg_selected()).text_color(colors::text()))
            .child(
                div()
                    .w(px(14.))
                    .flex_shrink_0()
                    .flex()
                    .justify_center()
                    .text_color(colors::text_muted())
                    .children(open.map(|o| {
                        if o {
                            icons::chevron_down()
                        } else {
                            icons::chevron_right()
                        }
                        .size(px(14.))
                    })),
            )
            .children(icon.map(|i| {
                div()
                    .flex_shrink_0()
                    .text_color(colors::text_muted())
                    .child(i.size(px(15.)))
            }))
            // A connection's name stays whole up to 150 px; what follows it
            // (its database) is cut first.
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .when(level == 0, |d| d.flex_shrink_0().max_w(px(150.)))
                    .child(name),
            )
    }

    /// A count on the right of a group row.
    fn tree_count(n: usize) -> Div {
        div()
            .ml_auto()
            .pl_1()
            .flex_shrink_0()
            .text_size(px(ts::SMALL))
            .text_color(colors::text_muted())
            .child(n.to_string())
    }

    /// Whether a tree row is open: its default, flipped by a click.
    fn side_open(&self, key: &str, default: bool) -> bool {
        self.side_toggled.contains(key) != default
    }

    fn flip_side(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.side_toggled.remove(&key) {
            self.side_toggled.insert(key);
        }
        cx.notify();
    }

    /// The tables of a database: from a tab on it when one is connected,
    /// else from the side's own one-off load.
    fn with_tables<R>(
        &self,
        id: Uuid,
        f: impl FnOnce(&[TableRef], &olv_sql::complete::Schema, bool) -> R,
    ) -> Option<R> {
        let on = |d: &super::Doc| {
            d.active == Some(id) && matches!(d.conn, ConnState::Connected { .. })
        };
        if on(&self.doc) {
            return Some(f(&self.doc.tables, &self.doc.schema.borrow(), true));
        }
        if let Some(d) = self.parked.iter().find(|d| on(d)) {
            return Some(f(&d.tables, &d.schema.borrow(), false));
        }
        match self.side_browse.get(&id) {
            Some(Browse::Ready { tables, schema }) => Some(f(tables, schema, false)),
            _ => None,
        }
    }

    /// Where a database stands, for its row: tabs first, then the side's load.
    fn db_state(&self, id: Uuid) -> DbState {
        let docs = std::iter::once(&self.doc).chain(self.parked.iter());
        let mut state = DbState::Idle;
        for d in docs.filter(|d| d.active == Some(id)) {
            match &d.conn {
                ConnState::Connected { .. } => return DbState::Connected,
                ConnState::Connecting => state = DbState::Loading,
                ConnState::Failed(e) if state == DbState::Idle => {
                    state = DbState::Failed(e.clone())
                }
                _ => {}
            }
        }
        if state == DbState::Idle {
            match self.side_browse.get(&id) {
                Some(Browse::Loading) => state = DbState::Loading,
                Some(Browse::Failed(e)) => state = DbState::Failed(e.clone()),
                _ => {}
            }
        }
        state
    }

    /// Reads a database's tables for the side without a tab: connect, list,
    /// hang up. Columns come with the list (the same query autocomplete uses).
    pub(super) fn browse_db(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let Some(config) = self.store.get(id).cloned() else {
            return;
        };
        let route = match olv_core::ssh_route(self.store.all(), &config) {
            Ok(r) => r,
            Err(why) => {
                self.side_browse.insert(id, Browse::Failed(why));
                cx.notify();
                return;
            }
        };
        self.side_browse.insert(id, Browse::Loading);
        let secrets = self.secrets.clone();
        let pool = self.ssh_pool.clone();
        let known_hosts = self.known_hosts.clone();
        let pending = super::io::spawn(async move {
            let (target, _tunnel) =
                super::open_target(&config, &route, &*secrets, &pool, &known_hosts).await?;
            let mut session = olv_drivers::connect(&target, &*secrets).await?;
            let cancel = session.cancel_handle();
            let (tables, columns) = super::load_schema(&mut *session, &cancel, super::SCHEMA_WAIT)
                .await
                .map_err(olv_drivers::DriverError::connect)?;
            Ok::<_, olv_drivers::DriverError>((tables, columns))
        });
        cx.spawn_in(window, async move |this, cx| {
            let executor = cx.background_executor().clone();
            let result = pending
                .wait(&executor)
                .await
                .map_err(olv_drivers::DriverError::connect)
                .and_then(|r| r);
            let _ = this.update(cx, |this, cx| {
                let b = match result {
                    Ok((tables, columns)) => Browse::Ready {
                        schema: super::build_schema(
                            &tables,
                            columns,
                            this.store.get(id).map_or(Default::default(), |c| {
                                crate::grid_edit::quote_style(c.engine)
                            }),
                        ),
                        tables,
                    },
                    Err(e) => Browse::Failed(e.message),
                };
                this.side_browse.insert(id, b);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// A click on a database row: open or close it; opening one nothing has
    /// loaded yet reads its tables.
    fn toggle_db(&mut self, id: Uuid, default: bool, window: &mut Window, cx: &mut Context<Self>) {
        let key = format!("d:{id}");
        let opening = !self.side_open(&key, default);
        self.flip_side(key, cx);
        if opening
            && self.with_tables(id, |_, _, _| ()).is_none()
            && self.db_state(id) == DbState::Idle
        {
            self.browse_db(id, window, cx);
        }
    }

    /// The first rows of a table on any database, in a new query tab.
    fn open_rows_on(&mut self, id: Uuid, t: &TableRef, window: &mut Window, cx: &mut Context<Self>) {
        let engine = self.store.get(id).map(|c| c.engine);
        let style = quote_for(engine);
        let mut name = olv_sql::quote_ident(&t.name, style);
        if let Some(sc) = &t.schema {
            if sc != "public" && sc != "main" && sc != "dbo" {
                name = format!("{}.{name}", olv_sql::quote_ident(sc, style));
            }
        }
        let sql = match engine {
            Some(Engine::SqlServer) => format!("select top (100) *\nfrom {name};"),
            _ => format!("select * from {name}\nlimit 100;"),
        };
        self.open_query_tab(Some(id), &sql, window, cx);
    }

    /// The tree when the workspace has no databases yet, else `None`.
    fn render_tree_empty(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dbs = self.store.all().iter().filter(|c| c.engine != Engine::Ssh).count();
        if dbs > 0 {
            return None;
        }
        Some(
            v_flex()
                .px_3()
                .py_2()
                .gap_3()
                .items_start()
                .text_size(px(ts::BODY))
                .child(small_text("No databases in this workspace yet."))
                .child(
                    button("tree-new-conn")
                        .debug_selector(|| "tree-new-conn".into())
                        .small()
                        .outline()
                        .icon(icons::plus())
                        .label("Add a database")
                        .tooltip(format!("Add a database ({}+N)", mod_key()))
                        .on_click(cx.listener(|this, _, w, cx| this.open_conn_form(None, w, cx))),
                )
                .into_any_element(),
        )
    }

    /// The tree as plain items, top to bottom. Cheap: no elements.
    pub(super) fn tree_items(&self, cx: &App) -> Vec<TreeItem> {
        let mut out = Vec::new();
        let query = self.schema_filter.read(cx).value().trim().to_string();
        let filtering = !query.is_empty();
        let mut shown = 0;
        for c in self.store.all().iter().filter(|c| c.engine != Engine::Ssh) {
            let id = c.id;
            let front = self.doc.active == Some(id);
            let hits = if filtering {
                self.with_tables(id, |tables, _, _| {
                    tables.iter().filter(|t| matches_words(&t.name, &query)).count()
                })
                .unwrap_or(0)
            } else {
                0
            };
            if filtering && !matches_words(&c.name, &query) && hits == 0 {
                continue;
            }
            shown += 1;
            let open = self.side_open(&format!("d:{id}"), front) || (filtering && hits > 0);
            out.push(TreeItem::Db { id, open, front });
            if !open {
                continue;
            }
            let read = self.with_tables(id, |tables, _, is_front| {
                self.db_body_items(id, tables, is_front && front, &query, &mut out)
            });
            if read.is_none() {
                out.push(TreeItem::DbStatus { id });
            }
        }
        if shown == 0 {
            out.push(TreeItem::NoMatch(query.clone()));
        }
        // The find only sees tables already read: say which databases it
        // could not look in, so a miss is not taken for "not there".
        if filtering {
            let unread: Vec<&str> = self
                .store
                .all()
                .iter()
                .filter(|c| c.engine != Engine::Ssh && self.with_tables(c.id, |_, _, _| ()).is_none())
                .map(|c| c.name.as_str())
                .collect();
            if !unread.is_empty() {
                out.push(TreeItem::NotSearched(unread.join(", ")));
            }
        }
        out
    }

    /// What changes an item's height, besides the items themselves: open
    /// toggles and what has been read under open tables.
    pub(super) fn tree_shape(&self, items: &[TreeItem]) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        items.len().hash(&mut h);
        for i in items {
            i.shape(&mut h);
        }
        set_hash(self.side_toggled.iter()).hash(&mut h);
        set_hash(self.doc.groups_open.iter()).hash(&mut h);
        set_hash(self.doc.open_tables.iter()).hash(&mut h);
        set_hash(self.doc.expanded.iter().map(|(k, d)| {
            let n = match d {
                Detail::Ready(d) => (3 + d.columns.len(), d.indexes.len(), d.foreign_keys.len(), d.checks.len()),
                Detail::Failed(_) => (2, 0, 0, 0),
                Detail::Loading => (1, 0, 0, 0),
            };
            (k, n)
        }))
        .hash(&mut h);
        h.finish()
    }

    /// The element for one item.
    pub(super) fn render_tree_item(&self, item: &TreeItem, cx: &mut Context<Self>) -> AnyElement {
        let el = match item {
            TreeItem::Db { id, open, front } => match self.store.get(*id) {
                Some(c) => self.render_db_row(c, *open, *front, cx),
                None => div().into_any_element(),
            },
            TreeItem::DbStatus { id } => self.render_db_status(*id, cx),
            TreeItem::NoTables => div()
                .h(px(28.))
                .pl(px(46.))
                .flex()
                .items_center()
                .child(small_text("No tables yet."))
                .into_any_element(),
            TreeItem::Folder { key, label, open } => {
                let k = key.clone();
                Self::tree_row(key.clone().into(), key.clone(), 1, Some(*open), Some(icons::schema()), label.clone())
                    .on_click(cx.listener(move |this, _, _, cx| this.flip_side(k.clone(), cx)))
                    .into_any_element()
            }
            TreeItem::Group { key, sel, level, open, view, count } => {
                let k = key.clone();
                let icon = if *view { icons::view() } else { icons::table() };
                let label = if *view { "Views" } else { "Tables" };
                Self::tree_row(key.clone().into(), sel.clone(), *level, Some(*open), Some(icon), label.into())
                    .child(Self::tree_count(*count))
                    .on_click(cx.listener(move |this, _, _, cx| this.flip_side(k.clone(), cx)))
                    .into_any_element()
            }
            TreeItem::Table { t, level } => self.render_table_row(t, *level, cx).into_any_element(),
            TreeItem::BrowseTable { id, t, level } => self
                .with_tables(*id, |_, schema, _| self.render_browse_table(*id, t, *level, schema, cx))
                .unwrap_or_else(|| div().into_any_element()),
            TreeItem::NoMatch(query) => div()
                .px_3()
                .py_2()
                .child(small_text(format!("No database or table matches \u{201c}{query}\u{201d}.")))
                .into_any_element(),
            TreeItem::NotSearched(names) => div()
                .debug_selector(|| "tree-not-searched".into())
                .px_3()
                .py_2()
                .child(small_text(format!(
                    "Not searched, tables not read yet: {names}. Open one to search it."
                )))
                .into_any_element(),
        };
        // Room for the scrollbar: counts and status dots stay clear of it.
        div().pr(px(6.)).text_size(px(ts::BODY)).child(el).into_any_element()
    }

    /// A connection's row: name, database, environment, status; details and
    /// new query under the pointer.
    fn render_db_row(
        &self,
        c: &ConnectionConfig,
        open: bool,
        front: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = c.id;
        let state = self.db_state(id);
        let name = c.name.clone();
        let env = c.environment;
        // Element ids by connection id: two databases may share a name.
        let group: SharedString = format!("row-db-{id}").into();
        // The row shows the connection's name; say which database it
        // opens (on PostgreSQL the folders under it are its schemas).
        let db_word = c
            .database
            .as_ref()
            .filter(|d| !d.is_empty() && c.engine != Engine::Sqlite)
            .map(|d| format!(" · database {d}"))
            .unwrap_or_default();
        let details_tip = match c.database.as_ref().filter(|d| !d.is_empty() && c.engine != Engine::Sqlite) {
            Some(d) => format!("Details of database {d}: its tables, views and size"),
            None => format!("Details of {}: its tables, views and size", c.name),
        };
        let tip = format!(
            "{} · {} · {}{}{}",
            c.name,
            env.label(),
            engine_short(c.engine),
            db_word,
            match &state {
                DbState::Connected => " · connected".to_string(),
                DbState::Failed(e) => format!("\nCan't connect: {e}"),
                _ => String::new(),
            }
        );
        let status: AnyElement = match &state {
            DbState::Connected => div()
                .size(px(8.))
                .rounded_full()
                .bg(colors::ok_text())
                .into_any_element(),
            DbState::Loading => icons::spinner()
                .size(px(13.))
                .text_color(colors::text_muted())
                .into_any_element(),
            DbState::Failed(_) => icons::warning()
                .size(px(13.))
                .text_color(colors::error_text())
                .into_any_element(),
            DbState::Idle => div().into_any_element(),
        };
        let row = Self::tree_row(
            format!("db-{id}").into(),
            format!("db-{}", c.name),
            0,
            Some(open),
            Some(icons::database()),
            name.clone(),
        )
        // Where the folders under it are schemas (PostgreSQL, SQL
        // Server), the one database the connection opens, muted after
        // its name; cut first when the row is short.
        .when_some(
            c.database
                .clone()
                .filter(|d| {
                    !d.is_empty()
                        && *d != c.name
                        && matches!(c.engine, Engine::Postgres | Engine::SqlServer)
                }),
            |row, d| {
                row.child(
                    div()
                        .debug_selector({
                            let n = c.name.clone();
                            move || format!("db-name-{n}")
                        })
                        .min_w(px(24.))
                        .truncate()
                        .text_color(colors::text_muted())
                        .child(format!("· {d}")),
                )
            },
        )
        .child(super::env_word(env))
        // The status, swapped for "New query" under the pointer.
        .child(
            div()
                .ml_auto()
                .pl_1()
                .flex_shrink_0()
                .flex()
                .items_center()
                .group_hover(group.clone(), |s| s.invisible())
                .child(status),
        )
        .child(
            div()
                .absolute()
                .right(px(4.))
                .invisible()
                .group_hover(group.clone(), |s| s.visible())
                .flex()
                .bg(colors::bg_selected())
                .child(
                    button(SharedString::from(format!("db-details-{id}")))
                        .debug_selector({
                            let n = c.name.clone();
                            move || format!("db-details-{n}")
                        })
                        .ghost()
                        .xsmall()
                        .icon(icons::open_tab())
                        .tooltip(details_tip)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.open_database_details(id, window, cx);
                        })),
                )
                .child(
                    button(SharedString::from(format!("db-new-query-{id}")))
                        .debug_selector({
                            let n = c.name.clone();
                            move || format!("db-new-query-{n}")
                        })
                        .ghost()
                        .xsmall()
                        .icon(icons::plus())
                        .tooltip(format!("New query on {} ({})", c.name, env.label()))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.open_query_tab(Some(id), "", window, cx);
                        })),
                ),
        )
        .relative()
        .tooltip(move |window, cx| crate::menu_state::Tip::new(tip.clone()).build(window, cx))
        .on_click(cx.listener(move |this, _, window, cx| this.toggle_db(id, front, window, cx)))
        .context_menu(connection_menu(cx.entity().downgrade(), id, false));
        row.into_any_element()
    }

    /// Under an open connection whose tables are not there.
    fn render_db_status(&self, id: Uuid, cx: &mut Context<Self>) -> AnyElement {
        let state = self.db_state(id);
        match (None::<AnyElement>, &state) {
            (Some(b), _) => b,
            (None, DbState::Failed(e)) => h_flex()
                .h(px(28.))
                .pl(px(46.))
                .pr(px(6.))
                .gap(px(6.))
                .text_color(colors::error_text())
                .child(icons::warning().size(px(14.)))
                .child(div().flex_1().min_w_0().truncate().child(format!("Can't connect: {e}")))
                .child(
                    button(SharedString::from(format!("db-retry-{id}")))
                        .ghost()
                        .xsmall()
                        .icon(icons::reconnect())
                        .tooltip("Try again")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.side_browse.remove(&id);
                            this.browse_db(id, window, cx)
                        })),
                )
                .into_any_element(),
            (None, DbState::Loading) => div()
                .h(px(28.))
                .pl(px(46.))
                .flex()
                .items_center()
                .child(small_text("Connecting…"))
                .into_any_element(),
            (None, _) => h_flex()
                .id(SharedString::from(format!("db-load-{id}")))
                .h(px(28.))
                .pl(px(46.))
                .gap_2()
                .cursor_pointer()
                .text_color(colors::text_muted())
                .hover(|d| d.bg(colors::bg_selected()).text_color(colors::text()))
                .child(small_text("Not loaded. Click to read its tables."))
                .on_click(cx.listener(move |this, _, window, cx| this.browse_db(id, window, cx)))
                .into_any_element(),
        }
    }

    /// Under an open database: schemas (when there is more than the one),
    /// then Tables and Views, then tables. The front tab's database keeps
    /// the full rows (details, generate SQL, indexes, keys). Tables are
    /// grouped by schema in one pass.
    fn db_body_items(
        &self,
        id: Uuid,
        tables: &[TableRef],
        full: bool,
        query: &str,
        out: &mut Vec<TreeItem>,
    ) {
        if tables.is_empty() {
            out.push(TreeItem::NoTables);
            return;
        }
        let mut order: Vec<Option<String>> = Vec::new();
        let mut by_schema: std::collections::HashMap<Option<String>, (Vec<&TableRef>, Vec<&TableRef>)> =
            std::collections::HashMap::new();
        for t in tables {
            let e = by_schema.entry(t.schema.clone()).or_insert_with(|| {
                order.push(t.schema.clone());
                (Vec::new(), Vec::new())
            });
            if t.kind == TableKind::View {
                e.1.push(t);
            } else {
                e.0.push(t);
            }
        }
        let folders = order.len() > 1 || order.first().is_some_and(|s| s.is_some());
        for sc in order {
            let (tbls, views) = &by_schema[&sc];
            // Finding: a schema with no match is left out, not shown empty.
            if !query.is_empty()
                && !tbls.iter().chain(views.iter()).any(|t| matches_words(&t.name, query))
            {
                continue;
            }
            let mut level = 1;
            if folders {
                let label = sc.clone().unwrap_or_else(|| "(default)".into());
                let key = format!("s:{id}:{label}");
                let open = self.side_open(&key, true) || !query.is_empty();
                out.push(TreeItem::Folder { key, label, open });
                if !open {
                    continue;
                }
                level = 2;
            }
            for (all, view, gk, default) in [(tbls, false, "t", true), (views, true, "v", false)] {
                if all.is_empty() {
                    continue;
                }
                let list: Vec<&TableRef> = all.iter().copied().filter(|t| matches_words(&t.name, query)).collect();
                if list.is_empty() {
                    continue;
                }
                let key = format!("{gk}:{id}:{}", sc.clone().unwrap_or_default());
                let open = self.side_open(&key, default) || !query.is_empty();
                let sel = if level == 1 && full {
                    if view { "grp-views" } else { "grp-tables" }.to_string()
                } else {
                    key.clone()
                };
                let count = if query.is_empty() { all.len() } else { list.len() };
                out.push(TreeItem::Group { key, sel, level, open, view, count });
                if !open {
                    continue;
                }
                for t in list {
                    out.push(if full {
                        TreeItem::Table { t: t.clone(), level: level + 1 }
                    } else {
                        TreeItem::BrowseTable { id, t: t.clone(), level: level + 1 }
                    });
                }
            }
        }
    }

    /// A table on a database no front tab uses: its columns from the list.
    fn render_browse_table(
        &self,
        id: Uuid,
        t: &TableRef,
        level: usize,
        schema: &olv_sql::complete::Schema,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = format!("tb:{id}:{}.{}", t.schema.clone().unwrap_or_default(), t.name);
        let open = self.side_open(&key, false);
        let group: SharedString = format!("row-{key}").into();
        let (k, pick, show) = (key.clone(), t.clone(), t.clone());
        let icon = if t.kind == TableKind::View { icons::view() } else { icons::table() };
        let row = Self::tree_row(key.clone().into(), key.clone(), level, Some(open), Some(icon), t.name.clone())
            .when(crate::menu_state::menu_for(&key), |d| d.bg(colors::bg_selected()))
            .relative()
            .child(
                div()
                    .absolute()
                    .right(px(4.))
                    .invisible()
                    .group_hover(group, |s| s.visible())
                    .flex()
                    .bg(colors::bg_selected())
                    .child(details_button(format!("tbl-details-{key}"), &t.name, cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.open_details_on(id, super::details_tab::Target::Table(show.clone()), window, cx)
                    })))
                    .child(
                        button(SharedString::from(format!("rows-{key}")))
                            .ghost()
                            .xsmall()
                            .icon(icons::view())
                            .tooltip(format!("Open {} as rows (first 100)", t.name))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.open_rows_on(id, &pick, window, cx)
                            })),
                    ),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.flip_side(k.clone(), cx)))
            .context_menu(browse_menu(cx.entity().downgrade(), id, t.clone()));
        let mut out = v_flex().child(row);
        let ck = format!("c:{key}");
        let cols_open = open && self.side_open(&ck, true);
        if open {
            let n = schema
                .tables
                .iter()
                .find(|x| x.name == t.name && x.schema == t.schema)
                .map_or(0, |x| x.columns.len());
            let k2 = ck.clone();
            out = out.child(
                Self::group_row(ck.into(), "Columns", n.to_string(), cols_open, 8. + (level + 1) as f32 * 16.)
                    .on_click(cx.listener(move |this, _, _, cx| this.flip_side(k2.clone(), cx))),
            );
        }
        if cols_open {
            let cols = schema
                .tables
                .iter()
                .find(|x| x.name == t.name && x.schema == t.schema)
                .map(|x| x.columns.as_slice())
                .unwrap_or(&[]);
            if cols.is_empty() {
                out = out.child(
                    div()
                        .h(px(28.))
                        .pl(px(8. + (level + 2) as f32 * 16.))
                        .flex()
                        .items_center()
                        .child(small_text("No columns.")),
                );
            }
            for c in cols {
                out = out.child(
                    h_flex()
                        .h(px(28.))
                        .pl(px(8. + (level + 2) as f32 * 16.))
                        .pr(px(8.))
                        .gap(px(6.))
                        .text_color(colors::text_soft())
                        .child(icons::column().size(px(14.)).text_color(colors::text_muted()))
                        .child(div().min_w_0().truncate().child(c.name.clone()))
                        .child(
                            div()
                                .ml_auto()
                                .pl_1()
                                .flex_shrink_0()
                                .max_w(px(110.))
                                .truncate()
                                .text_size(px(ts::SMALL))
                                .font_family(crate::fonts::mono())
                                .text_color(colors::text_muted())
                                .child(super::short_type(&c.data_type)),
                        ),
                );
            }
        }
        out.into_any_element()
    }

    /// The whole Databases side: title, find field, tree.
    pub(super) fn render_db_page(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let m = mod_key();
        let filter = self.schema_filter.read(cx);
        let filter_focused = filter.focus_handle(cx).is_focused(window);
        let filter_empty = filter.value().is_empty();
        v_flex()
            .relative()
            .size_full()
            .child(
                h_flex()
                    .h(px(40.))
                    .flex_shrink_0()
                    .pl(px(12.))
                    .pr(px(6.))
                    .gap(px(4.))
                    .child(div().text_size(px(ts::BODY)).font_weight(FontWeight::MEDIUM).child("Databases"))
                    .child(div().flex_1())
                    .child(
                        button("side-add-db")
                            .debug_selector(|| "side-add-db".into())
                            .ghost()
                            .small()
                            .icon(icons::plus())
                            .tooltip(format!("Add a database ({m}+N)"))
                            .on_click(cx.listener(|this, _, w, cx| this.open_conn_form(None, w, cx))),
                    )
                    .child(
                        button("side-hide")
                            .debug_selector(|| "side-hide".into())
                            .ghost()
                            .small()
                            .icon(icons::panel_left())
                            .tooltip(format!("Hide side ({m}+B)"))
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Box::new(super::ToggleSidePanel), cx)
                            }),
                    ),
            )
            .child(
                div()
                    .id("schema-filter")
                    .debug_selector(|| "schema-filter".into())
                    .key_context("SchemaFilter")
                    .on_action(cx.listener(|this, _: &PaletteClose, window, cx| {
                        let f = this.schema_filter.clone();
                        f.update(cx, |s, cx| s.set_value("", window, cx));
                        cx.notify();
                    }))
                    // As in the mockup: a 30 px white field with a hairline,
                    // a search icon and the "/" key that jumps here.
                    .mx_2()
                    .mb(px(6.))
                    .h(px(30.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .px(px(8.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(if filter_focused {
                        colors::focus()
                    } else {
                        colors::border()
                    })
                    .bg(colors::bg_base())
                    .cursor_text()
                    .on_click(cx.listener(|this, _, window, cx| {
                        let f = this.schema_filter.clone();
                        f.update(cx, |s, cx| s.focus(window, cx));
                    }))
                    .child(
                        icons::search()
                            .size(px(15.))
                            .flex_shrink_0()
                            .text_color(colors::text_muted()),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.schema_filter)
                                .cleanable(true)
                                .appearance(false)
                                .bordered(false)
                                .focus_bordered(false)
                                .small()
                                .px_0(),
                        ),
                    )
                    .when(filter_empty, |d| {
                        d.child(
                            div()
                                .flex_shrink_0()
                                .px(px(5.))
                                .rounded(px(4.))
                                .border_1()
                                .border_color(colors::border())
                                .bg(colors::bg_selected())
                                .line_height(px(18.))
                                .text_size(px(ts::SMALL))
                                .text_color(colors::text_muted())
                                .child("/"),
                        )
                    }),
            )
            .child(self.render_tree_list(cx))
    }
}

impl Workspace {
    /// The tree as a virtual list: only the items on screen are built. The
    /// list keeps measured heights; they are dropped (scroll kept) when the
    /// tree's shape changes.
    fn render_tree_list(&self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(empty) = self.render_tree_empty(cx) {
            return div().flex_1().min_h_0().child(empty).into_any_element();
        }
        let items = self.tree_items(cx);
        let shape = self.tree_shape(&items);
        let state = &self.tree_list;
        // A new find starts at the top; other changes keep the place.
        let query = self.schema_filter.read(cx).value().trim().to_string();
        let new_find = *self.tree_list_query.borrow() != query;
        if new_find || shape != self.tree_list_shape.get() || state.item_count() != items.len() {
            let top = if new_find {
                gpui::ListOffset::default()
            } else {
                state.logical_scroll_top()
            };
            state.reset_with_uniform_height(items.len(), px(28.));
            state.scroll_to(gpui::ListOffset {
                item_ix: top.item_ix.min(items.len().saturating_sub(1)),
                offset_in_item: top.offset_in_item,
            });
            self.tree_list_shape.set(shape);
            *self.tree_list_query.borrow_mut() = query;
        }
        let items = std::rc::Rc::new(items);
        div()
            .id("schema-scroll")
            .debug_selector(|| "schema-scroll".into())
            .relative()
            .flex_1()
            .min_h_0()
            .child(
                list(
                    state.clone(),
                    cx.processor(move |this: &mut Self, ix: usize, _, cx| match items.get(ix) {
                        Some(item) => this.render_tree_item(item, cx),
                        None => div().into_any_element(),
                    }),
                )
                .size_full(),
            )
            .child(gpui_kit::component::scroll::Scrollbar::vertical(state))
            .into_any_element()
    }
}

/// The database a connection opens, when it names one (not SQLite's file).
fn conn_database(c: &ConnectionConfig) -> Option<&str> {
    c.database.as_deref().filter(|d| !d.is_empty() && c.engine != Engine::Sqlite)
}

/// The hover button on a database or table row that opens its Details tab.
fn details_button(
    id: String,
    name: &str,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let sel = id.clone();
    button(SharedString::from(id))
        .debug_selector(move || sel.clone())
        .ghost()
        .xsmall()
        .icon(icons::open_tab())
        .tooltip(format!("Details of {name}: columns, keys, DDL, data"))
        .on_click(on_click)
}

/// Right-click on a table of a database no front tab uses.
fn browse_menu(
    ws: WeakEntity<Workspace>,
    id: Uuid,
    t: TableRef,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    let row = format!("tb:{id}:{}.{}", t.schema.clone().unwrap_or_default(), t.name);
    move |menu, _, cx| {
        let menu = crate::menu_state::track_menu_for(menu, row.clone(), cx).min_w(px(super::MENU_MIN_W));
        let (a, b, c) = (ws.clone(), ws.clone(), ws.clone());
        let (t1, t2, name) = (t.clone(), t.clone(), t.name.clone());
        menu.item(
            PopupMenuItem::new("Open details").icon(icons::in_menu(icons::table())).on_click(move |_, window, cx| {
                let _ = a.update(cx, |this, cx| {
                    this.open_details_on(id, super::details_tab::Target::Table(t1.clone()), window, cx)
                });
            }),
        )
        .item(
            PopupMenuItem::new("Preview 100 rows").icon(icons::in_menu(icons::view())).on_click(move |_, window, cx| {
                let _ = b.update(cx, |this, cx| this.open_rows_on(id, &t2, window, cx));
            }),
        )
        .separator()
        .item(
            PopupMenuItem::new("Copy name").icon(icons::in_menu(icons::copy())).on_click(move |_, _, cx| {
                let _ = c.update(cx, |this, cx| this.copy_text(name.clone(), cx));
            }),
        )
    }
}

pub(crate) enum Browse {
    Loading,
    Ready {
        tables: Vec<TableRef>,
        schema: olv_sql::complete::Schema,
    },
    Failed(String),
}

/// How a database row shows its state.
#[derive(Clone, PartialEq, Eq)]
enum DbState {
    Idle,
    Loading,
    Connected,
    Failed(String),
}

/// How an engine quotes names.
fn quote_for(engine: Option<Engine>) -> olv_sql::QuoteStyle {
    match engine {
        Some(Engine::Mysql) => olv_sql::QuoteStyle::Backtick,
        Some(Engine::ClickHouse) => olv_sql::QuoteStyle::ClickHouse,
        Some(Engine::SqlServer) => olv_sql::QuoteStyle::Bracket,
        _ => olv_sql::QuoteStyle::Double,
    }
}
