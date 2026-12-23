//! The details pane (Ctrl+I): the selected table's columns, indexes and
//! relations, beside the editor and results in the same sheet.
//!
//! A child of `workspace`. It shows only what the driver reported: no row
//! counts or sizes are made up for engines that do not give them.

use std::collections::HashSet;

use gpui_kit::component::button::ButtonVariants;
use gpui_kit::component::input::Input;
use gpui_kit::component::{h_flex, h_resizable, resizable_panel, v_flex, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::*;
use olv_drivers::{TableDetail, TableKind, TableRef};

use super::{
    button, colors, icons, mod_key, small_text, table_key, ts, ConnState, Detail, Workspace,
};

/// Default width of the pane, and the range it can be dragged in.
pub(super) const DETAILS_WIDTH: f32 = 360.;
pub(super) const DETAILS_MIN: f32 = 280.;
pub(super) const DETAILS_MAX: f32 = 640.;

/// Past this many columns the pane offers a filter over them.
const FILTER_FROM: usize = 12;

impl Workspace {
    pub(super) fn toggle_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_details = !self.show_details;
        // Opening with nothing selected: take the first open table, if any.
        if self.show_details && self.doc.selected_table.is_none() {
            if let Some(t) = self.doc.tables.first().cloned() {
                self.select_table(t, window, cx);
            }
        }
        self.save_session(cx);
        cx.notify();
    }

    fn selected_ref(&self) -> Option<&TableRef> {
        let key = self.doc.selected_table.as_ref()?;
        self.doc.tables.iter().find(|t| &table_key(t) == key)
    }

    /// The sheet's content with the pane on its right when it is open.
    pub(super) fn with_details(
        &self,
        content: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let show = self.show_details && self.front_is_query();
        if !show {
            return div()
                .size_full()
                .min_w_0()
                .child(content)
                .into_any_element();
        }
        h_resizable("work-split")
            .with_handle_appearance(super::quiet_divider())
            .on_resize({
                let ws = cx.entity().downgrade();
                move |state, _, cx| {
                    let last = state.read(cx).sizes().last().copied();
                    if let Some(w) = last.map(f32::from).filter(|w| *w > 0.) {
                        let _ = ws.update(cx, |this, cx| {
                            this.details_width = w.clamp(DETAILS_MIN, DETAILS_MAX);
                            this.save_session(cx);
                        });
                    }
                }
            })
            .child(resizable_panel().child(content))
            .child(
                resizable_panel()
                    .size(px(self.details_width))
                    .size_range(px(DETAILS_MIN)..px(DETAILS_MAX))
                    .fixed()
                    .child(self.render_details(cx)),
            )
            .into_any_element()
    }

    fn render_details(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let close = button("details-close")
            .debug_selector(|| "details-close".into())
            .ghost()
            .small()
            .icon(icons::close())
            .tooltip(format!("Hide details ({}+I)", mod_key()))
            .on_click(cx.listener(|this, _, w, cx| this.toggle_details(w, cx)));
        let pane = v_flex()
            .id("details")
            .debug_selector(|| "details".into())
            .size_full()
            .min_w_0()
            .text_size(px(ts::BODY))
            .border_l_1()
            .border_color(colors::border());
        let empty = |text: &'static str| {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .p_6()
                .gap_2()
                .text_color(colors::text_muted())
                .child(icons::table().size(px(20.)))
                .child(small_text(text))
        };
        let Some(t) = self.selected_ref().cloned() else {
            let msg = if matches!(self.doc.conn, ConnState::Connected { .. }) {
                "Select a table in the tree to see its columns, indexes and relations."
            } else {
                "Connect to a database, then pick a table."
            };
            return pane
                .child(
                    h_flex()
                        .h(px(44.))
                        .px_3()
                        .child(div().flex_1())
                        .child(close),
                )
                .child(empty(msg));
        };
        let name = self.qualified_name(&t);
        let kind = if t.kind == TableKind::View {
            "View"
        } else {
            "Table"
        };
        let place = match &t.schema {
            Some(s) => format!("{kind} in {s}"),
            None => kind.to_owned(),
        };
        let header = v_flex()
            .px_4()
            .pt_3()
            .pb_2()
            .gap_1()
            .flex_shrink_0()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        if t.kind == TableKind::View {
                            icons::view()
                        } else {
                            icons::table()
                        }
                        .size(px(16.))
                        .text_color(colors::text_muted()),
                    )
                    .child(
                        div()
                            .id("details-title")
                            .debug_selector(|| "details-title".into())
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(ts::TITLE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(name.clone()),
                    )
                    .child({
                        let t = t.clone();
                        button("details-open-tab")
                            .debug_selector(|| "details-open-tab".into())
                            .ghost()
                            .small()
                            .icon(icons::open_tab())
                            .tooltip("Open as a tab: columns, indexes, relations, DDL and data")
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.open_details(super::details_tab::Target::Table(t.clone()), w, cx)
                            }))
                    })
                    .child(close),
            )
            .child(small_text(place));

        let detail = self.doc.expanded.get(&table_key(&t));
        let body: AnyElement = match detail {
            None | Some(Detail::Loading) => div()
                .px_4()
                .py_2()
                .child(small_text(self.loading_columns_text()))
                .into_any_element(),
            Some(Detail::Failed(e)) => {
                let retry = t.clone();
                v_flex()
                    .px_4()
                    .py_2()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .text_color(colors::warn())
                            .child(icons::warning().size(px(14.)))
                            .child(
                                div()
                                    .text_size(px(ts::SMALL))
                                    .child(format!("Could not load: {e}")),
                            ),
                    )
                    .child(
                        button("details-retry")
                            .small()
                            .outline()
                            .label("Retry")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.doc.expanded.remove(&table_key(&retry));
                                this.select_table(retry.clone(), window, cx)
                            })),
                    )
                    .into_any_element()
            }
            Some(Detail::Ready(d)) => self.render_detail_body(&t, d, cx).into_any_element(),
        };
        pane.child(header).child(
            div()
                .id("details-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(body),
        )
    }

    fn render_detail_body(&self, t: &TableRef, d: &TableDetail, cx: &mut Context<Self>) -> Div {
        // Three honest numbers, then the two things people do next.
        let tile = |n: usize, what: &'static str| {
            v_flex()
                .flex_1()
                .min_w_0()
                .px_3()
                .py_2()
                .rounded(px(8.))
                .bg(colors::bg_elevated())
                .child(
                    div()
                        .text_size(px(ts::TITLE))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(n.to_string()),
                )
                .child(small_text(what))
        };
        let plural =
            |n: usize, one: &'static str, many: &'static str| if n == 1 { one } else { many };
        let tiles = h_flex()
            .px_4()
            .gap_2()
            .child(tile(
                d.columns.len(),
                plural(d.columns.len(), "column", "columns"),
            ))
            .child(tile(
                d.indexes.len(),
                plural(d.indexes.len(), "index", "indexes"),
            ))
            .child(tile(
                d.foreign_keys.len(),
                plural(d.foreign_keys.len(), "relation", "relations"),
            ));
        let (p, g) = (t.clone(), t.clone());
        let actions = h_flex()
            .px_4()
            .pt_3()
            .gap_2()
            .child(
                button("details-preview")
                    .debug_selector(|| "details-preview".into())
                    .small()
                    .outline()
                    .icon(icons::view())
                    .label("Preview 100 rows")
                    .tooltip("Runs a select in this tab; your SQL stays")
                    .on_click(cx.listener(move |this, _, w, cx| this.preview_table(&p, w, cx))),
            )
            .child(
                button("details-insert")
                    .debug_selector(|| "details-insert".into())
                    .small()
                    .ghost()
                    .icon(icons::insert())
                    .label("Insert SELECT")
                    .tooltip("Writes a select at the cursor; does not run it")
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.generate(g.clone(), super::sidebar::Generate::Select, w, cx)
                    })),
            );

        // The table's comment, in full: it is what the table is for.
        let about = d.comment.clone().map(|c| {
            div()
                .id("details-comment")
                .debug_selector(|| "details-comment".into())
                .px_4()
                .pb_2()
                .text_size(px(ts::BODY))
                .text_color(colors::text_muted())
                .child(c)
        });
        let mut body = v_flex().pb_4().children(about).child(tiles).child(actions);

        // Columns.
        let open = |id: &str| !self.details_closed.contains(id);
        body = body.child(self.section_head("cols", "Columns", d.columns.len(), cx));
        if open("cols") {
            if d.columns.len() > FILTER_FROM {
                body = body.child(
                    div()
                        .id("details-filter")
                        .debug_selector(|| "details-filter".into())
                        .px_4()
                        .pb_1()
                        .child(
                            Input::new(&self.details_filter).small().prefix(
                                icons::search()
                                    .size(px(14.))
                                    .text_color(colors::text_muted()),
                            ),
                        ),
                );
            }
            let query = self.details_filter.read(cx).value().to_lowercase();
            let fk_cols: HashSet<&str> = d
                .foreign_keys
                .iter()
                .flat_map(|f| f.columns.iter().map(String::as_str))
                .collect();
            for (i, c) in d.columns.iter().enumerate() {
                if !query.trim().is_empty() && !c.name.to_lowercase().contains(query.trim()) {
                    continue;
                }
                let mut facts = Vec::new();
                if c.primary_key {
                    facts.push("primary key".to_owned());
                } else if !c.nullable {
                    facts.push("not null".to_owned());
                }
                if let Some(def) = &c.default {
                    facts.push(format!("default {def}"));
                }
                let mut tip = format!(
                    "{} {}{}",
                    c.name,
                    c.data_type.to_lowercase(),
                    if facts.is_empty() {
                        String::new()
                    } else {
                        format!(", {}", facts.join(", "))
                    }
                );
                // A column's comment says what it holds: first in the row,
                // in full in the tooltip.
                if let Some(note) = &c.comment {
                    tip.push_str(&format!("\n{note}"));
                    facts.insert(0, note.clone());
                }
                body = body.child(
                    h_flex()
                        .id(SharedString::from(format!("dcol-{}", c.name)))
                        .debug_selector({
                            let s = format!("dcol-{}", c.name);
                            move || s.clone()
                        })
                        .h(px(30.))
                        .px_4()
                        .gap_2()
                        .hover(|d| d.bg(colors::bg_elevated()))
                        .child(
                            div()
                                .w(px(22.))
                                .flex_shrink_0()
                                .text_size(px(ts::SMALL))
                                .text_color(if c.primary_key {
                                    colors::accent()
                                } else {
                                    colors::text_muted()
                                })
                                .when(c.primary_key, |d| d.child(icons::key().size(px(13.))))
                                .when(!c.primary_key && fk_cols.contains(c.name.as_str()), |d| {
                                    d.child(icons::link().size(px(13.)))
                                })
                                .when(!c.primary_key && !fk_cols.contains(c.name.as_str()), |d| {
                                    d.child((i + 1).to_string())
                                }),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .max_w(px(160.))
                                .truncate()
                                .child(c.name.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(ts::SMALL))
                                .text_color(colors::text_muted())
                                .child(facts.join(" · ")),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .max_w(px(120.))
                                .truncate()
                                .text_size(px(ts::SMALL))
                                .font_family(crate::fonts::mono())
                                .text_color(colors::text_muted())
                                .child(super::short_type(&c.data_type)),
                        )
                        .tooltip(move |window, cx| {
                            crate::menu_state::Tip::new(tip.clone()).build(window, cx)
                        }),
                );
            }
        }

        // Indexes: name, then its columns in full (wrapping, never cut).
        if !d.indexes.is_empty() {
            body = body.child(self.section_head("idx", "Indexes", d.indexes.len(), cx));
            if open("idx") {
                for i in &d.indexes {
                    // Engines name the primary key's index after it; say it once.
                    let named = i.name.eq_ignore_ascii_case("primary key")
                        || i.name.eq_ignore_ascii_case("primary");
                    let kind = if i.primary && named {
                        ""
                    } else if i.primary {
                        "primary key"
                    } else if i.unique {
                        "unique"
                    } else {
                        ""
                    };
                    body = body.child(
                        v_flex()
                            .px_4()
                            .py_1()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(div().min_w_0().truncate().child(i.name.clone()))
                                    .child(small_text(kind)),
                            )
                            .child(
                                div()
                                    .text_size(px(ts::SMALL))
                                    .font_family(crate::fonts::mono())
                                    .text_color(colors::text_muted())
                                    .child(i.columns.join(", ")),
                            ),
                    );
                }
            }
        }

        // Checks: name, then the condition in full.
        if !d.checks.is_empty() {
            body = body.child(self.section_head("chk", "Checks", d.checks.len(), cx));
            if open("chk") {
                for k in &d.checks {
                    body = body.child(
                        v_flex()
                            .px_4()
                            .py_1()
                            .debug_selector({
                                let s = format!("dchk-{}", k.name);
                                move || s.clone()
                            })
                            .child(div().min_w_0().truncate().child(k.name.clone()))
                            .child(
                                div()
                                    .text_size(px(ts::SMALL))
                                    .font_family(crate::fonts::mono())
                                    .text_color(colors::text_muted())
                                    .child(k.expr.clone()),
                            ),
                    );
                }
            }
        }

        // Relations: where this table points; the target is a link that
        // selects it in the tree.
        if !d.foreign_keys.is_empty() {
            body = body.child(self.section_head("rel", "Relations", d.foreign_keys.len(), cx));
            if open("rel") {
                for f in &d.foreign_keys {
                    let target = self
                        .doc
                        .tables
                        .iter()
                        .find(|t| {
                            t.name == f.ref_table
                                && (f.ref_schema.is_none() || t.schema == f.ref_schema)
                        })
                        .cloned();
                    let label = f.ref_table.clone();
                    body = body.child(
                        h_flex()
                            .px_4()
                            .h(px(30.))
                            .gap_2()
                            .child(
                                icons::arrow_right()
                                    .size(px(12.))
                                    .text_color(colors::text_muted()),
                            )
                            .child(div().flex_shrink_0().child(f.columns.join(", ")))
                            .child(small_text("to"))
                            .child(
                                div()
                                    .id(SharedString::from(format!("rel-{}", f.name)))
                                    .debug_selector({
                                        let s = format!("rel-{label}");
                                        move || s.clone()
                                    })
                                    .min_w_0()
                                    .truncate()
                                    .text_color(colors::accent())
                                    .when(target.is_some(), |d| d.cursor_pointer().underline())
                                    .child(label.clone())
                                    .when_some(target, |d, t| {
                                        d.on_click(cx.listener(move |this, _, window, cx| {
                                            this.select_table(t.clone(), window, cx)
                                        }))
                                    }),
                            )
                            .when(!f.ref_columns.is_empty(), |d| {
                                d.child(small_text(format!("({})", f.ref_columns.join(", "))))
                            }),
                    );
                }
            }
        }
        body
    }

    /// A folding section heading: label, count, chevron on the right.
    fn section_head(
        &self,
        id: &'static str,
        label: &'static str,
        count: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let open = !self.details_closed.contains(id);
        h_flex()
            .id(SharedString::from(format!("dsec-{id}")))
            .debug_selector(move || format!("dsec-{id}"))
            .mt_3()
            .mx_2()
            .px_2()
            .h(px(30.))
            .gap_2()
            .rounded(px(6.))
            .cursor_pointer()
            .hover(|d| d.bg(colors::bg_elevated()))
            .child(
                div()
                    .text_size(px(ts::BODY))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(label),
            )
            .child(small_text(count.to_string()))
            .child(div().flex_1())
            .child(
                if open {
                    icons::chevron_down()
                } else {
                    icons::chevron_right()
                }
                .size(px(13.))
                .text_color(colors::text_muted()),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.details_closed.remove(id) {
                    this.details_closed.insert(id);
                }
                cx.notify();
            }))
    }
}
