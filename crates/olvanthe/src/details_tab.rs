//! The Details tab (L9, layout A of docs/design/details/mockup.html): one
//! table or one database, shown properly. A header with the facts that
//! matter, then one sub-tab at a time. Read-only, except Change structure
//! (details_alter.rs): columns change through a preview of the ALTER.
//!
//! It borrows the session of the SQL tab it was opened from (the same
//! connection, no second login); its reads wait while that tab runs a
//! statement.

use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::InputState;
use gpui_kit::component::{h_flex, v_flex, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::*;
use olv_core::{Engine, Environment};
use olv_drivers::{
    CollectSink, Column, DriverError, Incoming, RoleInfo, Routine, TableDetail, TableKind, TableRef, TableStats,
    TriggerInfo, Value,
};
use olv_sql::QuoteStyle;
use uuid::Uuid;

use super::{button, env_word, small_text, ButtonOff as _, ConnState, Level, MainTab, SharedSession, Workspace};
use crate::colors;
use crate::colors::type_scale as ts;
use crate::icons;
use crate::io;

#[path = "details_alter.rs"]
mod details_alter;
#[path = "details_objects.rs"]
mod details_objects;

/// What a Details tab shows.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Target {
    Table(TableRef),
    Database,
    /// One function or procedure: its own page (DB-7, option B).
    Routine(Routine),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sub {
    Columns,
    Indexes,
    Checks,
    Relations,
    Ddl,
    Data,
    Overview,
    Tables,
    Views,
    Triggers,
    Functions,
    Roles,
    /// A routine's page has one view: its source.
    Source,
}

enum Load<T> {
    Loading,
    Ready(T),
    Failed(String),
}

/// How the database names things, for the SQL this tab writes.
#[derive(Clone)]
pub(crate) struct Place {
    pub(crate) connection: Uuid,
    pub(crate) conn_name: String,
    pub(crate) env: Environment,
    pub(crate) engine: Engine,
    /// The database (or schema) the connection is in, for the path.
    pub(crate) database: Option<String>,
    /// The connection is marked read-only: no Change structure.
    pub(crate) read_only: bool,
    /// What the server says it is ("PostgreSQL 16.16"), top right of a
    /// database's page. Empty: the engine's name.
    pub(crate) version: String,
    /// The role this session runs as: marked You among the roles.
    pub(crate) me: Option<String>,
}

pub(crate) struct DetailsView {
    pub(crate) place: Place,
    pub(crate) target: Target,
    session: SharedSession,
    ws: WeakEntity<Workspace>,
    /// Where Back goes, and the sub-tab it was on.
    back: Vec<(Target, Sub)>,
    pub(crate) sub: Sub,
    detail: Load<TableDetail>,
    stats: Load<Vec<(TableRef, TableStats)>>,
    incoming: Load<Vec<Incoming>>,
    ddl: Option<Load<String>>,
    data: Option<Load<(Vec<Column>, Vec<Vec<Value>>)>>,
    /// Every table and view the side tree knows, for the database view.
    tables: Vec<TableRef>,
    /// Sort of the database's table list: column and descending.
    sort: (u8, bool),
    /// The full Tables list is a virtual list: only rows on screen are built.
    tables_scroll: UniformListScrollHandle,
    /// Bumped on every load: an answer for an older one is dropped.
    gen: u64,
    focus: FocusHandle,
    /// Change structure: the columns as the user wants them.
    edit: Option<crate::alter::StructEdit>,
    /// The cell being typed in.
    cell: Option<details_alter::StructCell>,
    /// Apply is running.
    applying: bool,
    /// Why Apply stopped, or what to fix first.
    alter_error: Option<String>,
    /// The database's functions and roles: read once, kept while the tab
    /// goes to a function and Back (Refresh reads them again).
    routines: Option<Load<Option<Vec<Routine>>>>,
    roles: Option<Load<Option<Vec<RoleInfo>>>>,
    /// The table's triggers (`None` inside: the engine has none).
    triggers: Load<Option<Vec<TriggerInfo>>>,
    /// The routine's source (`None` inside: this login may not read it)
    /// and the triggers that call it.
    source: Load<Option<String>>,
    callers: Load<Vec<(TableRef, String)>>,
    /// Filter of the Functions list (made at first draw: it needs a window).
    pub(crate) fn_filter: Option<Entity<InputState>>,
    /// Show functions that extensions made (PostGIS…).
    show_ext: bool,
    fn_scroll: UniformListScrollHandle,
}

impl Focusable for DetailsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl DetailsView {
    pub(crate) fn new(
        place: Place,
        target: Target,
        session: SharedSession,
        tables: Vec<TableRef>,
        ws: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        let sub = first_sub(&target);
        let mut v = Self {
            place,
            target,
            session,
            ws,
            back: Vec::new(),
            sub,
            detail: Load::Loading,
            stats: Load::Loading,
            incoming: Load::Loading,
            ddl: None,
            data: None,
            tables,
            sort: (2, true),
            tables_scroll: UniformListScrollHandle::new(),
            gen: 0,
            focus: cx.focus_handle(),
            edit: None,
            cell: None,
            applying: false,
            alter_error: None,
            routines: None,
            roles: None,
            triggers: Load::Loading,
            source: Load::Loading,
            callers: Load::Loading,
            fn_filter: None,
            show_ext: false,
            fn_scroll: UniformListScrollHandle::new(),
        };
        v.load(cx);
        v
    }

    /// The tab's label.
    pub(crate) fn title(&self) -> String {
        match &self.target {
            Target::Table(t) => t.name.clone(),
            Target::Database => self
                .place
                .database
                .clone()
                .unwrap_or_else(|| self.place.conn_name.clone()),
            Target::Routine(r) => format!("{}()", r.name),
        }
    }

    pub(crate) fn icon(&self) -> Icon {
        match &self.target {
            Target::Table(t) if t.kind == TableKind::View => icons::view(),
            Target::Table(_) => icons::table(),
            Target::Database => icons::database(),
            Target::Routine(_) => icons::function(),
        }
    }

    fn quote(&self) -> QuoteStyle {
        match self.place.engine {
            Engine::Mysql => QuoteStyle::Backtick,
            Engine::ClickHouse => QuoteStyle::ClickHouse,
            Engine::SqlServer => QuoteStyle::Bracket,
            _ => QuoteStyle::Double,
        }
    }

    fn q(&self, name: &str) -> String {
        olv_sql::quote_ident(name, self.quote())
    }

    /// `schema.name` unless the schema is the usual one.
    fn qualified(&self, t: &TableRef) -> String {
        match &t.schema {
            Some(s) if !matches!(s.as_str(), "public" | "main" | "dbo")
                && Some(s) != self.place.database.as_ref() =>
            {
                format!("{}.{}", self.q(s), self.q(&t.name))
            }
            _ => self.q(&t.name),
        }
    }

    fn first_rows_sql(&self, t: &TableRef) -> String {
        let name = self.qualified(t);
        match self.place.engine {
            Engine::SqlServer => format!("select top (100) *\nfrom {name};"),
            _ => format!("select * from {name}\nlimit 100;"),
        }
    }

    /// Reads everything the front sub-tab and the header need.
    pub(crate) fn load(&mut self, cx: &mut Context<Self>) {
        self.gen += 1;
        let gen = self.gen;
        self.detail = Load::Loading;
        self.stats = Load::Loading;
        self.incoming = Load::Loading;
        self.ddl = None;
        self.data = None;
        self.triggers = Load::Loading;
        self.source = Load::Loading;
        self.callers = Load::Loading;
        match self.target.clone() {
            Target::Routine(r) => return self.load_routine(r, gen, cx),
            Target::Table(t) => self.load_triggers(t, gen, cx),
            Target::Database => self.load_objects(cx),
        }
        let session = self.session.clone();
        let target = self.target.clone();
        let pending = io::spawn(async move {
            let mut s = session.lock().await;
            match &target {
                Target::Table(t) => {
                    let detail = s.describe_table(t).await;
                    let stats = s.table_stats(Some(t)).await;
                    let incoming = s.referencing(t).await;
                    (Some(detail), stats, Some(incoming))
                }
                _ => (None, s.table_stats(None).await, None),
            }
        });
        cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let res = pending.wait(&executor).await;
            let _ = this.update(cx, |this, cx| {
                if this.gen != gen {
                    return;
                }
                let msg = |e: DriverError| e.message;
                match res {
                    Ok((detail, stats, incoming)) => {
                        if let Some(d) = detail {
                            this.detail = d.map_or_else(|e| Load::Failed(msg(e)), Load::Ready);
                        }
                        // Statistics are a nicety: a role that may not read
                        // them still sees the rest.
                        this.stats = stats.map_or_else(|e| Load::Failed(msg(e)), Load::Ready);
                        if let Some(i) = incoming {
                            this.incoming = i.map_or_else(|e| Load::Failed(msg(e)), Load::Ready);
                        }
                    }
                    Err(e) => this.detail = Load::Failed(e),
                }
                this.load_sub(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// DDL and Data are read when first shown.
    fn load_sub(&mut self, cx: &mut Context<Self>) {
        let Target::Table(t) = self.target.clone() else { return };
        let gen = self.gen;
        let session = self.session.clone();
        match self.sub {
            Sub::Ddl if self.ddl.is_none() => {
                self.ddl = Some(Load::Loading);
                let pending = io::spawn(async move { session.lock().await.table_ddl(&t).await });
                cx.spawn(async move |this, cx| {
                    let executor = cx.background_executor().clone();
                    let res = pending.wait(&executor).await;
                    let _ = this.update(cx, |this, cx| {
                        if this.gen == gen {
                            this.ddl = Some(match res {
                                Ok(Ok(d)) => Load::Ready(d),
                                Ok(Err(e)) => Load::Failed(e.message),
                                Err(e) => Load::Failed(e),
                            });
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
            Sub::Data if self.data.is_none() => {
                self.data = Some(Load::Loading);
                let sql = self.first_rows_sql(&t);
                let pending = io::spawn(async move {
                    let mut sink = CollectSink::default();
                    let mut s = session.lock().await;
                    s.execute(&sql, &mut sink).await.map(|_| (sink.columns, sink.rows))
                });
                cx.spawn(async move |this, cx| {
                    let executor = cx.background_executor().clone();
                    let res = pending.wait(&executor).await;
                    let _ = this.update(cx, |this, cx| {
                        if this.gen == gen {
                            this.data = Some(match res {
                                Ok(Ok(d)) => Load::Ready(d),
                                Ok(Err(e)) => Load::Failed(e.message),
                                Err(e) => Load::Failed(e),
                            });
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
            _ => {}
        }
    }

    pub(crate) fn show(&mut self, sub: Sub, cx: &mut Context<Self>) {
        self.sub = sub;
        self.load_sub(cx);
        cx.notify();
    }

    /// Opens another object in this same tab; Back returns.
    pub(crate) fn go(&mut self, target: Target, cx: &mut Context<Self>) {
        if target == self.target || self.held(cx) {
            return;
        }
        let old = std::mem::replace(&mut self.target, target);
        self.back.push((old, self.sub));
        self.sub = first_sub(&self.target);
        self.load(cx);
        self.tell_workspace(cx);
    }

    fn go_back(&mut self, cx: &mut Context<Self>) {
        if self.held(cx) {
            return;
        }
        if let Some((t, sub)) = self.back.pop() {
            self.target = t;
            self.sub = sub;
            self.load(cx);
            self.tell_workspace(cx);
        }
    }

    /// Structure changes wait: leaving this table would lose them. With
    /// none, Change structure just ends.
    fn held(&mut self, cx: &mut Context<Self>) -> bool {
        if self.unapplied() > 0 {
            self.alter_error = Some("Apply or discard the structure changes first: leaving this table would lose them.".into());
            cx.notify();
            return true;
        }
        self.edit = None;
        self.cell = None;
        self.alter_error = None;
        false
    }

    /// The tab's title changed: the bar redraws.
    fn tell_workspace(&self, cx: &mut Context<Self>) {
        let _ = self.ws.update(cx, |_, cx| cx.notify());
    }

    fn copy(&self, text: String, what: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        let what = what.to_owned();
        let _ = self.ws.update(cx, |w, cx| {
            w.info(Level::Info, format!("Copied {what}"));
            cx.notify();
        });
    }

    fn open_sql(&self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let conn = Some(self.place.connection);
        let _ = self.ws.update(cx, |w, cx| w.open_query_tab(conn, &text, window, cx));
    }

    /// A JOIN from `from` (its columns) to `to` (its columns).
    fn join_sql(&self, from: &TableRef, cols: &[String], to: &TableRef, to_cols: &[String]) -> String {
        let (a, b) = (self.qualified(from), self.qualified(to));
        let on = cols
            .iter()
            .zip(to_cols)
            .map(|(c, r)| format!("{b}.{} = {a}.{}", self.q(r), self.q(c)))
            .collect::<Vec<_>>()
            .join(" and ");
        format!("join {b} on {on}")
    }

    // ---- render --------------------------------------------------------

    fn path(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let sep = || icons::chevron_right().size(px(12.)).text_color(colors::text_muted());
        let crumb = |id: &'static str, text: String, to: Option<Target>, cx: &mut Context<Self>| {
            let link = to.is_some();
            div()
                .id(id)
                .text_size(px(ts::SMALL))
                .text_color(if link { colors::text_soft() } else { colors::text_muted() })
                .when_some(to, |d, to| {
                    d.cursor_pointer()
                        .hover(|s| s.text_color(colors::text()).underline())
                        .on_click(cx.listener(move |this, _, _, cx| this.go(to.clone(), cx)))
                })
                .child(text)
        };
        let mut row = h_flex().gap_1p5().min_w_0();
        if !self.back.is_empty() {
            row = row.child(
                button("details-back")
                    .debug_selector(|| "details-back".into())
                    .ghost()
                    .xsmall()
                    .icon(icons::arrow_left())
                    .tooltip("Back")
                    .on_click(cx.listener(|this, _, _, cx| this.go_back(cx))),
            );
        }
        let on_table = !matches!(self.target, Target::Database);
        row = row.child(crumb("crumb-conn", self.place.conn_name.clone(), None, cx));
        if let Some(db) = &self.place.database {
            row = row.child(sep()).child(crumb(
                "crumb-db",
                db.clone(),
                on_table.then_some(Target::Database),
                cx,
            ));
        }
        let schema_of = match &self.target {
            Target::Table(t) => Some((t.schema.clone(), t.name.clone())),
            Target::Routine(r) => Some((r.schema.clone(), r.signature())),
            Target::Database => None,
        };
        if let Some((schema, name)) = schema_of {
            if let Some(s) = schema.filter(|s| Some(s) != self.place.database.as_ref()) {
                row = row.child(sep()).child(crumb("crumb-schema", s, None, cx));
            }
            row = row.child(sep()).child(crumb("crumb-table", name, None, cx));
        }
        row
    }

    fn facts(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let size = |s: &TableStats| match (s.data_bytes, s.index_bytes) {
            (Some(d), Some(i)) if i > 0 => Some((bytes(d + i), format!("{} data + {} indexes", bytes(d), bytes(i)))),
            (Some(d), _) => Some((bytes(d), "on disk".into())),
            _ => None,
        };
        match &self.target {
            Target::Table(t) => {
                if let Load::Ready(list) = &self.stats {
                    if let Some((_, s)) = list.iter().find(|(r, _)| r.name == t.name) {
                        if let Some(n) = s.rows {
                            let est = !matches!(self.place.engine, Engine::ClickHouse | Engine::SqlServer);
                            out.push((
                                format!("{}{}", if est { "≈ " } else { "" }, count(n)),
                                if est { "rows (estimate)".into() } else { "rows".into() },
                            ));
                        }
                        if let Some((a, b)) = size(s) {
                            out.push((a, b));
                        }
                    }
                }
            }
            // Counts live on the sub-tabs and the size in the Overview:
            // a database's page repeats none of them here. A routine's facts
            // have their own row.
            Target::Database | Target::Routine(_) => {}
        }
        out
    }

    fn subs(&self) -> Vec<(Sub, &'static str, Option<usize>)> {
        match &self.target {
            Target::Table(t) => {
                let d = match &self.detail {
                    Load::Ready(d) => Some(d),
                    _ => None,
                };
                let rel = match (&self.incoming, d) {
                    (Load::Ready(i), Some(d)) => Some(i.len() + d.foreign_keys.len()),
                    _ => None,
                };
                let mut v = vec![
                    (Sub::Columns, "Columns", d.map(|d| d.columns.len())),
                    (Sub::Indexes, "Indexes", d.map(|d| d.indexes.len())),
                    (Sub::Relations, "Relations", rel),
                    (Sub::Ddl, "DDL", None),
                ];
                if t.kind == TableKind::Table || t.kind == TableKind::View {
                    v.push((Sub::Data, "Data", None));
                }
                // CHECK constraints: a tab only on tables that have some.
                if let Some(n) = d.map(|d| d.checks.len()).filter(|n| *n > 0) {
                    v.insert(2, (Sub::Checks, "Checks", Some(n)));
                }
                if t.kind == TableKind::View {
                    v.retain(|(s, ..)| *s != Sub::Indexes);
                }
                // Triggers: a tab only on tables that have some, after Checks.
                if let Load::Ready(Some(list)) = &self.triggers {
                    if !list.is_empty() {
                        let at = v.iter().position(|(s, ..)| *s == Sub::Ddl).unwrap_or(v.len());
                        v.insert(at, (Sub::Triggers, "Triggers", Some(list.len())));
                    }
                }
                v
            }
            Target::Database => {
                let n = self.tables.iter().filter(|t| t.kind == TableKind::Table).count();
                vec![
                    (Sub::Overview, "Overview", None),
                    (Sub::Tables, "Tables", Some(n)),
                    (Sub::Views, "Views", Some(self.tables.len() - n)),
                    (Sub::Functions, "Functions", self.routine_count()),
                    (Sub::Roles, "Roles", match &self.roles {
                        Some(Load::Ready(Some(r))) => Some(r.len()),
                        _ => None,
                    }),
                ]
            }
            Target::Routine(_) => Vec::new(),
        }
    }

    fn header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (kind, name) = match &self.target {
            Target::Table(t) if t.kind == TableKind::View => ("View", t.name.clone()),
            Target::Table(t) => ("Table", t.name.clone()),
            Target::Database => ("Database", self.title()),
            Target::Routine(r) => (r.kind.label(), r.signature()),
        };
        let is_routine = matches!(self.target, Target::Routine(_));
        let mut buttons = h_flex().gap_1();
        let is_table = matches!(&self.target, Target::Table(t) if t.kind == TableKind::Table);
        if is_table && self.edit.is_none() {
            let locked = self.structure_locked();
            buttons = buttons.child(
                button("details-change")
                    .debug_selector(|| "details-change".into())
                    .ghost()
                    .small()
                    .icon(icons::edit())
                    .label("Change structure")
                    .off(locked.is_some())
                    .tooltip(locked.unwrap_or("Change columns, types, nulls, defaults: the ALTER shows first"))
                    .on_click(cx.listener(|this, _, _, cx| this.start_structure(cx))),
            );
        }
        if let Target::Table(t) = &self.target {
            let sql = self.first_rows_sql(t);
            buttons = buttons.child(
                button("details-query")
                    .debug_selector(|| "details-query".into())
                    .ghost()
                    .small()
                    .icon(icons::sql_file())
                    .label("Query it")
                    .tooltip("The first 100 rows in a new SQL tab")
                    .on_click(cx.listener(move |this, _, w, cx| this.open_sql(sql.clone(), w, cx))),
            );
        }
        if self.target == Target::Database {
            buttons = buttons.child(
                button("details-diagram")
                    .debug_selector(|| "details-diagram".into())
                    .outline()
                    .small()
                    .icon(icons::network())
                    .label("ER diagram")
                    .tooltip("The tables and how they point at each other, over the whole window")
                    .on_click(cx.listener(|this, _, w, cx| {
                        let (place, session) = (this.place.clone(), this.session.clone());
                        let _ = this.ws.update(cx, |ws, cx| ws.open_diagram(place, session, w, cx));
                    })),
            );
        }
        if let Target::Routine(_) = &self.target {
            buttons = self.routine_buttons(buttons, cx);
        }
        buttons = buttons.child(
            button("details-refresh")
                .debug_selector(|| "details-refresh".into())
                .ghost()
                .small()
                .icon(icons::reconnect())
                .label("Refresh")
                .off(self.edit.is_some())
                .tooltip(if self.edit.is_some() {
                    "Apply or discard the structure changes first"
                } else {
                    "Read it again from the server"
                })
                .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
        );
        let facts = self.facts();
        let is_db = self.target == Target::Database;
        let loading = matches!(self.target, Target::Table(_)) && matches!(self.stats, Load::Loading) && facts.is_empty();
        let comment = match &self.detail {
            Load::Ready(d) => d.comment.clone(),
            _ => None,
        };
        let subs = self.subs();
        let cur = self.sub;
        v_flex()
            .flex_shrink_0()
            .px_4()
            .pt_3()
            .gap_1p5()
            .border_b_1()
            .border_color(colors::border())
            .child(
                h_flex()
                    .gap_2()
                    .child(self.path(cx))
                    .child(div().flex_1())
                    .when(is_db, |d| {
                        let what = if self.place.version.is_empty() {
                            self.place.engine.label().to_string()
                        } else {
                            self.place.version.clone()
                        };
                        d.child(
                            div()
                                .debug_selector(|| "details-version".into())
                                .flex_shrink_0()
                                .text_size(px(ts::SMALL))
                                .text_color(colors::text_muted())
                                .child(what),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(self.icon().size(px(18.)).text_color(colors::text_soft()))
                    .child(
                        div()
                            .debug_selector(|| "details-name".into())
                            .min_w_0()
                            .truncate()
                            .text_size(px(ts::TITLE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .when(is_routine, |d| d.font_family(crate::fonts::mono()))
                            .child(name),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .px(px(5.))
                            .rounded(px(4.))
                            .border_1()
                            .border_color(colors::border())
                            .line_height(px(17.))
                            .text_size(px(ts::SMALL))
                            .text_color(colors::text_soft())
                            .child(kind),
                    )
                    .when(self.place.env != Environment::Local, |d| d.child(env_word(self.place.env)))
                    .child(div().flex_1())
                    .child(buttons),
            )
            .when(is_routine, |d| d.child(self.routine_facts(cx)))
            .when(!facts.is_empty() || loading || comment.is_some(), |d| d.child(
                h_flex()
                    .min_h(px(20.))
                    .gap_4()
                    .text_size(px(ts::SMALL))
                    .text_color(colors::text_muted())
                    .when(loading, |d| d.child("Reading statistics…"))
                    .children(facts.into_iter().map(|(a, b)| {
                        h_flex()
                            .gap_1()
                            .flex_shrink_0()
                            .child(div().text_color(colors::text()).font_weight(FontWeight::MEDIUM).child(a))
                            .child(b)
                    }))
                    .when_some(comment, |d, c| d.child(div().min_w_0().truncate().child(c))),
            ))
            .child(
                h_flex()
                    .mt_1()
                    .ml(px(-8.))
                    .gap_0p5()
                    .children(subs.into_iter().map(|(s, label, n)| {
                        let on = s == cur;
                        h_flex()
                            .id(label)
                            .debug_selector(move || format!("details-sub-{label}"))
                            .h(px(34.))
                            .px_2()
                            .gap_1p5()
                            .cursor_pointer()
                            .text_color(if on { colors::text() } else { colors::text_soft() })
                            .when(on, |d| d.font_weight(FontWeight::SEMIBOLD))
                            .hover(|d| d.text_color(colors::text()))
                            .relative()
                            .child(label)
                            .when_some(n, |d, n| {
                                d.child(
                                    div()
                                        .text_size(px(ts::SMALL))
                                        .font_weight(FontWeight(crate::fonts::UI_WEIGHT))
                                        .text_color(colors::text_muted())
                                        .child(n.to_string()),
                                )
                            })
                            .when(on, |d| {
                                d.child(
                                    div()
                                        .absolute()
                                        .left(px(6.))
                                        .right(px(6.))
                                        .bottom(px(-1.))
                                        .h(px(2.))
                                        .rounded(px(2.))
                                        .bg(colors::text()),
                                )
                            })
                            .on_click(cx.listener(move |this, _, _, cx| this.show(s, cx)))
                    })),
            )
    }

    fn body(&self, cx: &mut Context<Self>) -> AnyElement {
        if let Target::Table(t) = &self.target {
            let t = t.clone();
            let detail = match &self.detail {
                Load::Loading => return skeleton(),
                Load::Failed(e) => return self.failed(e, cx),
                Load::Ready(d) => d,
            };
            return match self.sub {
                Sub::Columns if self.edit.is_some() => self.edit_columns(detail, cx),
                Sub::Columns => self.columns(&t, detail, cx),
                Sub::Indexes => indexes(detail),
                Sub::Checks => checks(detail),
                Sub::Relations => self.relations(&t, detail, cx),
                Sub::Ddl => self.ddl_view(cx),
                Sub::Data => self.data_view(&t, cx),
                Sub::Triggers => self.triggers_view(&t, cx),
                _ => skeleton(),
            };
        }
        if let Target::Routine(r) = &self.target {
            return self.source_view(&r.clone(), cx);
        }
        match self.sub {
            Sub::Views => self.object_list(TableKind::View, cx),
            Sub::Tables => self.table_list(None, cx),
            Sub::Functions => self.functions(cx),
            Sub::Roles => self.roles_view(cx),
            _ => self.overview(cx),
        }
    }

    fn failed(&self, e: &str, cx: &mut Context<Self>) -> AnyElement {
        let gone = e.contains("not found") || e.contains("does not exist") || e.contains("doesn't exist");
        let text = match (&self.target, gone) {
            (Target::Table(t), true) => format!("{} is not there any more.", t.name),
            _ => format!("Could not read it: {e}"),
        };
        empty_state(icons::warning(), text, None)
            .child(
                button("details-retry")
                    .small()
                    .outline()
                    .label("Refresh")
                    .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
            )
            .into_any_element()
    }

    fn columns(&self, t: &TableRef, d: &TableDetail, cx: &mut Context<Self>) -> AnyElement {
        let head = header_row(&COLUMN_WIDTHS);
        let mut rows = v_flex().debug_selector(|| "details-columns".into());
        for (i, c) in d.columns.iter().enumerate() {
            let fk = d.foreign_keys.iter().find(|k| k.columns.iter().any(|x| x == &c.name));
            let key: AnyElement = if c.primary_key {
                h_flex()
                    .gap_1()
                    .text_color(colors::warn())
                    .child(icons::key().size(px(13.)))
                    .child("Primary")
                    .into_any_element()
            } else if let Some(k) = fk {
                let to = TableRef {
                    schema: k.ref_schema.clone().or_else(|| t.schema.clone()),
                    name: k.ref_table.clone(),
                    kind: TableKind::Table,
                };
                let ix = k.columns.iter().position(|x| x == &c.name).unwrap_or(0);
                let label = match k.ref_columns.get(ix).filter(|s| !s.is_empty()) {
                    Some(rc) => format!("{}.{rc}", k.ref_table),
                    None => k.ref_table.clone(),
                };
                h_flex()
                    .id(("fk", i))
                    .gap_1()
                    .min_w_0()
                    .text_color(colors::focus())
                    .cursor_pointer()
                    .hover(|s| s.underline())
                    .child(icons::link().size(px(13.)))
                    .child(div().truncate().child(label))
                    .on_click(cx.listener(move |this, _, _, cx| this.go(Target::Table(to.clone()), cx)))
                    .into_any_element()
            } else {
                div().into_any_element()
            };
            let null: AnyElement = if c.nullable {
                h_flex()
                    .gap_1()
                    .text_color(colors::ok_text())
                    .child(icons::ok_check().size(px(13.)))
                    .child("Null")
                    .into_any_element()
            } else {
                div().text_color(colors::text_muted()).child("Not null").into_any_element()
            };
            rows = rows.child(
                data_row()
                    .child(cell(40.).text_color(colors::text_muted()).child((i + 1).to_string()))
                    .child(cell(0.24).font_family(crate::fonts::mono()).child(cut(("col-name", i), c.name.clone())))
                    .child(cell(0.18).font_family(crate::fonts::mono()).child(cut(("col-type", i), c.data_type.clone())))
                    .child(cell(92.).child(null))
                    .child(
                        cell(0.2)
                            .font_family(crate::fonts::mono())
                            .when(c.default.is_none(), |d| d.text_color(colors::text_muted()))
                            .child(cut(("col-default", i), c.default.clone().unwrap_or_else(|| "—".into()))),
                    )
                    .child(cell(0.14).child(key))
                    .child(cell(0.2).text_color(colors::text_soft()).child(cut(("col-comment", i), c.comment.clone().unwrap_or_default())))
                    .child(cell(44.)),
            );
        }
        table_frame(head, rows)
    }

    fn relations(&self, t: &TableRef, d: &TableDetail, cx: &mut Context<Self>) -> AnyElement {
        if self.place.engine == Engine::ClickHouse {
            return empty_state(
                icons::info(),
                "ClickHouse has no foreign keys.".into(),
                Some("Its tables are joined by convention only."),
            )
            .into_any_element();
        }
        let out_rows: Vec<(TableRef, Vec<String>, TableRef, Vec<String>, String)> = d
            .foreign_keys
            .iter()
            .map(|k| {
                let to = TableRef {
                    schema: k.ref_schema.clone().or_else(|| t.schema.clone()),
                    name: k.ref_table.clone(),
                    kind: TableKind::Table,
                };
                (t.clone(), k.columns.clone(), to, k.ref_columns.clone(), k.name.clone())
            })
            .collect();
        let in_rows: Vec<(TableRef, Vec<String>, TableRef, Vec<String>, String)> = match &self.incoming {
            Load::Ready(list) => list
                .iter()
                .map(|i| (i.table.clone(), i.key.columns.clone(), t.clone(), i.key.ref_columns.clone(), i.key.name.clone()))
                .collect(),
            _ => Vec::new(),
        };
        let mut list = v_flex().debug_selector(|| "details-relations".into()).px_4().py_3().gap_2();
        let group = |icon: Icon, text: String| {
            h_flex()
                .gap_1p5()
                .mt_1()
                .text_size(px(ts::SMALL))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors::text_soft())
                .child(icon.size(px(13.)))
                .child(text)
        };
        let mut n = 0usize;
        for (title, rows, outgoing) in [
            (format!("{} points at", t.name), out_rows, true),
            (format!("Points at {}", t.name), in_rows, false),
        ] {
            list = list.child(group(
                if outgoing { icons::arrow_right() } else { icons::arrow_left() },
                title,
            ));
            if rows.is_empty() {
                let none = match (outgoing, &self.incoming) {
                    (false, Load::Loading) => "Reading…".to_string(),
                    (false, Load::Failed(e)) => format!("Could not read: {e}"),
                    (true, _) => format!("{} points at no other table.", t.name),
                    (false, _) => format!("No table points at {}.", t.name),
                };
                list = list.child(div().pl_5().text_size(px(ts::SMALL)).text_color(colors::text_muted()).child(none));
                continue;
            }
            for (from, cols, to, to_cols, key) in rows {
                n += 1;
                let other = if outgoing { to.clone() } else { from.clone() };
                let join = if outgoing {
                    self.join_sql(&from, &cols, &to, &to_cols)
                } else {
                    self.join_sql(&to, &to_cols, &from, &cols)
                };
                let side = |tbl: &TableRef, cols: &[String], link: bool, id: (&'static str, usize)| {
                    let name = tbl.name.clone();
                    let target = Target::Table(tbl.clone());
                    let cols = if cols.iter().all(|c| c.is_empty()) {
                        "primary key".to_string()
                    } else {
                        cols.join(", ")
                    };
                    h_flex()
                        .min_w_0()
                        .font_family(crate::fonts::mono())
                        .text_size(px(ts::SMALL))
                        .child(
                            div()
                                .id(id)
                                .when(link, |d| {
                                    d.text_color(colors::focus())
                                        .cursor_pointer()
                                        .hover(|s| s.underline())
                                        .on_click(cx.listener(move |this, _, _, cx| this.go(target.clone(), cx)))
                                })
                                .child(name),
                        )
                        .child(div().text_color(colors::text_muted()).child(format!(" ({cols})")))
                };
                let label = format!("join {}", other.name);
                list = list.child(
                    h_flex()
                        .id(("rel", n))
                        .debug_selector(move || format!("details-rel-{label}"))
                        .h(px(40.))
                        .px_3()
                        .gap_2()
                        .rounded(px(7.))
                        .border_1()
                        .border_color(colors::border())
                        .hover(|s| s.bg(colors::bg_panel()))
                        .child(side(&from, &cols, !outgoing, ("rel-from", n)))
                        .child(icons::arrow_right().size(px(14.)).text_color(colors::text_muted()))
                        .child(side(&to, &to_cols, outgoing, ("rel-to", n)))
                        // SQLite's keys have no names of their own.
                        .when(self.place.engine != Engine::Sqlite, |d| {
                            d.child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(5.))
                                    .rounded(px(4.))
                                    .border_1()
                                    .border_color(colors::border())
                                    .line_height(px(17.))
                                    .text_size(px(ts::SMALL))
                                    .text_color(colors::text_muted())
                                    .child(key),
                            )
                        })
                        .child(div().flex_1())
                        .child(
                            button(("copy-join", n))
                                .debug_selector(move || format!("copy-join-{n}"))
                                .ghost()
                                .xsmall()
                                .icon(icons::copy())
                                .label("Copy join")
                                .tooltip(join.clone())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.copy(join.clone(), "the join", cx)
                                })),
                        ),
                );
            }
        }
        list = list.child(
            div()
                .mt_1()
                .text_size(px(ts::SMALL))
                .text_color(colors::text_muted())
                .child("A table name opens its details here; Back returns."),
        );
        div().id("rel-scroll").size_full().overflow_y_scrollbar().child(list).into_any_element()
    }

    fn ddl_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let text = match &self.ddl {
            None | Some(Load::Loading) => return skeleton(),
            Some(Load::Failed(e)) => {
                return empty_state(icons::warning(), format!("Could not read the DDL: {e}"), None).into_any_element()
            }
            Some(Load::Ready(t)) => t.clone(),
        };
        let note = match self.place.engine {
            Engine::Postgres => "Built from pg_catalog · no owners or grants",
            Engine::SqlServer => "Built from sys.* · no owners or grants",
            _ => "The server's own text",
        };
        let (copy_text, open_text) = (text.clone(), format!("{text}\n"));
        v_flex()
            .size_full()
            .child(
                toolbar()
                    .child(small_text(note))
                    .child(div().flex_1())
                    .child(
                        button("ddl-copy")
                            .debug_selector(|| "ddl-copy".into())
                            .ghost()
                            .small()
                            .icon(icons::copy())
                            .label("Copy")
                            .on_click(cx.listener(move |this, _, _, cx| this.copy(copy_text.clone(), "the DDL", cx))),
                    )
                    .child(
                        button("ddl-open")
                            .debug_selector(|| "ddl-open".into())
                            .ghost()
                            .small()
                            .icon(icons::sql_file())
                            .label("Open in SQL tab")
                            .on_click(cx.listener(move |this, _, w, cx| this.open_sql(open_text.clone(), w, cx))),
                    ),
            )
            .child(
                div()
                    .id("ddl-scroll")
                    .debug_selector(|| "details-ddl".into())
                    .flex_1()
                    .min_h_0()
                    .overflow_scrollbar()
                    .py_3()
                    .font_family(crate::fonts::mono())
                    .text_size(px(ts::MONO))
                    .children(text.lines().enumerate().map(|(i, l)| {
                        h_flex()
                            .h(px(20.))
                            .child(
                                div()
                                    .w(px(44.))
                                    .pr(px(14.))
                                    .flex_shrink_0()
                                    .text_right()
                                    .text_color(colors::text_muted())
                                    .child((i + 1).to_string()),
                            )
                            .child(div().whitespace_nowrap().child(l.to_string()))
                    })),
            )
            .into_any_element()
    }

    fn data_view(&self, t: &TableRef, cx: &mut Context<Self>) -> AnyElement {
        let (cols, rows) = match &self.data {
            None | Some(Load::Loading) => return skeleton(),
            Some(Load::Failed(e)) => {
                return empty_state(icons::warning(), format!("Could not read the rows: {e}"), None).into_any_element()
            }
            Some(Load::Ready(d)) => d,
        };
        let sql = self.first_rows_sql(t);
        let w = 180.;
        let head = h_flex()
            .h(px(30.))
            .bg(colors::bg_panel())
            .border_b_1()
            .border_color(colors::border())
            .children(cols.iter().map(|c| {
                div()
                    .w(px(w))
                    .flex_shrink_0()
                    .px_3()
                    .truncate()
                    .text_size(px(ts::SMALL))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(colors::text_soft())
                    .child(c.name.clone())
            }));
        let body = v_flex()
            .when(rows.is_empty(), |d| {
                d.child(
                    div()
                        .debug_selector(|| "data-empty".into())
                        .px_3()
                        .py_3()
                        .child(small_text("This table has no rows yet.")),
                )
            })
            .children(rows.iter().map(|r| {
            h_flex()
                .h(px(30.))
                .border_b_1()
                .border_color(colors::border())
                .children(r.iter().map(|v| {
                    let null = v.is_null();
                    div()
                        .w(px(w))
                        .flex_shrink_0()
                        .px_3()
                        .truncate()
                        .font_family(crate::fonts::mono())
                        .text_size(px(ts::MONO))
                        .when(null, |d| d.italic().text_color(colors::text_muted()))
                        .child(if null { "NULL".to_string() } else { v.to_string().replace('\n', " ") })
                }))
        }));
        v_flex()
            .size_full()
            .child(
                toolbar()
                    .child(small_text(format!(
                        "{} · read-only here",
                        if rows.len() >= 100 { "First 100 rows".to_string() } else { plural(rows.len(), "row") }
                    )))
                    .child(div().flex_1())
                    .child(
                        button("data-open")
                            .debug_selector(|| "data-open".into())
                            .ghost()
                            .small()
                            .icon(icons::sql_file())
                            .label("Open in SQL tab to edit")
                            .on_click(cx.listener(move |this, _, w, cx| this.open_sql(sql.clone(), w, cx))),
                    ),
            )
            .child(
                div()
                    .id("data-scroll")
                    .debug_selector(|| "details-data".into())
                    .flex_1()
                    .min_h_0()
                    .overflow_scrollbar()
                    .child(v_flex().min_w(px(w * cols.len() as f32)).child(head).child(body)),
            )
            .into_any_element()
    }

    fn overview(&self, cx: &mut Context<Self>) -> AnyElement {
        let card = |v: String, t: String| {
            v_flex()
                .flex_1()
                .min_w_0()
                .px_3()
                .py_2p5()
                .gap_0p5()
                .rounded(px(8.))
                .border_1()
                .border_color(colors::border())
                .child(div().text_size(px(ts::TITLE)).font_weight(FontWeight::SEMIBOLD).child(v))
                .child(small_text(t))
        };
        let n = self.tables.iter().filter(|t| t.kind == TableKind::Table).count();
        let (rows, size) = match &self.stats {
            Load::Ready(list) => (
                list.iter().filter_map(|(_, s)| s.rows).sum::<u64>(),
                list.iter().map(|(_, s)| s.data_bytes.unwrap_or(0) + s.index_bytes.unwrap_or(0)).sum::<u64>(),
            ),
            _ => (0, 0),
        };
        let has_stats = matches!(&self.stats, Load::Ready(l) if !l.is_empty());
        // Row counts come from the planner's statistics: none until the
        // tables are analysed. Then say nothing, not "0 rows".
        let rows_known = matches!(&self.stats, Load::Ready(l) if l.iter().any(|(_, s)| s.rows.is_some()));
        // The sub-tabs already count tables and views: the cards say what
        // nothing else on the page does.
        let _ = n;
        let schemas = self
            .tables
            .iter()
            .filter_map(|t| t.schema.as_deref())
            .collect::<std::collections::HashSet<_>>()
            .len();
        let est = !matches!(self.place.engine, Engine::ClickHouse | Engine::SqlServer);
        let cards: Vec<(String, String)> = [
            (has_stats && size > 0).then(|| (bytes(size), "Data and indexes on disk".to_string())),
            rows_known.then(|| {
                (
                    format!("{}{}", if est { "≈ " } else { "" }, count(rows)),
                    if est { "Rows in all tables (estimate)".into() } else { "Rows in all tables".into() },
                )
            }),
            (schemas > 1).then(|| (schemas.to_string(), "Schemas".to_string())),
        ]
        .into_iter()
        .flatten()
        .collect();
        v_flex()
            .id("overview")
            .size_full()
            .overflow_y_scrollbar()
            .when(cards.is_empty(), |d| d.pt_3())
            .when(!cards.is_empty(), |d| {
                d.child(
                    h_flex()
                        .debug_selector(|| "overview-cards".into())
                        .gap_2p5()
                        .px_4()
                        .py_3()
                        .children(cards.into_iter().map(|(v, t)| card(v, t))),
                )
            })
            .child(
                div()
                    .px_4()
                    .pb_2()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(if has_stats { "Biggest tables" } else { "Tables" }),
            )
            .child(self.table_list(Some(10), cx))
            .into_any_element()
    }

    /// Every table with rows and size; the header sorts.
    fn table_list(&self, limit: Option<usize>, cx: &mut Context<Self>) -> AnyElement {
        if self.tables.iter().all(|t| t.kind != TableKind::Table) {
            return empty_state(icons::table(), "No tables here yet.".into(), None).into_any_element();
        }
        // Sizes by (schema, name), with name alone for engines that give
        // no schema on one side: one lookup per table, not a scan.
        let mut by_full: std::collections::HashMap<(Option<&str>, &str), &TableStats> =
            std::collections::HashMap::new();
        let mut by_name: std::collections::HashMap<&str, &TableStats> = std::collections::HashMap::new();
        if let Load::Ready(l) = &self.stats {
            for (r, st) in l {
                by_full.entry((r.schema.as_deref(), r.name.as_str())).or_insert(st);
                by_name.entry(r.name.as_str()).or_insert(st);
            }
        }
        let mut list: Vec<(TableRef, Option<TableStats>)> = self
            .tables
            .iter()
            .filter(|t| t.kind == TableKind::Table)
            .map(|t| {
                let s = by_full
                    .get(&(t.schema.as_deref(), t.name.as_str()))
                    .or_else(|| by_full.get(&(None, t.name.as_str())))
                    .or_else(|| t.schema.is_none().then(|| by_name.get(t.name.as_str())).flatten())
                    .map(|s| (*s).clone());
                (t.clone(), s)
            })
            .collect();
        let total = |s: &Option<TableStats>| s.as_ref().map_or(0, |s| s.data_bytes.unwrap_or(0) + s.index_bytes.unwrap_or(0));
        let (col, desc) = if limit.is_some() { (2, true) } else { self.sort };
        match col {
            0 => list.sort_by_cached_key(|(t, _)| t.name.to_lowercase()),
            1 => list.sort_by_key(|(_, s)| s.as_ref().and_then(|s| s.rows)),
            _ => list.sort_by_key(|(_, s)| total(s)),
        }
        if desc {
            list.reverse();
        }
        if let Some(n) = limit {
            list.truncate(n);
        }
        let max = list.iter().map(|(_, s)| total(s)).max().unwrap_or(0).max(1);
        let sorter = |label: &'static str, c: u8, w: f32, right: bool, cx: &mut Context<Self>| {
            let on = limit.is_none() && self.sort.0 == c;
            let arrow = if on { if self.sort.1 { " ↓" } else { " ↑" } } else { "" };
            cell(w)
                .id(label)
                .when(right, |d| d.justify_end())
                .when(limit.is_none(), |d| {
                    d.cursor_pointer().hover(|s| s.text_color(colors::text())).on_click(cx.listener(move |this, _, _, cx| {
                        this.sort = if this.sort.0 == c { (c, !this.sort.1) } else { (c, c != 0) };
                        // A new order starts at its top.
                        this.tables_scroll.scroll_to_item(0, ScrollStrategy::Top);
                        cx.notify();
                    }))
                })
                .child(format!("{label}{arrow}"))
        };
        let head = h_flex()
            .pl_1()
            .h(px(30.))
            .flex_shrink_0()
            .bg(colors::bg_panel())
            .border_b_1()
            .border_color(colors::border())
            .text_size(px(ts::SMALL))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(colors::text_soft())
            .child(sorter("Table", 0, 0.4, false, cx))
            .child(sorter("Rows", 1, 0.15, true, cx))
            .child(sorter("Size", 2, 0.15, true, cx))
            .child(cell(0.3));
        // Several schemas can hold a table of the same name: then each name
        // carries its schema, so three "tickets" rows are told apart.
        let many_schemas = {
            let mut first: Option<&str> = None;
            self.tables.iter().filter_map(|t| t.schema.as_deref()).any(|s| match first {
                None => {
                    first = Some(s);
                    false
                }
                Some(f) => f != s,
            })
        };
        let note = match &self.stats {
            Load::Ready(l) if l.is_empty() => Some(format!("{} keeps no sizes per table.", self.place.engine.label())),
            Load::Failed(e) => Some(format!("Sizes not shown: {e}")),
            _ => None,
        };
        if limit.is_none() {
            // The whole list: a virtual list with a visible bar.
            let rows = std::rc::Rc::new(list);
            let n = rows.len();
            let body = uniform_list(
                "details-tables-list",
                n,
                cx.processor(move |this: &mut Self, range: std::ops::Range<usize>, _, cx| {
                    range
                        .map(|i| {
                            let (t, s) = &rows[i];
                            this.table_row(i, t, s, max, many_schemas, cx)
                        })
                        .collect::<Vec<_>>()
                }),
            )
            .track_scroll(&self.tables_scroll)
            .size_full();
            return v_flex()
                .id("tables-list")
                .size_full()
                .child(head)
                .child(
                    div()
                        .debug_selector(|| "details-tables".into())
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .child(body)
                        .child(gpui_kit::component::scroll::Scrollbar::vertical(&self.tables_scroll)),
                )
                .when_some(note, |d, n| d.child(div().flex_shrink_0().px_4().py_2().child(small_text(n))))
                .into_any_element();
        }
        // The overview's top ten scroll with the page.
        let mut rows = v_flex().debug_selector(|| "details-tables".into());
        for (i, (t, s)) in list.iter().enumerate() {
            rows = rows.child(self.table_row(i, t, s, max, many_schemas, cx));
        }
        v_flex()
            .id("tables-list")
            .child(head)
            .child(rows)
            .when_some(note, |d, n| d.child(div().px_4().py_2().child(small_text(n))))
            .into_any_element()
    }

    /// One row of the Tables list: name (a link), rows, size and its bar.
    fn table_row(
        &self,
        i: usize,
        t: &TableRef,
        s: &Option<TableStats>,
        max: u64,
        many_schemas: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = t.name.clone();
        let target = Target::Table(t.clone());
        let size = s.as_ref().map_or(0, |s| s.data_bytes.unwrap_or(0) + s.index_bytes.unwrap_or(0));
        // Full width: inside the virtual list a row does not stretch itself.
        data_row()
            .w_full()
            .child(
                cell(0.4).child(
                    div()
                        .id(("tbl", i))
                        .debug_selector(move || format!("details-table-{name}"))
                        .truncate()
                        .font_family(crate::fonts::mono())
                        .text_color(colors::focus())
                        .cursor_pointer()
                        .hover(|s| s.underline())
                        .on_click(cx.listener(move |this, _, _, cx| this.go(target.clone(), cx)))
                        .child(match t.schema.as_deref().filter(|_| many_schemas) {
                            Some(sc) => format!("{sc}.{}", t.name),
                            None => t.name.clone(),
                        }),
                ),
            )
            .child(cell(0.15).justify_end().child(s.as_ref().and_then(|s| s.rows).map(count).unwrap_or_else(|| "—".into())))
            .child(cell(0.15).justify_end().child(if size > 0 { bytes(size) } else { "—".into() }))
            .child(
                cell(0.3).when(size > 0, |d| d.child(
                    div()
                        .w(px(140.))
                        .h(px(6.))
                        .rounded(px(3.))
                        .bg(colors::bg_selected())
                        .child(
                            div()
                                .h_full()
                                .rounded(px(3.))
                                .bg(colors::text_muted())
                                .w(px(140. * size as f32 / max as f32)),
                        ),
                )),
            )
            .into_any_element()
    }

    fn object_list(&self, kind: TableKind, cx: &mut Context<Self>) -> AnyElement {
        let list: Vec<TableRef> = self.tables.iter().filter(|t| t.kind == kind).cloned().collect();
        if list.is_empty() {
            return empty_state(icons::view(), "No views here.".into(), None).into_any_element();
        }
        let mut rows = v_flex();
        for (i, t) in list.into_iter().enumerate() {
            let target = Target::Table(t.clone());
            rows = rows.child(
                data_row()
                    .child(
                        cell(0.5).child(
                            div()
                                .id(("view", i))
                                .truncate()
                                .font_family(crate::fonts::mono())
                                .text_color(colors::focus())
                                .cursor_pointer()
                                .hover(|s| s.underline())
                                .on_click(cx.listener(move |this, _, _, cx| this.go(target.clone(), cx)))
                                .child(t.name.clone()),
                        ),
                    )
                    .child(cell(0.5).text_color(colors::text_muted()).child(t.schema.clone().unwrap_or_default())),
            );
        }
        v_flex()
            .id("views-scroll")
            .size_full()
            .overflow_y_scrollbar()
            .child(header_row(&[("View", 0.5), ("Schema", 0.5)]))
            .child(rows)
            .into_any_element()
    }
}

impl Render for DetailsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.sub == Sub::Functions {
            self.ensure_filter(window, cx);
        }
        let body = self.body(cx);
        v_flex()
            .id("details-tab")
            .debug_selector(|| "details-tab".into())
            .key_context("DetailsTab")
            .track_focus(&self.focus)
            .size_full()
            .min_w_0()
            .bg(colors::bg_base())
            .text_size(px(ts::BODY))
            .child(self.header(cx))
            .child(div().flex_1().min_h_0().child(body))
            .children(self.alter_error_bar(cx))
            .children(self.footer(cx))
    }
}

// ---- small pieces -------------------------------------------------------

/// The sub-tab a page opens on.
fn first_sub(t: &Target) -> Sub {
    match t {
        Target::Table(_) => Sub::Columns,
        Target::Database => Sub::Overview,
        Target::Routine(_) => Sub::Source,
    }
}

/// A cell `w` wide: below 1 a share of the row, else pixels.
fn cell(w: f32) -> Div {
    let d = h_flex().h_full().px_3().min_w_0().overflow_hidden();
    if w <= 1. {
        d.flex_1().flex_basis(relative(w))
    } else {
        d.w(px(w)).flex_shrink_0()
    }
}

/// The Columns table, read-only and while its structure changes: the last
/// column holds the drop button then, so both have it.
const COLUMN_WIDTHS: [(&str, f32); 8] = [
    ("#", 40.),
    ("Name", 0.24),
    ("Type", 0.18),
    ("Null", 92.),
    ("Default", 0.2),
    ("Key", 0.14),
    ("Comment", 0.2),
    ("", 44.),
];

/// Text cut with … when the cell is too narrow, whole in a tooltip.
fn cut(id: (&'static str, usize), text: String) -> Stateful<Div> {
    let tip = text.clone();
    div()
        .id(id)
        .min_w_0()
        .truncate()
        .when(text.chars().count() > 18, |d| {
            d.tooltip(move |w, cx| crate::menu_state::Tip::new(tip.clone()).build(w, cx))
        })
        .child(text)
}

fn header_row(cols: &[(&'static str, f32)]) -> Div {
    h_flex()
        .pl_1()
        .h(px(30.))
        .flex_shrink_0()
        .bg(colors::bg_panel())
        .border_b_1()
        .border_color(colors::border())
        .text_size(px(ts::SMALL))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(colors::text_soft())
        .children(cols.iter().map(|(l, w)| cell(*w).child(*l)))
}

/// A table row with no hover: for rows whose background says something
/// (new, dropped) that hover must not hide. GPUI allows one hover style.
fn row_base() -> Div {
    h_flex()
        .pl_1()
        .h(px(32.))
        .flex_shrink_0()
        .border_b_1()
        .border_color(colors::border())
}

fn data_row() -> Div {
    row_base().hover(|s| s.bg(colors::bg_panel()))
}

fn table_frame(head: Div, rows: Div) -> AnyElement {
    v_flex()
        .id("table-frame")
        .size_full()
        .overflow_y_scrollbar()
        .child(head)
        .child(rows)
        .into_any_element()
}

fn toolbar() -> Div {
    h_flex()
        .h(px(40.))
        .flex_shrink_0()
        .px_3()
        .gap_1()
        .border_b_1()
        .border_color(colors::border())
}

fn indexes(d: &TableDetail) -> AnyElement {
    if d.indexes.is_empty() {
        return empty_state(icons::index(), "No indexes on this table.".into(), None).into_any_element();
    }
    let mut rows = v_flex().debug_selector(|| "details-indexes".into());
    for i in &d.indexes {
        let kind: AnyElement = if i.primary {
            h_flex().gap_1().text_color(colors::warn()).child(icons::key().size(px(13.))).child("Primary").into_any_element()
        } else if i.unique {
            div().child("Unique").into_any_element()
        } else {
            div().text_color(colors::text_muted()).child("Index").into_any_element()
        };
        rows = rows.child(
            data_row()
                .child(cell(0.35).font_family(crate::fonts::mono()).child(i.name.clone()))
                .child(cell(0.45).font_family(crate::fonts::mono()).child(i.columns.join(", ")))
                .child(cell(0.2).child(kind)),
        );
    }
    table_frame(header_row(&[("Name", 0.35), ("Columns", 0.45), ("Kind", 0.2)]), rows)
}

/// CHECK constraints: name, then the condition as the server prints it.
fn checks(d: &TableDetail) -> AnyElement {
    let mut rows = v_flex().debug_selector(|| "details-checks".into());
    for k in &d.checks {
        rows = rows.child(
            data_row()
                .debug_selector({
                    let s = format!("dchk-{}", k.name);
                    move || s.clone()
                })
                .child(cell(0.35).font_family(crate::fonts::mono()).child(k.name.clone()))
                .child(cell(0.65).font_family(crate::fonts::mono()).text_color(colors::text_soft()).child(k.expr.clone())),
        );
    }
    table_frame(header_row(&[("Name", 0.35), ("Condition", 0.65)]), rows)
}

fn empty_state(icon: Icon, text: String, more: Option<&'static str>) -> Div {
    v_flex()
        .size_full()
        .items_center()
        .pt(px(56.))
        .gap_2()
        .text_color(colors::text_soft())
        .child(icon.size(px(22.)))
        .child(div().text_color(colors::text()).font_weight(FontWeight::MEDIUM).child(text))
        .when_some(more, |d, m| d.child(small_text(m)))
}

fn skeleton() -> AnyElement {
    v_flex()
        .debug_selector(|| "details-loading".into())
        .px_4()
        .py_3()
        .gap_3()
        .children([360., 280., 420., 300., 380., 240.].into_iter().map(|w| {
            div().h(px(12.)).w(px(w)).rounded(px(4.)).bg(colors::bg_selected())
        }))
        .into_any_element()
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

/// 1234567 → "1.2 M".
pub(crate) fn count(n: u64) -> String {
    match n {
        0..=9_999 => n.to_string(),
        10_000..=999_999 => format!("{:.0} k", n as f64 / 1e3),
        1_000_000..=999_999_999 => format!("{:.1} M", n as f64 / 1e6),
        _ => format!("{:.1} B", n as f64 / 1e9),
    }
}

/// 192937984 → "184 MB".
pub(crate) fn bytes(n: u64) -> String {
    let n = n as f64;
    let k = 1024.;
    if n < k {
        format!("{n} B")
    } else if n < k * k {
        format!("{:.0} KB", n / k)
    } else if n < k * k * k {
        format!("{:.0} MB", n / k / k)
    } else {
        format!("{:.1} GB", n / k / k / k)
    }
}

#[cfg(test)]
mod tests {
    use super::{bytes, count};

    #[test]
    fn numbers_read_short() {
        assert_eq!(count(812), "812");
        assert_eq!(count(86_000), "86 k");
        assert_eq!(count(1_234_567), "1.2 M");
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(192_937_984), "184 MB");
        assert_eq!(bytes(2_469_606_195), "2.3 GB");
    }
}

impl Workspace {
    /// The ER diagram of `place`'s database, over the whole window.
    pub(crate) fn open_diagram(&mut self, place: Place, session: SharedSession, window: &mut Window, cx: &mut Context<Self>) {
        let key = (place.connection, place.database.clone().unwrap_or_default());
        let moves = self.diagram_moves.entry(key).or_default().clone();
        let ws = cx.entity().downgrade();
        let can_move = self.diagram_can_move.clone();
        let view = cx.new(|cx| super::diagram_view::DiagramView::new(place, session, moves, can_move, ws, window, cx));
        window.focus(&view.focus_handle(cx), cx);
        self.diagram = Some(view);
        cx.notify();
    }

    pub(crate) fn close_diagram(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.diagram.take().is_some() {
            let at = self.active_tab;
            self.activate_tab(at, window, cx);
            cx.notify();
        }
    }

    /// Opens `target` of the front SQL tab's database in a Details tab, or
    /// goes to the one already open for it.
    pub(crate) fn open_details(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        let ConnState::Connected { session, .. } = &self.doc.conn else {
            self.note("Connect first: details are read from the server.", window, cx);
            return;
        };
        let session = session.clone();
        let Some(config) = self.active_config().cloned() else { return };
        let existing = self.tabs.iter().position(|t| {
            matches!(t, MainTab::Details(v)
                if v.read(cx).place.connection == config.id && v.read(cx).target == target)
        });
        if let Some(ix) = existing {
            self.activate_tab(ix, window, cx);
            return;
        }
        let place = Place {
            connection: config.id,
            conn_name: config.name.clone(),
            env: config.environment,
            engine: config.engine,
            // PostgreSQL's namespaces are schemas inside the database it
            // connected to; MySQL's are the databases themselves.
            database: self
                .doc
                .namespaces
                .as_ref()
                .filter(|n| n.kind == olv_drivers::NamespaceKind::Database)
                .and_then(|n| n.current.clone())
                .or_else(|| config.database.clone())
                .filter(|_| config.engine != Engine::Sqlite),
            read_only: config.is_read_only(),
            version: match &self.doc.conn {
                ConnState::Connected { version, .. } => version.clone(),
                _ => String::new(),
            },
            me: match &self.doc.conn {
                ConnState::Connected { role, .. } => role.as_ref().map(|r| r.name.clone()),
                _ => None,
            },
        };
        let tables = self.doc.tables.clone();
        let ws = cx.entity().downgrade();
        let view = cx.new(|cx| DetailsView::new(place, target, session, tables, ws, cx));
        let at = (self.active_tab + 1).min(self.tabs.len());
        self.tabs.insert(at, MainTab::Details(view));
        self.activate_tab(at, window, cx);
    }

    /// Whether a SQL tab on `session` has a transaction open: an ALTER from
    /// Details must not run inside the user's own transaction.
    pub(crate) fn session_in_transaction(&self, session: &SharedSession) -> bool {
        std::iter::once(&self.doc).chain(self.parked.iter()).any(|d| {
            d.tx_open
                && matches!(&d.conn, ConnState::Connected { session: s, .. } if std::sync::Arc::ptr_eq(s, session))
        })
    }

    /// After an ALTER: the tree and completion read the tables again when
    /// the front SQL tab is on the same session.
    pub(crate) fn refresh_tree_after_alter(&mut self, session: &SharedSession, window: &mut Window, cx: &mut Context<Self>) {
        let same = matches!(&self.doc.conn, ConnState::Connected { session: s, .. } if std::sync::Arc::ptr_eq(s, session));
        if same {
            self.refresh_tables(window, cx);
        }
    }

    /// Ctrl+I: the Details tab of the table picked in the tree.
    pub(crate) fn details_of_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = self.doc.selected_table.as_ref().and_then(|key| {
            self.doc.tables.iter().find(|t| &crate::workspace::table_key(t) == key).cloned()
        });
        match picked {
            Some(t) => self.open_details(Target::Table(t), window, cx),
            None => {
                let m = crate::workspace::mod_key();
                self.note(format!("Pick a table in the tree first, then {m}+I opens its details."), window, cx)
            }
        }
    }

    /// "Database details" on a connection.
    pub(crate) fn open_database_details(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        self.open_details_on(id, Target::Database, window, cx);
    }

    /// Details of `target` on connection `id`, whichever tab is in front:
    /// read through a SQL tab connected to it. With none, a new SQL tab
    /// connects and the details open once it has.
    pub(crate) fn open_details_on(&mut self, id: Uuid, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        let on_front = self.doc.active == Some(id) && matches!(self.doc.conn, ConnState::Connected { .. });
        if !on_front {
            let other = self.tabs.iter().position(|t| {
                matches!(t, MainTab::Query(d) if self.doc_ref(*d).is_some_and(|d|
                    d.active == Some(id) && matches!(d.conn, ConnState::Connected { .. })))
            });
            match other {
                Some(ix) => self.activate_tab(ix, window, cx),
                None => {
                    self.open_query_tab(Some(id), "", window, cx);
                    self.details_after_connect = Some((self.doc.id(), target));
                    return;
                }
            }
        }
        self.open_details(target, window, cx);
    }
}
