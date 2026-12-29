//! Functions, triggers and roles in the Details tab (DB-7 step 1, design in
//! docs/design/objects). Read-only: a routine's source opens in a SQL tab
//! to change; roles are listed, never edited (a PRD non-goal).

use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{h_flex, v_flex, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::*;
use olv_core::Engine;
use olv_drivers::{Routine, TableRef};

use super::{
    cell, data_row, empty_state, header_row, skeleton, small_text, toolbar, DetailsView, Load, Sub, Target,
};
use crate::colors;
use crate::colors::type_scale as ts;
use crate::icons;
use crate::io;
use crate::workspace::{button, ButtonOff as _};

impl DetailsView {
    /// Reads Back again: functions and roles too.
    pub(super) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.routines = None;
        self.roles = None;
        self.load(cx);
    }

    /// The database's functions and roles, once (kept across Back).
    pub(super) fn load_objects(&mut self, cx: &mut Context<Self>) {
        let want_fns = self.routines.is_none();
        let want_roles = self.roles.is_none();
        if !want_fns && !want_roles {
            return;
        }
        if want_fns {
            self.routines = Some(Load::Loading);
        }
        if want_roles {
            self.roles = Some(Load::Loading);
        }
        let session = self.session.clone();
        let pending = io::spawn(async move {
            let mut s = session.lock().await;
            let f = if want_fns { Some(s.routines().await) } else { None };
            let r = if want_roles { Some(s.roles().await) } else { None };
            (f, r)
        });
        cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let res = pending.wait(&executor).await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok((f, r)) => {
                        if let Some(f) = f {
                            this.routines = Some(f.map_or_else(|e| Load::Failed(e.message), Load::Ready));
                        }
                        if let Some(r) = r {
                            this.roles = Some(r.map_or_else(|e| Load::Failed(e.message), Load::Ready));
                        }
                    }
                    Err(e) => {
                        this.routines = Some(Load::Failed(e.clone()));
                        this.roles = Some(Load::Failed(e));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn load_triggers(&mut self, t: TableRef, gen: u64, cx: &mut Context<Self>) {
        let session = self.session.clone();
        let pending = io::spawn(async move { session.lock().await.triggers(&t).await });
        cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let res = pending.wait(&executor).await;
            let _ = this.update(cx, |this, cx| {
                if this.gen == gen {
                    this.triggers = match res {
                        Ok(Ok(t)) => Load::Ready(t),
                        Ok(Err(e)) => Load::Failed(e.message),
                        Err(e) => Load::Failed(e),
                    };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn load_routine(&mut self, r: Routine, gen: u64, cx: &mut Context<Self>) {
        let session = self.session.clone();
        let pending = io::spawn(async move {
            let mut s = session.lock().await;
            let src = s.routine_source(&r).await;
            let callers = s.routine_callers(&r).await;
            (src, callers)
        });
        cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let res = pending.wait(&executor).await;
            let _ = this.update(cx, |this, cx| {
                if this.gen != gen {
                    return;
                }
                match res {
                    Ok((src, callers)) => {
                        this.source = src.map_or_else(|e| Load::Failed(e.message), Load::Ready);
                        this.callers = callers.map_or_else(|e| Load::Failed(e.message), Load::Ready);
                    }
                    Err(e) => {
                        this.source = Load::Failed(e.clone());
                        this.callers = Load::Failed(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The filter box of the Functions list: made at first draw.
    pub(super) fn ensure_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.fn_filter.is_some() {
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Filter functions"));
        cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::Change) {
                // A new filter starts at the top of its matches.
                this.fn_scroll.scroll_to_item(0, ScrollStrategy::Top);
                cx.notify();
            }
        })
        .detach();
        self.fn_filter = Some(input);
    }

    /// Functions the list shows: extension ones only when asked.
    fn shown_routines(&self) -> Vec<&Routine> {
        match &self.routines {
            Some(Load::Ready(Some(list))) => list.iter().filter(|r| self.show_ext || !r.extension).collect(),
            _ => Vec::new(),
        }
    }

    pub(super) fn routine_count(&self) -> Option<usize> {
        match &self.routines {
            Some(Load::Ready(Some(_))) => Some(self.shown_routines().len()),
            _ => None,
        }
    }

    fn extension_count(&self) -> usize {
        match &self.routines {
            Some(Load::Ready(Some(list))) => list.iter().filter(|r| r.extension).count(),
            _ => 0,
        }
    }

    /// Opens the routine `key` names (a trigger's function) in this tab.
    fn open_routine_key(&mut self, key: String, cx: &mut Context<Self>) {
        if let Some(Load::Ready(Some(list))) = &self.routines {
            if let Some(r) = list.iter().find(|r| r.key == key) {
                let r = r.clone();
                return self.go(Target::Routine(r), cx);
            }
        }
        // Not read yet (a table's page): read the list, then go.
        let session = self.session.clone();
        let pending = io::spawn(async move { session.lock().await.routines().await });
        cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let res = pending.wait(&executor).await;
            let _ = this.update(cx, |this, cx| {
                if let Ok(Ok(Some(list))) = res {
                    let found = list.iter().find(|r| r.key == key).cloned();
                    this.routines = Some(Load::Ready(Some(list)));
                    if let Some(r) = found {
                        this.go(Target::Routine(r), cx);
                    }
                }
            });
        })
        .detach();
    }

    // ---- Functions list --------------------------------------------------

    pub(super) fn functions(&self, cx: &mut Context<Self>) -> AnyElement {
        let list = match &self.routines {
            None | Some(Load::Loading) => return skeleton(),
            Some(Load::Failed(e)) => {
                return empty_state(icons::warning(), format!("Could not read the functions: {e}"), None)
                    .into_any_element()
            }
            Some(Load::Ready(None)) => {
                return empty_state(
                    icons::function(),
                    format!("{} has no stored functions.", self.place.engine.label()),
                    None,
                )
                .into_any_element()
            }
            Some(Load::Ready(Some(_))) => self.shown_routines(),
        };
        let query = self
            .fn_filter
            .as_ref()
            .map(|f| f.read(cx).value().trim().to_lowercase())
            .unwrap_or_default();
        let rows: Vec<Routine> = list
            .into_iter()
            .filter(|r| {
                let hay = format!("{} {}", r.signature(), r.schema.as_deref().unwrap_or("")).to_lowercase();
                query.split_whitespace().all(|w| hay.contains(w))
            })
            .cloned()
            .collect();
        let ext = self.extension_count();
        let many_schemas = {
            let mut first: Option<&str> = None;
            rows.iter().filter_map(|r| r.schema.as_deref()).any(|s| match first {
                None => {
                    first = Some(s);
                    false
                }
                Some(f) => f != s,
            })
        };
        let show_ext = self.show_ext;
        let bar = toolbar()
            .when_some(self.fn_filter.clone(), |d, f| {
                d.child(
                    div().w(px(260.)).child(
                        Input::new(&f)
                            .small()
                            .prefix(icons::search().size(px(14.)).text_color(colors::text_muted())),
                    ),
                )
            })
            .child(div().flex_1())
            .when(ext > 0 || show_ext, |d| {
                d.child(
                    h_flex()
                        .id("fn-show-ext")
                        .debug_selector(|| "fn-show-ext".into())
                        .gap_2()
                        .px_2()
                        .h(px(28.))
                        .rounded(px(6.))
                        .cursor_pointer()
                        .hover(|d| d.bg(colors::bg_elevated()))
                        .child(
                            gpui_kit::component::switch::Switch::new("fn-show-ext-switch")
                                .checked(show_ext)
                                .tab_stop(false),
                        )
                        .child(small_text(format!("Show extension functions ({ext})")))
                        .tooltip(|w, cx| {
                            crate::menu_state::Tip::new("Functions that extensions such as PostGIS made").build(w, cx)
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_ext = !this.show_ext;
                            this.fn_scroll.scroll_to_item(0, ScrollStrategy::Top);
                            cx.notify();
                        })),
                )
            });
        if rows.is_empty() {
            let text = if query.is_empty() {
                match &self.place.database {
                    Some(db) => format!("No functions in {db}."),
                    None => "No functions here.".into(),
                }
            } else {
                format!("No function matches \u{201c}{query}\u{201d}.")
            };
            return v_flex()
                .size_full()
                .child(bar)
                .child(empty_state(icons::function(), text, None))
                .into_any_element();
        }
        let rows = std::rc::Rc::new(rows);
        let n = rows.len();
        let body = uniform_list(
            "details-functions-list",
            n,
            cx.processor(move |_this: &mut Self, range: std::ops::Range<usize>, _, cx| {
                range
                    .map(|i| {
                        let r = rows[i].clone();
                        let target = Target::Routine(r.clone());
                        let name = r.signature();
                        let sel = name.clone();
                        data_row()
                            .w_full()
                            .child(
                                cell(0.46).child(
                                    h_flex()
                                        .id(("fn", i))
                                        .debug_selector(move || format!("details-fn-{sel}"))
                                        .min_w_0()
                                        .font_family(crate::fonts::mono())
                                        .cursor_pointer()
                                        .hover(|s| s.underline())
                                        .on_click(cx.listener(move |this, _, _, cx| this.go(target.clone(), cx)))
                                        .child(div().flex_shrink_0().text_color(colors::focus()).child(r.name.clone()))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_color(colors::text_muted())
                                                .child(format!("({})", r.args)),
                                        )
                                        .tooltip(move |w, cx| crate::menu_state::Tip::new(name.clone()).build(w, cx)),
                                ),
                            )
                            .child(cell(0.16).child(if r.returns.is_empty() {
                                div().text_color(colors::text_muted()).child("—")
                            } else {
                                div().truncate().font_family(crate::fonts::mono()).child(r.returns.clone())
                            }))
                            .child(cell(0.12).child(r.kind.label()))
                            .child(cell(0.12).child(r.language.clone()))
                            .when(many_schemas, |d| {
                                d.child(
                                    cell(0.14)
                                        .text_color(colors::text_muted())
                                        .child(div().truncate().child(r.schema.clone().unwrap_or_default())),
                                )
                            })
                            .into_any_element()
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.fn_scroll)
        .size_full();
        let mut cols = vec![("Function", 0.46), ("Returns", 0.16), ("Kind", 0.12), ("Language", 0.12)];
        if many_schemas {
            cols.push(("Schema", 0.14));
        }
        v_flex()
            .size_full()
            .child(bar)
            .child(header_row(&cols))
            .child(
                div()
                    .debug_selector(|| "details-functions".into())
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(body)
                    .child(gpui_kit::component::scroll::Scrollbar::vertical(&self.fn_scroll)),
            )
            .into_any_element()
    }

    // ---- One routine -----------------------------------------------------

    pub(super) fn routine_buttons(&self, buttons: Div, cx: &mut Context<Self>) -> Div {
        let src = match &self.source {
            Load::Ready(Some(s)) => Some(s.clone()),
            _ => None,
        };
        let off = src.is_none();
        let (copy, open) = (src.clone().unwrap_or_default(), src.map(|s| format!("{s}\n")).unwrap_or_default());
        buttons
            .child(
                button("fn-copy")
                    .debug_selector(|| "fn-copy".into())
                    .ghost()
                    .small()
                    .icon(icons::copy())
                    .label("Copy")
                    .off(off)
                    .tooltip("The source, to paste in a ticket or a file")
                    .on_click(cx.listener(move |this, _, _, cx| this.copy(copy.clone(), "the source", cx))),
            )
            .child(
                button("fn-open")
                    .debug_selector(|| "fn-open".into())
                    .outline()
                    .small()
                    .icon(icons::sql_file())
                    .label("Open in editor")
                    .off(off)
                    .tooltip("In a new SQL tab: change it there and run it")
                    .on_click(cx.listener(move |this, _, w, cx| this.open_sql(open.clone(), w, cx))),
            )
    }

    /// Returns, language, volatility, owner, security; then who calls it.
    pub(super) fn routine_facts(&self, cx: &mut Context<Self>) -> Div {
        let Target::Routine(r) = &self.target else { return div() };
        let fact = |label: &'static str, value: String, mono: bool| {
            h_flex()
                .gap_1()
                .flex_shrink_0()
                .child(label)
                .child(
                    div()
                        .text_color(colors::text())
                        .font_weight(FontWeight::MEDIUM)
                        .when(mono, |d| d.font_family(crate::fonts::mono()))
                        .child(value),
                )
        };
        let mut row = h_flex()
            .gap_4()
            .min_h(px(20.))
            .text_size(px(ts::SMALL))
            .text_color(colors::text_muted());
        if !r.returns.is_empty() {
            row = row.child(fact("Returns", r.returns.clone(), true));
        }
        row = row.child(fact("Language", r.language.clone(), false));
        if let Some(v) = &r.volatility {
            row = row.child(fact("Volatility", v.clone(), false));
        }
        if let Some(o) = &r.owner {
            row = row.child(fact("Owner", o.clone(), false));
        }
        // Security definer runs with the owner's rights: worth a second look.
        row = row.child(if r.security_definer {
            h_flex()
                .id("fn-definer")
                .gap_1()
                .text_color(colors::warn())
                .child(icons::superuser().size(px(13.)))
                .child("Security definer")
                .tooltip(|w, cx| {
                    crate::menu_state::Tip::new("Runs with its owner's rights, not the caller's").build(w, cx)
                })
                .into_any_element()
        } else {
            div().child("Security invoker").into_any_element()
        });
        let callers = match &self.callers {
            Load::Ready(c) if !c.is_empty() => Some(c.clone()),
            _ => None,
        };
        v_flex().gap_1().child(row).when_some(callers, |d, c| {
            d.child(
                h_flex()
                    .gap_1p5()
                    .flex_wrap()
                    .text_size(px(ts::SMALL))
                    .text_color(colors::text_muted())
                    .child("Used by")
                    .children(c.into_iter().enumerate().map(|(i, (t, trig))| {
                        let label = format!("{}.{trig}", t.name);
                        let target = Target::Table(t);
                        h_flex()
                            .id(("caller", i))
                            .debug_selector({
                                let l = label.clone();
                                move || format!("fn-caller-{l}")
                            })
                            .gap_1()
                            .child("trigger")
                            .child(
                                div()
                                    .font_family(crate::fonts::mono())
                                    .text_color(colors::focus())
                                    .cursor_pointer()
                                    .hover(|s| s.underline())
                                    .child(label.clone()),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.go(target.clone(), cx);
                                this.sub = Sub::Triggers;
                                cx.notify();
                            }))
                    })),
            )
        })
    }

    pub(super) fn source_view(&self, r: &Routine, _cx: &mut Context<Self>) -> AnyElement {
        let text = match &self.source {
            Load::Loading => return skeleton(),
            Load::Failed(e) => {
                return empty_state(icons::warning(), e.clone(), Some("Refresh reads it again.")).into_any_element()
            }
            Load::Ready(None) => {
                let who = self.place.me.clone().unwrap_or_else(|| "This login".into());
                return empty_state(
                    icons::lock(),
                    format!("{who} cannot read the source of {}.", r.signature()),
                    None,
                )
                .into_any_element();
            }
            Load::Ready(Some(t)) => t.clone(),
        };
        div()
            .id("fn-source")
            .debug_selector(|| "details-source".into())
            .size_full()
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
            }))
            .into_any_element()
    }

    // ---- Triggers on a table ---------------------------------------------

    pub(super) fn triggers_view(&self, t: &TableRef, cx: &mut Context<Self>) -> AnyElement {
        let list = match &self.triggers {
            Load::Loading => return skeleton(),
            Load::Failed(e) => {
                return empty_state(icons::warning(), format!("Could not read the triggers: {e}"), None)
                    .into_any_element()
            }
            Load::Ready(None) => {
                return empty_state(icons::info(), format!("{} has no triggers.", self.place.engine.label()), None)
                    .into_any_element()
            }
            Load::Ready(Some(l)) if l.is_empty() => {
                return empty_state(icons::info(), format!("No triggers on {}.", t.name), None).into_any_element()
            }
            Load::Ready(Some(l)) => l.clone(),
        };
        let mut rows = v_flex().debug_selector(|| "details-triggers".into());
        for (i, tr) in list.into_iter().enumerate() {
            let src = tr.source.clone();
            let name = tr.name.clone();
            let calls: AnyElement = match tr.calls.clone() {
                Some((label, key)) => div()
                    .id(("calls", i))
                    .debug_selector({
                        let n = name.clone();
                        move || format!("trigger-calls-{n}")
                    })
                    .min_w_0()
                    .truncate()
                    .font_family(crate::fonts::mono())
                    .text_color(colors::focus())
                    .cursor_pointer()
                    .hover(|s| s.underline())
                    .on_click(cx.listener(move |this, _, _, cx| this.open_routine_key(key.clone(), cx)))
                    .child(label)
                    .into_any_element(),
                None => div().text_color(colors::text_muted()).child("—").into_any_element(),
            };
            let state: AnyElement = if tr.enabled {
                h_flex()
                    .gap_1()
                    .text_color(colors::ok_text())
                    .child(icons::ok_mark().size(px(13.)))
                    .child("Enabled")
                    .into_any_element()
            } else {
                h_flex()
                    .gap_1()
                    .text_color(colors::text_muted())
                    .child(icons::set_null().size(px(13.)))
                    .child("Disabled")
                    .into_any_element()
            };
            let events = tr.events.clone();
            rows = rows.child(
                data_row()
                    .child(cell(0.2).font_family(crate::fonts::mono()).child(div().truncate().child(tr.name.clone())))
                    .child(cell(0.1).child(tr.timing.clone()))
                    .child(
                        cell(0.22).child(
                            div()
                                .id(("events", i))
                                .min_w_0()
                                .truncate()
                                .child(events.clone())
                                .tooltip(move |w, cx| crate::menu_state::Tip::new(events.clone()).build(w, cx)),
                        ),
                    )
                    .child(cell(0.1).child(tr.level.clone()))
                    .child(cell(0.24).child(calls))
                    .child(cell(0.1).child(state))
                    .child(
                        cell(44.).child(
                            button(("trigger-copy", i))
                                .debug_selector({
                                    let n = tr.name.clone();
                                    move || format!("trigger-copy-{n}")
                                })
                                .ghost()
                                .xsmall()
                                .icon(icons::copy())
                                .tooltip("Copy its CREATE TRIGGER")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.copy(src.clone(), &format!("the trigger {name}"), cx)
                                })),
                        ),
                    ),
            );
        }
        v_flex()
            .id("triggers-scroll")
            .size_full()
            .overflow_y_scrollbar()
            .child(header_row(&[
                ("Trigger", 0.2),
                ("When", 0.1),
                ("Events", 0.22),
                ("For each", 0.1),
                ("Calls", 0.24),
                ("State", 0.1),
                ("", 44.),
            ]))
            .child(rows)
            .into_any_element()
    }

    // ---- Roles -----------------------------------------------------------

    pub(super) fn roles_view(&self, _cx: &mut Context<Self>) -> AnyElement {
        let list = match &self.roles {
            None | Some(Load::Loading) => return skeleton(),
            Some(Load::Failed(e)) => {
                let who = self.place.me.clone().unwrap_or_else(|| "This login".into());
                return empty_state(
                    icons::lock(),
                    format!("{who} cannot read the roles: {e}"),
                    None,
                )
                .into_any_element();
            }
            Some(Load::Ready(None)) => {
                return empty_state(icons::roles(), format!("{} has no users.", self.place.engine.label()), None)
                    .into_any_element()
            }
            Some(Load::Ready(Some(l))) => l.clone(),
        };
        let me = self.place.me.clone();
        // You first, then those that can log in, then the groups.
        let mut login: Vec<_> = list.iter().filter(|r| r.can_login).cloned().collect();
        login.sort_by_key(|r| (Some(&r.name) != me.as_ref(), r.name.to_lowercase()));
        let groups: Vec<_> = list.iter().filter(|r| !r.can_login).cloned().collect();
        let yes_no = |on: bool| -> AnyElement {
            if on {
                h_flex()
                    .gap_1()
                    .text_color(colors::ok_text())
                    .child(icons::ok_check().size(px(13.)))
                    .child("Yes")
                    .into_any_element()
            } else {
                div().text_color(colors::text_muted()).child("No").into_any_element()
            }
        };
        let dash = || div().text_color(colors::text_muted()).child("—");
        let row = |r: &olv_drivers::RoleInfo| {
            let you = Some(&r.name) == me.as_ref();
            let sel = r.name.clone();
            data_row()
                .debug_selector(move || format!("role-{sel}"))
                .child(
                    cell(0.18).gap_1p5().child(div().truncate().font_family(crate::fonts::mono()).child(r.name.clone())).when(
                        you,
                        |d| {
                            d.child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(5.))
                                    .rounded(px(4.))
                                    .bg(colors::bg_selected())
                                    .text_size(px(ts::SMALL))
                                    .text_color(colors::focus())
                                    .child("You"),
                            )
                        },
                    ),
                )
                .child(cell(0.09).child(yes_no(r.can_login)))
                .child(cell(0.11).child(if r.superuser {
                    h_flex()
                        .gap_1()
                        .text_color(colors::warn())
                        .child(icons::superuser().size(px(13.)))
                        .child("Superuser")
                        .into_any_element()
                } else {
                    div().text_color(colors::text_muted()).child("No").into_any_element()
                }))
                .child(cell(0.12).child(yes_no(r.create_db)))
                .child(cell(0.1).child(yes_no(r.create_role)))
                .child(cell(0.2).child(if r.member_of.is_empty() {
                    dash().into_any_element()
                } else {
                    div().truncate().font_family(crate::fonts::mono()).child(r.member_of.join(", ")).into_any_element()
                }))
                .child(cell(0.1).child(match (r.can_login, r.conn_limit) {
                    (false, _) => dash().into_any_element(),
                    (true, None) => div().child("No limit").into_any_element(),
                    (true, Some(n)) => div().child(n.to_string()).into_any_element(),
                }))
                .child(cell(0.1).child(match &r.valid_until {
                    Some(v) => div().child(v.clone()).into_any_element(),
                    None => dash().into_any_element(),
                }))
        };
        let mut rows = v_flex().debug_selector(|| "details-roles".into());
        for r in &login {
            rows = rows.child(row(r));
        }
        if !groups.is_empty() {
            rows = rows.child(
                h_flex()
                    .h(px(28.))
                    .px_4()
                    .bg(colors::bg_panel())
                    .border_b_1()
                    .border_color(colors::border())
                    .text_size(px(ts::SMALL))
                    .text_color(colors::text_soft())
                    .child("Group roles (cannot log in)"),
            );
            for r in &groups {
                rows = rows.child(row(r));
            }
        }
        let note = match self.place.engine {
            Engine::Postgres => "Read-only list. Built-in pg_ roles are left out.",
            _ => "Read-only list.",
        };
        v_flex()
            .id("roles-scroll")
            .size_full()
            .overflow_y_scrollbar()
            .child(toolbar().child(small_text(note)))
            .child(header_row(&[
                ("Role", 0.18),
                ("Can log in", 0.09),
                ("Superuser", 0.11),
                ("Create databases", 0.12),
                ("Create roles", 0.1),
                ("Member of", 0.2),
                ("Connections", 0.1),
                ("Valid until", 0.1),
            ]))
            .child(rows)
            .into_any_element()
    }
}
