//! Editing rows in the results grid (DB-2), the workspace side: whether a
//! result can be edited, the cell editor, the changes bar and Save.

use std::sync::Arc;

use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::*;
use olv_core::{Engine, Environment};
use olv_drivers::{CollectSink, DriverError, TableKind, TableRef, Value};

use super::{
    button, mod_key, ButtonOff as _, ConfirmAction, ConnState, Level, LogEntry, RunState, Workspace,
};
use crate::colors;
use crate::colors::type_scale as ts;
use crate::grid_edit::{parse_input, EditCol, EditState, Planned};
use crate::icons;
use crate::io;

/// The small editor that opens over a cell.
pub(crate) struct CellEditor {
    /// Data row and column in the result.
    pub(crate) row: usize,
    pub(crate) col: usize,
    pub(crate) input: Entity<InputState>,
    pub(crate) at: Point<Pixels>,
    pub(crate) error: Option<String>,
    _sub: Subscription,
}

impl Workspace {
    /// After a SELECT: can its rows be edited here? Sets the grid's edit
    /// state, or a reason in words for the footer.
    pub(super) fn check_editable(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        self.doc.edit_note = None;
        let Some(config) = self.active_config().cloned() else { return };
        let columns: Vec<String> = {
            let d = self.doc.table.read(cx).delegate();
            if d.result.columns.is_empty() {
                return;
            }
            d.result.columns.iter().map(|c| c.name.clone()).collect()
        };
        let why = if config.is_read_only() {
            Some(format!("{} is read-only", config.name))
        } else {
            match config.engine {
                Engine::ClickHouse => Some("ClickHouse rows are not edited here".into()),
                Engine::Databricks | Engine::MongoDb | Engine::Ssh => {
                    Some(format!("{} rows are not edited here", config.engine.label()))
                }
                _ => None,
            }
        };
        if let Some(why) = why {
            self.doc.edit_note = Some(why);
            return;
        }
        let source = match olv_sql::edit_source(&sql) {
            Ok(s) => s,
            Err(e) => {
                self.doc.edit_note = Some(e.message().to_string());
                return;
            }
        };
        let ConnState::Connected { session, .. } = &self.doc.conn else { return };
        let session = session.clone();
        let name = source.parts.last().cloned().unwrap_or_default();
        let schema = (source.parts.len() > 1).then(|| source.parts[source.parts.len() - 2].clone());
        // The catalog's own spelling, when the side tree knows the table.
        let tref = self
            .doc
            .tables
            .iter()
            .find(|t| {
                t.name.eq_ignore_ascii_case(&name)
                    && schema
                        .as_ref()
                        .is_none_or(|s| t.schema.as_ref().is_some_and(|ts| ts.eq_ignore_ascii_case(s)))
            })
            .cloned()
            .unwrap_or(TableRef {
                schema,
                name: name.clone(),
                kind: TableKind::Table,
            });
        if tref.kind != TableKind::Table {
            self.doc.edit_note = Some(format!("{name} is a view"));
            return;
        }
        let doc_id = self.doc.id();
        let engine = config.engine;
        let pending = io::spawn(async move {
            let mut s = session.lock().await;
            s.describe_table(&tref).await
        });
        cx.spawn_in(window, async move |this, cx| {
            let executor = cx.background_executor().clone();
            let detail = pending.wait(&executor).await.map_err(DriverError::query).and_then(|r| r);
            let _ = this.update(cx, |this, cx| {
                this.in_doc(doc_id, |this| {
                    // Another run since: its own check decides.
                    if this.doc.result_sql.as_deref() != Some(sql.as_str()) {
                        return;
                    }
                    let detail = match detail {
                        Ok(d) => d,
                        Err(_) => {
                            this.doc.edit_note = Some(format!("could not read the columns of {name}"));
                            cx.notify();
                            return;
                        }
                    };
                    let cols: Vec<Option<EditCol>> = columns
                        .iter()
                        .map(|rc| {
                            detail
                                .columns
                                .iter()
                                .find(|c| c.name.eq_ignore_ascii_case(rc))
                                .map(|c| EditCol {
                                    name: c.name.clone(),
                                    numeric: olv_drivers::is_numeric_type(&c.data_type),
                                    nullable: c.nullable,
                                })
                        })
                        .collect();
                    let find = |n: &str| {
                        cols.iter()
                            .position(|c| c.as_ref().is_some_and(|c| c.name.eq_ignore_ascii_case(n)))
                    };
                    // The primary key; else a unique index on not-null columns.
                    let pk: Vec<&str> = detail
                        .columns
                        .iter()
                        .filter(|c| c.primary_key)
                        .map(|c| c.name.as_str())
                        .collect();
                    let unique = detail.indexes.iter().find(|i| {
                        i.unique
                            && i.columns.iter().all(|n| {
                                detail.columns.iter().any(|c| c.name == *n && !c.nullable)
                            })
                    });
                    let key_names: Vec<String> = if !pk.is_empty() {
                        pk.iter().map(|s| s.to_string()).collect()
                    } else if let Some(u) = unique {
                        u.columns.clone()
                    } else {
                        this.doc.edit_note = Some(format!("{name} has no primary key"));
                        cx.notify();
                        return;
                    };
                    let key: Option<Vec<usize>> = key_names.iter().map(|n| find(n)).collect();
                    let Some(key) = key else {
                        this.doc.edit_note =
                            Some(format!("its key ({}) is not in the result", key_names.join(", ")));
                        cx.notify();
                        return;
                    };
                    let state = EditState::new(source.text.clone(), name.clone(), engine, cols, key);
                    this.doc.table.update(cx, |t, cx| {
                        t.delegate_mut().edit = Some(state);
                        cx.notify();
                    });
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Edits waiting to be saved in this tab's grid.
    pub(super) fn pending_edits(&self, cx: &App) -> usize {
        self.doc
            .table
            .read(cx)
            .delegate()
            .edit
            .as_ref()
            .map_or(0, EditState::pending)
    }

    /// Whether data column `c` of the grid can be edited.
    pub(super) fn can_edit(&self, c: usize, cx: &App) -> bool {
        self.doc
            .table
            .read(cx)
            .delegate()
            .edit
            .as_ref()
            .is_some_and(|e| e.locked(c).is_none())
    }

    /// Opens the editor over cell (`shown` row on screen, data column `c`).
    pub(crate) fn open_cell_editor(
        &mut self,
        shown: usize,
        c: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (row, text) = {
            let d = self.doc.table.read(cx).delegate();
            let Some(r) = d.data_row(shown) else { return };
            let text = match d.result.value(r, c) {
                Some(Value::Null) | None => String::new(),
                Some(v) => v.to_string(),
            };
            (r, text)
        };
        if d_is_deleted(self, row, cx) {
            self.note("This row will be deleted: keep it first to edit it.", window, cx);
            return;
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Empty text (NULL has its own button)")
                .default_value(text)
        });
        let sub = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                this.apply_cell_editor(window, cx);
            }
        });
        input.update(cx, |s, cx| {
            s.focus(window, cx);
            s.select_all(window, cx);
        });
        self.cell_editor = Some(CellEditor {
            row,
            col: c,
            input,
            at: window.mouse_position(),
            error: None,
            _sub: sub,
        });
        cx.notify();
    }

    pub(crate) fn close_cell_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cell_editor.take().is_some() {
            let focus = self.doc.table.focus_handle(cx);
            focus.focus(window, cx);
            cx.notify();
        }
    }

    /// Enter in the cell editor: the typed text goes into the cell.
    pub(crate) fn apply_cell_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ed) = self.cell_editor.as_ref() else { return };
        let (row, col) = (ed.row, ed.col);
        let text = ed.input.read(cx).value().to_string();
        let parsed = {
            let d = self.doc.table.read(cx).delegate();
            let Some(Some(info)) = d.edit.as_ref().and_then(|e| e.cols.get(col)) else { return };
            parse_input(&text, info)
        };
        match parsed {
            Ok(v) => {
                self.set_cell(row, col, v, cx);
                self.close_cell_editor(window, cx);
            }
            Err(e) => {
                if let Some(ed) = self.cell_editor.as_mut() {
                    ed.error = Some(e);
                }
                cx.notify();
            }
        }
    }

