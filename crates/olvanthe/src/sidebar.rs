//! The Databases page: the connection switcher card on top, a table filter,
//! then the schema tree.
//!
//! A child of `workspace`, so it reads the workspace's own fields. Nothing in
//! the tree runs SQL on a click: a click selects, the chevron or a double
//! click opens, and everything else is in the right-click menu.

use std::collections::HashSet;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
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
    let text = text.to_lowercase();
    query
        .split_whitespace()
        .all(|w| text.contains(&w.to_lowercase()))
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
                        "{} {} {}",
                        c.name,
                        c.environment.label(),
                        engine_short(c.engine)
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
        self.show_side = true;
        self.side_view = super::SideView::Connections;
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

    fn toggle_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    /// Opens the picked connection the way a click on it always has.
    pub(super) fn switcher_pick(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        self.close_switcher(window, cx);
        self.open_connection(id, window, cx);
    }

    fn switcher_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let at = self.switcher.as_ref().map_or(0, |s| s.highlight);
        let id = self.switcher_items(cx).get(at).map(|c| c.id);
        match id {
            Some(id) => self.switcher_pick(id, window, cx),
            None => cx.notify(),
        }
    }

    /// The card at the top of the sidebar: the connection this tab uses.
    fn render_switcher_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let cfg = self.active_config();
        let connected = matches!(self.doc.conn, ConnState::Connected { .. });
        let open = self.switcher.is_some();
        h_flex()
            .id("conn-switcher")
            .debug_selector(|| "conn-switcher".into())
            .mx_2()
            .mt_2()
            .px_3()
            .h(px(48.))
            .flex_shrink_0()
            .gap_3()
            .rounded(px(8.))
            .cursor_pointer()
            // A card on the window colour: one step up, two when open.
            .bg(if open {
                colors::bg_selected()
            } else {
                colors::bg_elevated()
            })
            .border_1()
            .border_color(colors::border())
            .hover(|d| d.bg(colors::bg_selected()))
            .when_some(cfg, |d, c| {
                d.child(env_dot(c.environment, connected)).child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .truncate()
                                .text_size(px(ts::BODY))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(c.name.clone()),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(ts::SMALL))
                                .text_color(colors::text_muted())
                                .child(format!(
                                    "{} · {}",
                                    c.environment.label(),
                                    engine_short(c.engine)
                                )),
                        ),
                )
            })
            .when(cfg.is_none(), |d| {
                d.child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(ts::BODY))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("Pick a connection"),
                        )
                        .child(small_text("No database on this tab")),
                )
            })
            .child(
                icons::switcher()
                    .size(px(14.))
                    .text_color(colors::text_muted()),
            )
            // Not while the list is open: it would sit on top of the list.
            .when(!open, |d| {
                d.tooltip(|window, cx| {
                    crate::menu_state::Tip::new("Switch connection").build(window, cx)
                })
            })
            .on_click(cx.listener(|this, _, window, cx| this.toggle_switcher(window, cx)))
            .context_menu({
                let ws = cx.entity().downgrade();
                let target = cfg.map(|c| (c.id, c.engine == Engine::Ssh));
                move |menu, window, cx| match target {
                    Some((id, ssh)) => connection_menu(ws.clone(), id, ssh)(menu, window, cx),
                    None => menu,
                }
            })
    }

    /// The list under the card: find, pick, or add a connection. Right-click
    /// a row for its menu (edit, delete, terminal…).
    fn render_switcher(&self, s: &Switcher, cx: &mut Context<Self>) -> impl IntoElement {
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
                                    .child(format!(
                                        "{} · {}",
                                        c.environment.label(),
                                        engine_short(c.engine)
                                    )),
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
        // Drawn over everything, anchored under the card, so it can be wider
        // than a slim sidebar: names are what people scan for.
        let width = (self.side_width - 16.).max(340.);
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
                        Input::new(&s.filter).small().prefix(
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
                    .overflow_y_scroll()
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
        div().absolute().top(px(58.)).left_2().child(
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
            Some(c) if c.engine == Engine::ClickHouse => (olv_sql::QuoteStyle::Backtick, None),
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
        // The pane shows what was picked (spec: click selects and shows).
        if !self.show_details {
            self.show_details = true;
            self.save_session(cx);
        }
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
        move |menu, window, cx| {
            let menu = crate::menu_state::track_menu(menu, cx).min_w(px(super::MENU_MIN_W));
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
            let (g1, g2, g3, g4) = (
                gen(Generate::Select),
                gen(Generate::Insert),
                gen(Generate::Update),
                gen(Generate::Delete),
            );
            menu.item(
                item("Show details", icons::value(), |this, t, w, cx| {
                    this.select_table(t.clone(), w, cx)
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
                    let m = m.item(PopupMenuItem::new("SELECT").on_click(g1.clone()));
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
            .item(item("Refresh", icons::reconnect(), |this, _, w, cx| {
                this.refresh_tables(w, cx)
            }))
        }
    }

    /// A group row: chevron, label, count on the right.
    fn group_row(
        id: SharedString,
        label: &'static str,
        count: String,
        open: bool,
        indent: f32,
    ) -> Stateful<Div> {
        let sel = id.clone();
        h_flex()
            .id(id)
            .debug_selector(move || sel.to_string())
            .h(px(28.))
            .pl(px(indent))
            .pr_2()
            .gap_1()
            .rounded(px(6.))
            .cursor_pointer()
            .text_color(colors::text_muted())
            .hover(|d| d.bg(colors::bg_elevated()))
            .child(
                if open {
                    icons::chevron_down()
                } else {
                    icons::chevron_right()
                }
                .size(px(12.)),
            )
            .child(div().flex_1().child(label))
            .child(div().text_size(px(ts::SMALL)).child(count))
    }

    fn render_tree(&self, cx: &mut Context<Self>) -> Div {
        let mut tree = v_flex().px_2().pb_3().text_size(px(ts::BODY));
        // A workspace with no databases yet: say so and offer to add one.
        if !self.store.all().iter().any(|c| c.engine != Engine::Ssh) {
            return tree.child(
                v_flex()
                    .px_2()
                    .py_2()
                    .gap_3()
                    .items_start()
                    .child(small_text("No databases in this workspace yet."))
                    .child(
                        button("tree-new-conn")
                            .debug_selector(|| "tree-new-conn".into())
                            .small()
                            .outline()
                            .icon(icons::plus())
                            .label("New connection")
                            .tooltip(format!("New connection ({}+N)", mod_key()))
                            .on_click(
                                cx.listener(|this, _, w, cx| this.open_conn_form(None, w, cx)),
                            ),
                    ),
            );
        }
        if !matches!(self.doc.conn, ConnState::Connected { .. }) {
            let msg = match (&self.doc.conn, self.active_config()) {
                (_, None) => "Pick a connection above to see its tables.",
                (ConnState::Connecting, _) => "Connecting…",
                (ConnState::Failed(_), _) => "Not connected. Pick it above to try again.",
                _ => "Not connected.",
            };
            return tree.child(div().px_2().py_2().child(small_text(msg)));
        }
        let query = self.schema_filter.read(cx).value().to_string();
        for (kind, label, gid) in [
            (TableKind::Table, "Tables", "grp-tables"),
            (TableKind::View, "Views", "grp-views"),
        ] {
            let all: Vec<&TableRef> = self.doc.tables.iter().filter(|t| t.kind == kind).collect();
            if all.is_empty() {
                continue;
            }
            let shown: Vec<&TableRef> = all
                .iter()
                .copied()
                .filter(|t| matches_words(&self.qualified_name(t), &query))
                .collect();
            let open = self.doc.groups_open.contains(gid) != (kind == TableKind::Table);
            let count = if query.trim().is_empty() {
                all.len().to_string()
            } else {
                format!("{} of {}", shown.len(), all.len())
            };
            let g = gid.to_owned();
            tree = tree.child(
                Self::group_row(gid.into(), label, count, open, 4.).on_click(cx.listener(
                    move |this, _, _, cx| {
                        if !this.doc.groups_open.remove(g.as_str()) {
                            this.doc.groups_open.insert(g.clone());
                        }
                        cx.notify();
                    },
                )),
            );
            if open {
                for t in shown {
                    tree = tree.child(self.render_table_row(t, cx));
                }
            }
        }
        if self.doc.tables.is_empty() {
            tree = tree.child(div().px_2().py_1().child(small_text("No tables yet.")));
        } else if !query.trim().is_empty()
            && !self
                .doc
                .tables
                .iter()
                .any(|t| matches_words(&self.qualified_name(t), &query))
        {
            tree = tree.child(div().px_2().py_1().child(small_text(format!(
                "No table matches \u{201c}{}\u{201d}.",
                query.trim()
            ))));
        }
        tree
    }

    fn render_table_row(&self, t: &TableRef, cx: &mut Context<Self>) -> Div {
        let key = table_key(t);
        let q = self.qualified_name(t);
        let open = self.doc.open_tables.contains(&key);
        let selected = self.doc.selected_table.as_ref() == Some(&key);
        let (toggle, pick) = (t.clone(), t.clone());
        let row = h_flex()
            .id(SharedString::from(format!("tbl-{q}")))
            .debug_selector({
                let q = q.clone();
                move || format!("tbl-{q}")
            })
            .h(px(30.))
            .pl(px(16.))
            .pr_2()
            .gap_1()
            .rounded(px(6.))
            .cursor_pointer()
            .when(selected, |d| d.bg(colors::accent_soft()))
            .when(!selected, |d| d.hover(|d| d.bg(colors::bg_elevated())))
            .child(
                div()
                    .id(SharedString::from(format!("tbl-open-{q}")))
                    .debug_selector({
                        let q = q.clone();
                        move || format!("tbl-open-{q}")
                    })
                    .size(px(20.))
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.))
                    .text_color(colors::text_muted())
                    .hover(|d| d.bg(colors::bg_selected()).text_color(colors::text()))
                    .child(
                        if open {
                            icons::chevron_down()
                        } else {
                            icons::chevron_right()
                        }
                        .size(px(13.)),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.toggle_table(toggle.clone(), window, cx)
                    })),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(if selected {
                        colors::accent()
                    } else {
                        colors::text_muted()
                    })
                    .child(
                        if t.kind == TableKind::View {
                            icons::view()
                        } else {
                            icons::table()
                        }
                        .size(px(14.)),
                    ),
            )
            .child(div().pl_1().min_w_0().truncate().child(q.clone()))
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
            out = out.child(self.render_table_children(t, &q, cx));
        }
        out
    }

    /// Under an open table: its first columns, then Indexes and Foreign keys
    /// as closed groups.
    fn render_table_children(&self, t: &TableRef, q: &str, cx: &mut Context<Self>) -> Div {
        let key = table_key(t);
        let body = v_flex();
        let d = match self.doc.expanded.get(&key) {
            None | Some(Detail::Loading) => {
                return body.child(
                    div()
                        .pl(px(56.))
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
                        .pl(px(56.))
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
        if d.columns.is_empty() {
            body = body.child(
                div()
                    .pl(px(56.))
                    .h(px(28.))
                    .child(small_text("No columns.")),
            );
        }
        for c in d.columns.iter().take(TREE_COLUMNS) {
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
                    .pl(px(40.))
                    .pr_2()
                    .gap_2()
                    .rounded(px(6.))
                    .hover(|d| d.bg(colors::bg_elevated()))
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
        if more > 0 {
            let pick = t.clone();
            body = body.child(
                h_flex()
                    .id(SharedString::from(format!("more-{q}")))
                    .debug_selector({
                        let s = format!("more-{q}");
                        move || s.clone()
                    })
                    .h(px(28.))
                    .pl(px(62.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_size(px(ts::SMALL))
                    .text_color(colors::accent())
                    .hover(|d| d.bg(colors::bg_elevated()))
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
            ("fk", "Foreign keys", d.foreign_keys.len()),
            ("chk", "Checks", d.checks.len()),
        ] {
            if count == 0 {
                continue;
            }
            let id = format!("{gid}-{q}");
            let open = self.doc.groups_open.contains(&id);
            let g = id.clone();
            body = body.child(
                Self::group_row(id.clone().into(), label, count.to_string(), open, 38.).on_click(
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
                        .pl(px(62.))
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

    /// The whole Databases page.
    pub(super) fn render_db_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tree = self.render_tree(cx);
        let has_tables = !self.doc.tables.is_empty();
        v_flex()
            .relative()
            .size_full()
            .child(self.render_switcher_card(cx))
            .when(has_tables, |d| {
                d.child(
                    div()
                        .id("schema-filter")
                        .debug_selector(|| "schema-filter".into())
                        .key_context("SchemaFilter")
                        .on_action(cx.listener(|this, _: &PaletteClose, window, cx| {
                            let f = this.schema_filter.clone();
                            f.update(cx, |s, cx| s.set_value("", window, cx));
                            cx.notify();
                        }))
                        .mx_2()
                        .mt_2()
                        .child(
                            Input::new(&self.schema_filter).small().prefix(
                                icons::search()
                                    .size(px(14.))
                                    .text_color(colors::text_muted()),
                            ),
                        ),
                )
            })
            .child(
                div()
                    .id("schema-scroll")
                    .mt_1()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(tree),
            )
            .when_some(self.switcher.as_ref(), |d, s| {
                d.child(self.render_switcher(s, cx))
            })
    }
}
