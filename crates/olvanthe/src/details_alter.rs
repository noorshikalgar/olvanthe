//! Details > Change structure: the Columns table becomes editable, the
//! footer counts the changes, and Apply runs the ALTER statements after a
//! preview (always on Prod, and whenever a column is dropped).
//! Design: docs/design/details/mockup.html, states "Change structure" and
//! "Preview ALTER".

use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::*;
use olv_core::Environment;
use olv_drivers::{CollectSink, DriverError, TableDetail, TableKind};

use super::{cell, data_row, header_row, table_frame, DetailsView, Sub, Target};
use crate::alter::{Field, StructEdit};
use crate::colors;
use crate::colors::type_scale as ts;
use crate::icons;
use crate::io;
use crate::workspace::{button, ButtonOff as _, ConfirmAction};

/// The one cell being typed in.
pub(crate) struct StructCell {
    pub(crate) row: usize,
    pub(crate) field: Field,
    pub(crate) input: Entity<InputState>,
    _subs: Vec<Subscription>,
}

/// The cells Tab walks through, in order.
const WALK: [Field; 4] = [Field::Name, Field::Type, Field::Default, Field::Comment];

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

impl DetailsView {
    /// Why structure cannot change from here, or `None` when it can.
    pub(crate) fn structure_locked(&self) -> Option<&'static str> {
        match &self.target {
            Target::Table(t) if t.kind == TableKind::Table => {}
            _ => return Some("Only a table's structure changes here."),
        }
        if self.place.read_only {
            return Some("This connection is read-only: structure cannot change from here.");
        }
        if !matches!(self.detail, super::Load::Ready(_)) {
            return Some("Wait for the columns to load.");
        }
        None
    }

    /// Structure changes not applied yet (they block closing the tab).
    pub(crate) fn unapplied(&self) -> usize {
        self.edit.as_ref().map_or(0, |e| e.summary().0)
    }

    pub(crate) fn start_structure(&mut self, cx: &mut Context<Self>) {
        if self.structure_locked().is_some() {
            return;
        }
        let (Target::Table(t), super::Load::Ready(d)) = (&self.target, &self.detail) else { return };
        self.edit = Some(StructEdit::new(self.place.engine, t.schema.clone(), t.name.clone(), &d.columns));
        self.alter_error = None;
        self.sub = Sub::Columns;
        cx.notify();
    }

    pub(crate) fn discard_structure(&mut self, cx: &mut Context<Self>) {
        self.edit = None;
        self.cell = None;
        self.alter_error = None;
        cx.notify();
    }

    /// Click on a cell: Null flips, the others open a text box in place.
    fn click_cell(&mut self, row: usize, field: Field, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_cell(cx);
        let Some(e) = self.edit.as_mut() else { return };
        if e.locked(row, field).is_some() {
            return;
        }
        if field == Field::Null {
            e.set(row, Field::Null, "");
            self.alter_error = None;
            cx.notify();
            return;
        }
        self.open_cell(row, field, window, cx);
    }

    fn open_cell(&mut self, row: usize, field: Field, window: &mut Window, cx: &mut Context<Self>) {
        let Some(e) = self.edit.as_ref() else { return };
        let text = e.text(row, field);
        let hint = match field {
            Field::Name => "Column name",
            Field::Type => "Type, e.g. varchar(40)",
            Field::Default => "SQL, e.g. 'EUR' or now(); empty for none",
            Field::Comment => "Comment; empty for none",
            Field::Null => "",
        };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(hint).default_value(text));
        let subs = vec![cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, _, cx| match ev {
            InputEvent::PressEnter { .. } | InputEvent::Blur => this.commit_cell(cx),
            _ => {}
        })];
        input.update(cx, |s, cx| {
            s.focus(window, cx);
            s.select_all(window, cx);
        });
        self.cell = Some(StructCell { row, field, input, _subs: subs });
        cx.notify();
    }

    /// The typed text goes into the column.
    fn commit_cell(&mut self, cx: &mut Context<Self>) {
        let Some(c) = self.cell.take() else { return };
        let text = c.input.read(cx).value().to_string();
        if let Some(e) = self.edit.as_mut() {
            e.set(c.row, c.field, &text);
        }
        self.alter_error = None;
        cx.notify();
    }

    fn cancel_cell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cell.take().is_some() {
            self.focus.focus(window, cx);
            cx.notify();
        }
    }

    /// Tab / Shift+Tab: the next cell that can change.
    fn walk(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some((row, field)) = self.cell.as_ref().map(|c| (c.row, c.field)) else { return };
        self.commit_cell(cx);
        let Some(e) = self.edit.as_ref() else { return };
        let cells: Vec<(usize, Field)> = (0..e.cols.len())
            .flat_map(|r| WALK.iter().map(move |f| (r, *f)))
            .filter(|(r, f)| e.locked(*r, *f).is_none())
            .collect();
        let Some(at) = cells.iter().position(|c| *c == (row, field)) else { return };
        let next = if back {
            at.checked_sub(1).and_then(|i| cells.get(i))
        } else {
            cells.get(at + 1)
        };
        if let Some(&(r, f)) = next {
            self.open_cell(r, f, window, cx);
        } else {
            self.focus.focus(window, cx);
        }
    }

    fn add_column(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_cell(cx);
        let Some(e) = self.edit.as_mut() else { return };
        let row = e.add();
        self.alter_error = None;
        self.open_cell(row, Field::Name, window, cx);
    }

    fn toggle_drop(&mut self, row: usize, cx: &mut Context<Self>) {
        self.commit_cell(cx);
        if let Some(e) = self.edit.as_mut() {
            e.toggle_drop(row);
        }
        self.alter_error = None;
        cx.notify();
    }

    /// Preview SQL: the statements in a dialog, with Apply right there.
    pub(crate) fn preview_alter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_cell(cx);
        let Some(e) = self.edit.as_ref() else { return };
        let stmts = match e.statements() {
            Ok(s) if !s.is_empty() => s,
            Ok(_) => return,
            Err(why) => {
                self.alter_error = Some(why);
                cx.notify();
                return;
            }
        };
        let n = e.summary().0;
        let prod = self.place.env == Environment::Prod;
        let title = format!(
            "Apply {n} change{} to {}{}?",
            plural(n),
            e.name,
            if prod { " on Prod" } else { "" }
        );
        let sql = stmts.iter().map(|s| format!("{s};")).collect::<Vec<_>>().join("\n");
        let notes = e.notes();
        let view = cx.entity_id();
        let _ = self.ws.update(cx, |w, cx| {
            w.ask(
                title,
                sql,
                if prod { "Apply on Prod" } else { "Apply" },
                ConfirmAction::ApplyAlter { view, prod, notes },
                window,
                cx,
            )
        });
    }

    /// Apply: Prod, or a dropped column, shows the SQL first.
    pub(crate) fn apply_alter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_cell(cx);
        let drops = self.edit.as_ref().is_some_and(|e| !e.dropped().is_empty());
        if self.place.env == Environment::Prod || drops {
            self.preview_alter(window, cx);
        } else {
            let in_tx = self
                .ws
                .upgrade()
                .is_some_and(|w| w.read(cx).session_in_transaction(&self.session));
            self.run_alter(in_tx, window, cx);
        }
    }

    pub(crate) fn shared_session(&self) -> super::SharedSession {
        self.session.clone()
    }

    /// Runs the statements: in one transaction where the engine has
    /// transactional DDL, else one by one. `in_tx`: a SQL tab on this
    /// session has its own transaction open (the caller knows: it may be
    /// the workspace itself).
    pub(crate) fn run_alter(&mut self, in_tx: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.applying {
            return;
        }
        let Some(e) = self.edit.as_ref() else { return };
        let stmts = match e.statements() {
            Ok(s) if !s.is_empty() => s,
            Ok(_) => return,
            Err(why) => {
                self.alter_error = Some(why);
                cx.notify();
                return;
            }
        };
        if in_tx {
            self.alter_error = Some(
                "The SQL tab this connection belongs to has an open transaction: commit or roll it back first."
                    .into(),
            );
            cx.notify();
            return;
        }
        let tx = e.transactional();
        let (n, label) = (e.summary().0, e.name.clone());
        let session = self.session.clone();
        self.applying = true;
        self.alter_error = None;
        cx.notify();
        let run = stmts.clone();
        let pending = io::spawn(async move {
            let mut s = session.lock().await;
            if tx {
                s.begin().await?;
            }
            for (i, sql) in run.iter().enumerate() {
                let mut sink = CollectSink::default();
                if let Err(e) = s.execute(sql, &mut sink).await {
                    if tx {
                        let _ = s.rollback().await;
                    }
                    return Ok::<_, DriverError>(Err((i, e.message)));
                }
            }
            if tx {
                s.commit().await?;
            }
            Ok(Ok(()))
        });
        cx.spawn_in(window, async move |this, cx| {
            let executor = cx.background_executor().clone();
            let result = pending.wait(&executor).await.map_err(DriverError::query).and_then(|r| r);
            let _ = this.update_in(cx, |this, window, cx| {
                this.applying = false;
                let total = stmts.len();
                match result {
                    Ok(Ok(())) => {
                        this.edit = None;
                        this.cell = None;
                        this.load(cx);
                        let msg = format!("Changed {label}: {n} change{} applied.", plural(n));
                        let session = this.session.clone();
                        let _ = this.ws.update(cx, |w, cx| {
                            w.refresh_tree_after_alter(&session, window, cx);
                            w.note(msg, window, cx)
                        });
                    }
                    Ok(Err((i, why))) if tx || i == 0 => {
                        let sql = stmts.get(i).cloned().unwrap_or_default();
                        this.alter_error =
                            Some(format!("Nothing was changed: {why}. Your changes are still here.\n{sql};"));
                    }
                    Ok(Err((i, why))) => {
                        // Each ALTER committed by itself: the first ones stay.
                        let sql = stmts.get(i).cloned().unwrap_or_default();
                        this.edit = None;
                        this.cell = None;
                        this.load(cx);
                        let session = this.session.clone();
                        let _ = this.ws.update(cx, |w, cx| w.refresh_tree_after_alter(&session, window, cx));
                        this.alter_error = Some(format!(
                            "Stopped at statement {} of {total}: {why}. The {i} before it already ran; the table shows what the server has now.\n{sql};",
                            i + 1
                        ));
                    }
                    Err(e) => {
                        this.alter_error =
                            Some(format!("Nothing was changed: {}. Your changes are still here.", e.message));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ---- render --------------------------------------------------------

    /// The Columns table while structure changes: cells to click, a drop
    /// button per row, and a row to add a column.
    pub(crate) fn edit_columns(&self, d: &TableDetail, cx: &mut Context<Self>) -> AnyElement {
        let Some(e) = self.edit.as_ref() else { return div().into_any_element() };
        let head = header_row(&super::COLUMN_WIDTHS);
        let mut rows = gpui_kit::component::v_flex().debug_selector(|| "details-columns".into());
        for (i, c) in e.cols.iter().enumerate() {
            let new = c.orig.is_none();
            let pk = c.orig.and_then(|o| d.columns.get(o)).is_some_and(|c| c.primary_key);
            let fk = c
                .orig
                .and_then(|o| d.columns.get(o))
                .and_then(|oc| d.foreign_keys.iter().find(|k| k.columns.iter().any(|x| x == &oc.name)));
            let key: AnyElement = if pk {
                h_flex()
                    .gap_1()
                    .text_color(colors::warn())
                    .child(icons::key().size(px(13.)))
                    .child("Primary")
                    .into_any_element()
            } else if let Some(k) = fk {
                h_flex()
                    .gap_1()
                    .min_w_0()
                    .text_color(colors::text_soft())
                    .child(icons::link().size(px(13.)))
                    .child(div().truncate().child(k.ref_table.clone()))
                    .into_any_element()
            } else {
                div().into_any_element()
            };
            let field_cell = |f: Field, w: f32, mono: bool, cx: &mut Context<Self>| -> AnyElement {
                if let Some(sc) = self.cell.as_ref().filter(|sc| sc.row == i && sc.field == f) {
                    return cell(w)
                        .px_1()
                        .key_context("StructCell")
                        .on_action(cx.listener(|this, _: &crate::actions::PaletteClose, w, cx| this.cancel_cell(w, cx)))
                        .on_action(cx.listener(|this, _: &crate::actions::StructCellNext, w, cx| this.walk(false, w, cx)))
                        .on_action(cx.listener(|this, _: &crate::actions::StructCellPrev, w, cx| this.walk(true, w, cx)))
                        .child(
                            div()
                                .w_full()
                                .debug_selector(move || format!("struct-input-{i}"))
                                .child(Input::new(&sc.input).small()),
                        )
                        .into_any_element();
                }
                let locked = e.locked(i, f);
                let changed = e.changed(i, f);
                let (text, muted) = match f {
                    Field::Name => (c.name.clone(), false),
                    Field::Type => (c.data_type.clone(), false),
                    Field::Default if c.default.is_empty() => ("—".into(), true),
                    Field::Default => (c.default.clone(), false),
                    Field::Comment => (c.comment.clone(), false),
                    Field::Null => (String::new(), false),
                };
                let tip: SharedString = match (locked, f) {
                    (Some(why), _) => why.into(),
                    (None, Field::Null) => "Click to switch between Null and Not null".into(),
                    (None, _) => "Click to change".into(),
                };
                let content: AnyElement = if f == Field::Null {
                    if c.nullable {
                        let fg = match (c.dropped, changed) {
                            (true, _) => colors::text_muted(),
                            (_, true) => colors::warn(),
                            _ => colors::ok_text(),
                        };
                        h_flex()
                            .gap_1()
                            .text_color(fg)
                            .child(icons::ok_check().size(px(13.)))
                            .child("Null")
                            .into_any_element()
                    } else {
                        div()
                            .text_color(if changed { colors::warn() } else { colors::text_muted() })
                            .child("Not null")
                            .into_any_element()
                    }
                } else {
                    div()
                        .min_w_0()
                        .truncate()
                        .when(mono, |d| d.font_family(crate::fonts::mono()))
                        .when(muted, |d| d.text_color(colors::text_muted()))
                        .child(text)
                        .into_any_element()
                };
                let name = c.name.clone();
                let field_name = match f {
                    Field::Name => "name",
                    Field::Type => "type",
                    Field::Null => "null",
                    Field::Default => "default",
                    Field::Comment => "comment",
                };
                cell(w)
                    .id(SharedString::from(format!("sc-{i}-{field_name}")))
                    .debug_selector(move || format!("struct-{field_name}-{name}"))
                    .when(changed, |d| d.bg(colors::warn_soft()).text_color(colors::warn()))
                    .when(c.dropped, |d| d.line_through().text_color(colors::text_muted()))
                    .when(locked.is_none(), |d| {
                        d.cursor(if f == Field::Null { CursorStyle::PointingHand } else { CursorStyle::IBeam })
                            // Hover never hides what the colour says.
                            .hover(move |s| {
                                s.bg(match (changed, new) {
                                    (true, _) => colors::warn_soft(),
                                    (_, true) => colors::ok_soft(),
                                    _ => colors::bg_panel(),
                                })
                            })
                            .on_click(cx.listener(move |this, _, w, cx| this.click_cell(i, f, w, cx)))
                    })
                    .when(locked.is_some() && !c.dropped, |d| d.cursor(CursorStyle::OperationNotAllowed))
                    .tooltip(move |w, cx| crate::menu_state::Tip::new(tip.clone()).build(w, cx))
                    .child(content)
                    .into_any_element()
            };
            let drop_tip = if new {
                "Remove this new column"
            } else if c.dropped {
                "Keep this column"
            } else {
                "Drop this column and its data"
            };
            let label = c.name.clone();
            rows = rows.child(
                match (new, c.dropped) {
                    (true, _) => super::row_base().bg(colors::ok_soft()),
                    (_, true) => super::row_base().bg(colors::error_soft()),
                    _ => data_row(),
                }
                    .child(
                        cell(40.)
                            .text_color(colors::text_muted())
                            .child(if new { "+".to_string() } else { (i + 1).to_string() }),
                    )
                    .child(field_cell(Field::Name, 0.24, true, cx))
                    .child(field_cell(Field::Type, 0.18, true, cx))
                    .child(field_cell(Field::Null, 92., false, cx))
                    .child(field_cell(Field::Default, 0.2, true, cx))
                    .child(cell(0.14).when(c.dropped, |d| d.opacity(0.5)).child(key))
                    .child(field_cell(Field::Comment, 0.2, false, cx))
                    .child(
                        cell(44.).px_1().child(
                            button(("struct-drop", i))
                                .debug_selector(move || format!("struct-drop-{label}"))
                                .ghost()
                                .xsmall()
                                .icon(if c.dropped { icons::keep_row() } else { icons::delete() })
                                .tooltip(drop_tip)
                                .on_click(cx.listener(move |this, _, _, cx| this.toggle_drop(i, cx))),
                        ),
                    ),
            );
        }
        rows = rows.child(
            h_flex().h(px(40.)).px_3().child(
                button("struct-add")
                    .debug_selector(|| "struct-add".into())
                    .ghost()
                    .small()
                    .icon(icons::plus())
                    .label("Add column")
                    .tooltip("A new column at the end; type its name")
                    .on_click(cx.listener(|this, _, w, cx| this.add_column(w, cx))),
            ),
        );
        table_frame(head, rows)
    }

    /// The bottom bar of a table: read-only line, or the changes and their
    /// buttons while structure changes.
    pub(crate) fn footer(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Target::Table(t) = &self.target else { return None };
        if t.kind != TableKind::Table {
            return None;
        }
        let bar = || {
            h_flex()
                .debug_selector(|| "details-footer".into())
                .flex_shrink_0()
                .h(px(36.))
                .px_3()
                .gap_2()
                .border_t_1()
                .border_color(colors::border())
                .bg(colors::bg_base())
                .text_size(px(ts::SMALL))
                .text_color(colors::text_muted())
        };
        let Some(e) = self.edit.as_ref() else {
            let locked = self.structure_locked();
            return Some(
                bar()
                    .child(icons::lock().size(px(13.)))
                    .child(match locked {
                        Some(why) if self.place.read_only => why.to_string(),
                        _ => "Read-only view".to_string(),
                    })
                    .when(locked.is_none(), |d| {
                        d.child("·").child(
                            div()
                                .id("footer-change")
                                .debug_selector(|| "footer-change".into())
                                .text_color(colors::focus())
                                .cursor_pointer()
                                .hover(|s| s.underline())
                                .child("Change structure")
                                .on_click(cx.listener(|this, _, _, cx| this.start_structure(cx))),
                        )
                        .child("to edit columns")
                    })
                    .into_any_element(),
            );
        };
        let (n, words) = e.summary();
        let prod = self.place.env == Environment::Prod;
        let applying = self.applying;
        Some(
            bar()
                .child(icons::edit().size(px(13.)))
                .child(div().min_w_0().truncate().child(format!("Changing structure of {}", e.name)))
                .child(div().flex_1())
                .when(n > 0, |d| {
                    d.child(
                        h_flex()
                            .debug_selector(|| "struct-count".into())
                            .flex_shrink_0()
                            .h(px(20.))
                            .px(px(6.))
                            .gap_1()
                            .rounded(px(4.))
                            .bg(colors::warn_soft())
                            .text_color(colors::text())
                            .child(icons::edit().size(px(12.)).text_color(colors::warn()))
                            .child(format!("{n} change{}: {words}", plural(n))),
                    )
                })
                .when(n == 0, |d| d.child("No changes yet: click a cell"))
                .child(
                    button("struct-preview")
                        .debug_selector(|| "struct-preview".into())
                        .ghost()
                        .xsmall()
                        .label("Preview SQL")
                        .off(n == 0)
                        .tooltip("The ALTER statements Apply runs")
                        .on_click(cx.listener(|this, _, w, cx| this.preview_alter(w, cx))),
                )
                .child(
                    button("struct-discard")
                        .debug_selector(|| "struct-discard".into())
                        .ghost()
                        .xsmall()
                        .label(if n == 0 { "Done" } else { "Discard" })
                        .tooltip(if n == 0 { "Leave Change structure" } else { "Forget these changes" })
                        .on_click(cx.listener(|this, _, _, cx| this.discard_structure(cx))),
                )
                .child(
                    button("struct-apply")
                        .debug_selector(|| "struct-apply".into())
                        .xsmall()
                        .map(|b| if prod { b.danger() } else { b.primary() })
                        .label(match (applying, prod) {
                            (true, _) => "Applying…",
                            (false, true) => "Apply on Prod…",
                            (false, false) => "Apply",
                        })
                        .off(n == 0 || applying)
                        .tooltip(if prod {
                            "Shows the ALTER first: this is Prod"
                        } else {
                            "Run the ALTER statements (a dropped column shows them first)"
                        })
                        .on_click(cx.listener(|this, _, w, cx| this.apply_alter(w, cx))),
                )
                .into_any_element(),
        )
    }

    /// What went wrong on Apply (or what to fix before it), above the footer.
    pub(crate) fn alter_error_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let text = self.alter_error.clone()?;
        Some(
            h_flex()
                .debug_selector(|| "struct-error".into())
                .flex_shrink_0()
                .items_start()
                .px_3()
                .py_2()
                .gap_2()
                .border_t_1()
                .border_color(colors::border())
                .bg(colors::error_soft())
                .text_size(px(ts::SMALL))
                .text_color(colors::text())
                .child(div().pt(px(2.)).child(icons::error().size(px(14.)).text_color(colors::error())))
                .child(
                    gpui_kit::component::v_flex()
                        .flex_1()
                        .min_w_0()
                        .children(text.lines().enumerate().map(|(i, l)| {
                            div()
                                .when(i > 0, |d| d.font_family(crate::fonts::mono()).text_color(colors::text_soft()))
                                .child(l.to_string())
                        })),
                )
                .child(
                    button("struct-error-close")
                        .ghost()
                        .xsmall()
                        .icon(icons::close())
                        .tooltip("Hide")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.alter_error = None;
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }
}