    /// Puts a value in a cell (data row and column).
    pub(crate) fn set_cell(&mut self, row: usize, col: usize, v: Value, cx: &mut Context<Self>) {
        self.doc.table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            if let Some(mut e) = d.edit.take() {
                e.set(Arc::make_mut(&mut d.result.rows).as_mut_slice(), row, col, v);
                d.edit = Some(e);
            }
            cx.notify();
        });
        cx.notify();
    }

    /// Set NULL from the cell editor or the cell menu.
    pub(crate) fn set_cell_null(&mut self, shown: usize, c: usize, window: &mut Window, cx: &mut Context<Self>) {
        let row = self.doc.table.read(cx).delegate().data_row(shown);
        let nullable = self
            .doc
            .table
            .read(cx)
            .delegate()
            .edit
            .as_ref()
            .and_then(|e| e.cols.get(c).cloned().flatten())
            .map(|c| (c.nullable, c.name));
        match (row, nullable) {
            (Some(r), Some((true, _))) => {
                self.set_cell(r, c, Value::Null, cx);
                self.close_cell_editor(window, cx);
            }
            (_, Some((false, name))) => {
                let msg = format!("{name} cannot be NULL.");
                match self.cell_editor.as_mut() {
                    Some(ed) => ed.error = Some(msg),
                    None => self.note(msg, window, cx),
                }
                cx.notify();
            }
            _ => {}
        }
    }

    /// Marks the row for deletion on Save, or keeps it again.
    pub(crate) fn toggle_delete_row(&mut self, shown: usize, cx: &mut Context<Self>) {
        self.doc.table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            let Some(r) = d.data_row(shown) else { return };
            if let Some(e) = d.edit.as_mut() {
                e.toggle_delete(r);
            }
            cx.notify();
        });
        cx.notify();
    }

    /// A new empty row at the end of the grid, its first cell open to type.
    pub(crate) fn add_grid_row(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let shown = self.doc.table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            let width = d.result.columns.len();
            let mut e = d.edit.take()?;
            let r = e.add_row(Arc::make_mut(&mut d.result.rows), width);
            d.edit = Some(e);
            if let Some(v) = d.view.as_mut() {
                Arc::make_mut(v).push(r as u32);
            }
            let shown = d.shown() - 1;
            t.refresh(cx);
            t.scroll_to_row(shown, cx);
            Some(shown)
        });
        if let Some(shown) = shown {
            let first = (0..self.doc.table.read(cx).delegate().result.columns.len())
                .find(|&c| self.can_edit(c, cx));
            self.doc.table.update(cx, |t, cx| {
                t.set_selected_cell(shown, crate::grid::grid_col(first.unwrap_or(0)), cx)
            });
        }
        cx.notify();
    }

    /// Puts every cell back as loaded.
    pub(crate) fn discard_edits(&mut self, cx: &mut Context<Self>) {
        self.doc.table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            if let Some(mut e) = d.edit.take() {
                let had_rows = !e.added.is_empty();
                e.discard(Arc::make_mut(&mut d.result.rows));
                d.edit = Some(e);
                if had_rows {
                    d.view = None;
                    d.sort = None;
                    d.filter = None;
                }
            }
            t.refresh(cx);
        });
        self.refresh_view(cx);
        cx.notify();
    }

    fn planned(&self, cx: &App) -> Result<Vec<Planned>, String> {
        let d = self.doc.table.read(cx).delegate();
        match d.edit.as_ref() {
            Some(e) => e.statements(&d.result.rows),
            None => Ok(Vec::new()),
        }
    }

    /// Preview SQL: the statements Save will run, with Save right there.
    pub(crate) fn preview_edits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let planned = match self.planned(cx) {
            Ok(p) if !p.is_empty() => p,
            Ok(_) => return,
            Err(e) => {
                self.info(Level::Error, format!("Cannot save: {e}"));
                cx.notify();
                return;
            }
        };
        let prod = self
            .active_config()
            .is_some_and(|c| c.environment == Environment::Prod);
        let label = self
            .doc
            .table
            .read(cx)
            .delegate()
            .edit
            .as_ref()
            .map(|e| e.label.clone())
            .unwrap_or_default();
        let n = planned.len();
        let sql = planned.iter().map(|p| format!("{};", p.sql)).collect::<Vec<_>>().join("\n");
        self.ask(
            if prod {
                format!("Save {n} change{} to {label} on Prod?", plural(n))
            } else {
                format!("Save {n} change{} to {label}?", plural(n))
            },
            sql,
            "Save",
            ConfirmAction::SaveEdits,
            window,
            cx,
        );
    }

    /// Save: Prod always shows the SQL first; elsewhere it runs now.
    pub(crate) fn save_edits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prod = self
            .active_config()
            .is_some_and(|c| c.environment == Environment::Prod);
        if prod {
            self.preview_edits(window, cx);
        } else {
            self.run_save(window, cx);
        }
    }

    /// Runs the statements in one transaction (or in the tab's open one in
    /// manual-commit mode). A row that changed meanwhile stops it all.
    pub(crate) fn run_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let planned = match self.planned(cx) {
            Ok(p) if !p.is_empty() => p,
            Ok(_) => return,
            Err(e) => {
                self.info(Level::Error, format!("Cannot save: {e}"));
                cx.notify();
                return;
            }
        };
        if matches!(self.doc.run, RunState::Running { .. }) || self.doc.saving {
            self.note("Wait for the running statement to finish.", window, cx);
            return;
        }
        let ConnState::Connected { session, .. } = &self.doc.conn else {
            self.note("Not connected: connect to save.", window, cx);
            return;
        };
        let session = session.clone();
        let in_tx = self.doc.tx_open;
        let has_tx = self.active_config().is_some_and(|c| c.engine.has_transactions());
        let connection = self.active_config().map(|c| c.name.clone()).unwrap_or_default();
        let doc_id = self.doc.id();
        self.doc.saving = true;
        self.doc.more = false;
        cx.notify();
        let stmts = planned.clone();
        let pending = io::spawn(async move {
            let mut s = session.lock().await;
            let own_tx = has_tx && !in_tx;
            if own_tx {
                s.begin().await?;
            }
            for (i, p) in stmts.iter().enumerate() {
                let mut sink = CollectSink::default();
                // Inside the user's own transaction, a statement that fails
                // its check is undone alone where the engine can (PostgreSQL).
                let guarded = in_tx && s.statement_guard().await;
                let res = s.execute(&p.sql, &mut sink).await;
                let fail = match res {
                    Err(e) => Some(e.message),
                    Ok(sum) if p.one_row && sum.rows_affected == Some(0) => Some(
                        "this row was changed or deleted by someone else since it was loaded"
                            .to_string(),
                    ),
                    // A change meant for one row that touched more is undone:
                    // the key did not find one row after all.
                    Ok(sum) if p.one_row && sum.rows_affected.is_some_and(|n| n > 1) => {
                        let n = sum.rows_affected.unwrap_or_default();
                        Some(if in_tx && !guarded {
                            format!(
                                "it changed {n} rows, not one, inside your open transaction: \
                                 Roll back to undo it"
                            )
                        } else {
                            format!("it would change {n} rows, not one, so nothing was saved")
                        })
                    }
                    Ok(_) => None,
                };
                if guarded {
                    s.statement_guard_end(fail.is_none()).await;
                }
                if let Some(why) = fail {
                    if own_tx {
                        let _ = s.rollback().await;
                    }
                    return Ok::<_, DriverError>(Err((i, why)));
                }
            }
            if own_tx {
                s.commit().await?;
            }
            Ok(Ok(()))
        });
        cx.spawn_in(window, async move |this, cx| {
            let executor = cx.background_executor().clone();
            let result = pending
                .wait(&executor)
                .await
                .map_err(DriverError::query)
                .and_then(|r| r);
            let _ = this.update(cx, |this, cx| {
                this.in_doc(doc_id, |this| {
                    this.doc.saving = false;
                    let n = planned.len();
                    match result {
                        Ok(Ok(())) => {
                            for p in &planned {
                                this.doc.log.push(LogEntry {
                                    sql: p.sql.clone(),
                                    connection: connection.clone(),
                                    ok: true,
                                    detail: "Saved from the grid".into(),
                                });
                            }
                            this.doc.table.update(cx, |t, cx| {
                                let d = t.delegate_mut();
                                if let Some(mut e) = d.edit.take() {
                                    e.saved(Arc::make_mut(&mut d.result.rows));
                                    d.edit = Some(e);
                                }
                                t.refresh(cx);
                            });
                            this.refresh_view(cx);
                            if in_tx {
                                this.doc.tx_statements += n;
                                this.info(
                                    Level::Info,
                                    format!(
                                        "Saved {n} change{} in the open transaction: commit to keep {}.",
                                        plural(n),
                                        if n == 1 { "it" } else { "them" }
                                    ),
                                );
                            } else {
                                this.info(Level::Info, format!("Saved {n} change{}.", plural(n)));
                            }
                        }
                        Ok(Err((i, why))) => {
                            let sql = planned.get(i).map(|p| p.sql.clone()).unwrap_or_default();
                            this.doc.log.push(LogEntry {
                                sql: sql.clone(),
                                connection: connection.clone(),
                                ok: false,
                                detail: why.clone(),
                            });
                            this.info(
                                Level::Error,
                                format!(
                                    "Nothing was saved: {why}. Your edits are still here.\n{sql}"
                                ),
                            );
                            this.doc.output_tab = super::OutputTab::Messages;
                        }
                        Err(e) => {
                            this.info(
                                Level::Error,
                                format!("Nothing was saved: {}. Your edits are still here.", e.message),
                            );
                            this.doc.output_tab = super::OutputTab::Messages;
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// The footer's right side while edits wait: count, Preview SQL,
    /// Discard, Save.
    pub(super) fn render_changes_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let n = self.pending_edits(cx);
        if n == 0 {
            return None;
        }
        let m = mod_key();
        let label = self
            .doc
            .table
            .read(cx)
            .delegate()
            .edit
            .as_ref()
            .map(|e| e.label.clone())
            .unwrap_or_default();
        let saving = self.doc.saving;
        Some(
            h_flex()
                .debug_selector(|| "changes-bar".into())
                .ml_auto()
                .h_full()
                .flex_shrink_0()
                .gap_1()
                .child(
                    h_flex()
                        .debug_selector(|| "changes-count".into())
                        .h(px(20.))
                        .px(px(6.))
                        .gap_1()
                        .rounded(px(4.))
                        .bg(colors::warn_soft())
                        .text_size(px(ts::SMALL))
                        .text_color(colors::text())
                        .child(icons::edit().size(px(12.)).text_color(colors::warn()))
                        .child(format!("{n} unsaved change{} to {label}", plural(n))),
                )
                .child(
                    button("edits-preview")
                        .debug_selector(|| "edits-preview".into())
                        .ghost()
                        .xsmall()
                        .label("Preview SQL")
                        .tooltip("The statements Save runs")
                        .on_click(cx.listener(|this, _, w, cx| this.preview_edits(w, cx))),
                )
                .child(
                    button("edits-discard")
                        .debug_selector(|| "edits-discard".into())
                        .ghost()
                        .xsmall()
                        .label("Discard")
                        .tooltip("Put every cell back as it was loaded")
                        .on_click(cx.listener(|this, _, _, cx| this.discard_edits(cx))),
                )
                .child(
                    button("edits-save")
                        .debug_selector(|| "edits-save".into())
                        .primary()
                        .xsmall()
                        .label(if saving { "Saving…" } else { "Save" })
                        .off(saving)
                        .tooltip(format!("Save in one transaction ({m}+S)"))
                        .on_click(cx.listener(|this, _, w, cx| this.save_edits(w, cx))),
                )
                .into_any_element(),
        )
    }

    /// The cell editor, floating where the cell was double-clicked.
    pub(super) fn render_cell_editor(&self, ed: &CellEditor, cx: &mut Context<Self>) -> AnyElement {
        let d = self.doc.table.read(cx).delegate();
        let col = d.result.columns.get(ed.col);
        let name = col.map(|c| c.name.clone()).unwrap_or_default();
        let ty = col.map(|c| c.type_name.clone()).unwrap_or_default();
        let nullable = d
            .edit
            .as_ref()
            .and_then(|e| e.cols.get(ed.col).cloned().flatten())
            .is_some_and(|c| c.nullable);
        let shown = d.view.as_ref().map_or(Some(ed.row), |v| v.iter().position(|&r| r as usize == ed.row));
        let col_ix = ed.col;
        deferred(
            anchored()
                .position(ed.at)
                .snap_to_window_with_margin(px(8.))
                .child(
                    v_flex()
                        .id("cell-editor")
                        .debug_selector(|| "cell-editor".into())
                        .key_context("CellEditor")
                        .on_action(cx.listener(|this, _: &super::PaletteClose, w, cx| {
                            this.close_cell_editor(w, cx)
                        }))
                        .on_mouse_down_out(cx.listener(|this, _, w, cx| this.close_cell_editor(w, cx)))
                        .w(px(340.))
                        .p_2()
                        .gap_2()
                        .rounded(px(8.))
                        .border_1()
                        .border_color(colors::border())
                        .bg(colors::bg_elevated())
                        .shadow_lg()
                        .child(
                            h_flex()
                                .gap_2()
                                .text_size(px(ts::SMALL))
                                .child(div().text_color(colors::text()).child(name))
                                .child(div().text_color(colors::text_muted()).child(ty)),
                        )
                        .child(Input::new(&ed.input).small())
                        .when_some(ed.error.clone(), |d, e| {
                            d.child(
                                h_flex()
                                    .gap_1()
                                    .text_size(px(ts::SMALL))
                                    .text_color(colors::error_text())
                                    .child(icons::error().size(px(13.)))
                                    .child(e),
                            )
                        })
                        .child(
                            h_flex()
                                .gap_1()
                                .child(
                                    button("cell-set-null")
                                        .debug_selector(|| "cell-set-null".into())
                                        .ghost()
                                        .xsmall()
                                        .label("Set NULL")
                                        .off(!nullable)
                                        .tooltip(if nullable {
                                            "No value at all (not empty text)"
                                        } else {
                                            "This column cannot be NULL"
                                        })
                                        .on_click(cx.listener(move |this, _, w, cx| {
                                            if let Some(s) = shown {
                                                this.set_cell_null(s, col_ix, w, cx)
                                            }
                                        })),
                                )
                                .child(div().flex_1())
                                .child(
                                    div()
                                        .text_size(px(ts::SMALL))
                                        .text_color(colors::text_muted())
                                        .child("Enter to set · Esc to cancel"),
                                ),
                        ),
                ),
        )
        .with_priority(2)
        .into_any_element()
    }
}

fn d_is_deleted(ws: &Workspace, row: usize, cx: &App) -> bool {
    ws.doc
        .table
        .read(cx)
        .delegate()
        .edit
        .as_ref()
        .is_some_and(|e| e.deleted.contains(&row))
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}
