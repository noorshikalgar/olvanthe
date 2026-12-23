//! Workspaces in the app: the top bar menu (switch, new, rename, delete)
//! and its dialog. A workspace is its own set of connections, tunnels, open
//! tabs and history (olv_core::Workspaces); switching rebuilds the window's
//! state from that workspace's folder.

use gpui_kit::component::button::ButtonVariants;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::{h_flex, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::*;
use olv_core::{ConnectionStore, Workspaces};

use super::pages::TunnelRun;
use super::{
    button, colors, dialog_box, dialog_field, dialog_footer, dialog_header, dialog_scrim, icons,
    ts, ConfirmAction, ConnDialogClose, ConnDialogSubmit, Level, MainTab, TermInfo, Workspace,
    MENU_MIN_W,
};
use crate::terminal_view::TerminalView;

/// What keeps running of a workspace while another one is shown: its
/// terminal tabs (shells, SSH sessions, database shells with their port
/// forwards) and its open tunnels. Like Windows Terminal keeping a window's
/// tabs alive, nothing here is closed by switching away.
#[derive(Default)]
pub(super) struct Away {
    pub(super) terms: Vec<(Entity<TerminalView>, TermInfo)>,
    /// The terminal that was in front, to bring it to the front again.
    pub(super) front: Option<EntityId>,
    pub(super) tunnels: std::collections::HashMap<uuid::Uuid, TunnelRun>,
}

/// "2 terminals and 1 tunnel" (None when there is neither).
pub(crate) fn live_text(terms: usize, tunnels: usize) -> Option<String> {
    let mut parts = Vec::new();
    match terms {
        0 => {}
        1 => parts.push("1 terminal".to_string()),
        n => parts.push(format!("{n} terminals")),
    }
    match tunnels {
        0 => {}
        1 => parts.push("1 tunnel".to_string()),
        n => parts.push(format!("{n} tunnels")),
    }
    (!parts.is_empty()).then(|| parts.join(" and "))
}

/// New workspace, or renaming one (by id).
pub(crate) struct WorkspaceForm {
    pub(crate) rename: Option<String>,
    pub(crate) name: Entity<InputState>,
    pub(crate) error: Option<String>,
    focus: FocusHandle,
    before: Option<FocusHandle>,
}

impl Workspace {
    /// "/ Client Acme ⌄" in the top bar: opens the workspace menu.
    pub(super) fn render_workspace_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let current = self.workspaces.current();
        let root = self.workspaces.root().to_path_buf();
        let ws = cx.entity().downgrade();
        // What runs where, shown next to each workspace in the menu.
        let mut running: std::collections::HashMap<String, usize> = self
            .away
            .iter()
            .map(|(id, a)| (id.clone(), a.terms.len() + a.tunnels.len()))
            .collect();
        running.insert(
            current.id.clone(),
            self.live_counts().0 + self.live_counts().1,
        );
        button("workspace-menu")
            .debug_selector(|| "workspace-menu".into())
            .ghost()
            .small()
            .child(
                h_flex()
                    .gap_1p5()
                    .text_size(px(ts::BODY))
                    .text_color(colors::text_muted())
                    .child("/")
                    // Long names are cut so the command field keeps its place.
                    .child(
                        div()
                            .max_w(px(220.))
                            .truncate()
                            .text_color(colors::text_soft())
                            .child(current.name.clone()),
                    )
                    .child(icons::chevron_down().size(px(12.))),
            )
            .tooltip(format!(
                "{} \u{b7} switch workspace (each has its own connections, tunnels, tabs and history)",
                current.name
            ))
            .dropdown_menu(move |menu, window, cx| {
                // The kit's height for a scrollable menu: half the window,
                // at most 450 px.
                let menu_h = (f32::from(window.viewport_size().height) * 0.5)
                    .min(f32::from(rems(28.125).to_pixels(window.rem_size())));
                // Scrolls past half the window, however many there are.
                let mut menu = crate::menu_state::track_menu(menu, cx)
                    .min_w(px(MENU_MIN_W + 60.))
                    .max_w(px(420.))
                    .label("Switch workspace");
                // Read fresh when opened, so counts are current.
                let list = Workspaces::load(&root);
                // A scroll area only for a long list (a short one slid).
                menu = menu.scrollable(list.all().len() > super::MENU_SCROLL_FROM);
                let now = list.current().id;
                for (row, w) in list.all().iter().enumerate() {
                    let count = list.connection_count(&w.id);
                    let live = running.get(&w.id).copied().unwrap_or(0);
                    let (name, id) = (w.name.clone(), w.id.clone());
                    let on = w.id == now;
                    let ws = ws.clone();
                    menu = menu.item(
                        PopupMenuItem::element(move |_, _| {
                            h_flex()
                                .w_full()
                                .gap_4()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .max_w(px(230.))
                                        .truncate()
                                        .child(name.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(ts::SMALL))
                                        .text_color(colors::text_muted())
                                        .child(match count {
                                            1 => "1 connection".to_string(),
                                            n => format!("{n} connections"),
                                        }),
                                )
                                // Terminals and tunnels still running there.
                                .when(live > 0, |d| {
                                    d.child(
                                        h_flex()
                                            .id(SharedString::from(format!("ws-live-{row}")))
                                            .debug_selector(move || format!("ws-live-{row}"))
                                            .gap_1()
                                            .text_size(px(ts::SMALL))
                                            .text_color(colors::ok_text())
                                            .child(icons::terminal().size(px(12.)))
                                            .child(format!("{live} running")),
                                    )
                                })
                                // The one in use: an accent tick, after the count.
                                .child(
                                    div().w(px(14.)).flex_none().when(on, |d| {
                                        d.child(
                                            icons::ok_check()
                                                .size(px(14.))
                                                .text_color(colors::accent()),
                                        )
                                    }),
                                )
                        })
                        .icon(icons::in_menu(icons::workspace()))
                        // Lets the menu open scrolled to the one in use, but
                        // only when it would be out of sight: the kit scrolls
                        // it to the top a frame after opening, which reads as
                        // the menu jumping up. Our own icon takes the kit's
                        // check slot; the tick is ours.
                        .checked(on && below_fold(row, menu_h))
                        .on_click(move |_, window, cx| {
                            let id = id.clone();
                            let _ = ws.update(cx, |this, cx| {
                                this.request_switch_workspace(&id, window, cx)
                            });
                        }),
                    );
                }
                let current = list.current();
                let (w1, w2, w3) = (ws.clone(), ws.clone(), ws.clone());
                let (rid, did) = (current.id.clone(), current.id.clone());
                menu = menu
                    .separator()
                    .item(
                        PopupMenuItem::new("New workspace…")
                            .icon(icons::in_menu(icons::plus()))
                            .on_click(move |_, window, cx| {
                                let _ =
                                    w1.update(cx, |this, cx| this.open_workspace_form(None, window, cx));
                            }),
                    )
                    .item(
                        PopupMenuItem::new(format!("Rename \"{}\"…", short(&current.name)))
                            .icon(icons::in_menu(icons::edit()))
                            .on_click(move |_, window, cx| {
                                let id = rid.clone();
                                let _ = w2.update(cx, |this, cx| {
                                    this.open_workspace_form(Some(id), window, cx)
                                });
                            }),
                    );
                if !current.is_default() {
                    menu = menu.item(
                        PopupMenuItem::new(format!("Delete \"{}\"…", short(&current.name)))
                            .icon(icons::in_menu(icons::delete()))
                            .on_click(move |_, window, cx| {
                                let id = did.clone();
                                let _ = w3.update(cx, |this, cx| {
                                    this.ask_delete_workspace(&id, window, cx)
                                });
                            }),
                    );
                }
                menu
            })
    }

    pub(crate) fn open_workspace_form(
        &mut self,
        rename: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let before = window.focused(cx);
        let value = rename
            .as_deref()
            .and_then(|id| self.workspaces.get(id))
            .map(|w| w.name)
            .unwrap_or_default();
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Client Acme")
                .default_value(value)
        });
        name.update(cx, |i, cx| i.focus(window, cx));
        self.ws_form = Some(WorkspaceForm {
            rename,
            name,
            error: None,
            focus: cx.focus_handle(),
            before,
        });
        cx.notify();
    }

    pub(crate) fn close_workspace_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(f) = self.ws_form.take() {
            if let Some(h) = f.before {
                h.focus(window, cx);
            }
        }
        cx.notify();
    }

    /// Creates (then switches to) or renames, keeping the dialog open with
    /// the reason when the name will not do.
    pub(crate) fn save_workspace_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = &self.ws_form else { return };
        let name = f.name.read(cx).value().to_string();
        let rename = f.rename.clone();
        let result = match &rename {
            Some(id) => self.workspaces.rename(id, &name).map(|_| None),
            None => self.workspaces.create(&name).map(Some),
        };
        match result {
            Err(e) => {
                if let Some(f) = &mut self.ws_form {
                    f.error = Some(e.to_string());
                }
                cx.notify();
            }
            Ok(made) => {
                self.ws_form = None;
                match made {
                    Some(w) => self.request_switch_workspace(&w.id, window, cx),
                    None => {
                        self.note("Workspace renamed", window, cx);
                        self.focus_editor_now(window, cx);
                    }
                }
                cx.notify();
            }
        }
    }

    /// What a switch would close, in words; `None` when nothing is running.
    fn running_summary(&self) -> Option<String> {
        let queries = std::iter::once(&self.doc)
            .chain(&self.parked)
            .filter(|d| matches!(d.run, super::RunState::Running { .. }))
            .count();
        let mut parts = Vec::new();
        if queries > 0 {
            parts.push(if queries == 1 {
                "stops 1 running query".to_string()
            } else {
                format!("stops {queries} running queries")
            });
        }
        if self.export_job.is_some() {
            parts.push("stops the export".to_string());
        }
        (!parts.is_empty()).then(|| parts.join(" and "))
    }

    /// Terminal tabs and open tunnels of the workspace shown now.
    pub(crate) fn live_counts(&self) -> (usize, usize) {
        let terms = self
            .tabs
            .iter()
            .filter(|t| matches!(t, MainTab::Terminal(_)))
            .count();
        let tunnels = self
            .tunnel_runs
            .values()
            .filter(|r| matches!(r, TunnelRun::Open(_)))
            .count();
        (terms, tunnels)
    }

    /// Switches now, or first asks when a query or an export would stop.
    /// Terminals and tunnels keep running.
    pub(crate) fn request_switch_workspace(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if id == self.workspaces.current().id {
            return;
        }
        let Some(to) = self.workspaces.get(id) else {
            return;
        };
        match self.running_summary() {
            Some(what) => self.ask(
                format!("Switch to \"{}\"?", to.name),
                format!(
                    "Switching {what}. SQL tabs, terminals and tunnels are kept and come back when you return to this workspace."
                ),
                "Switch",
                ConfirmAction::SwitchWorkspace(id.to_string()),
                window,
                cx,
            ),
            None => self.switch_workspace(id, window, cx),
        }
    }

    /// Saves this workspace's tabs, then loads the other one's connections,
    /// tunnels, tabs and history in place of these. Refused while a
    /// transaction is open, as disconnecting is.
    pub(crate) fn switch_workspace(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(busy) = std::iter::once(&self.doc)
            .chain(&self.parked)
            .find(|d| d.tx_open)
        {
            let title = busy.title.clone();
            self.info(
                Level::Warning,
                format!("Commit or roll back the open transaction in {title} before switching workspace."),
            );
            self.doc.output_tab = super::OutputTab::Messages;
            cx.notify();
            return;
        }
        let Some(to) = self.workspaces.get(id) else {
            return;
        };
        let from = self.workspaces.current();
        let store = match ConnectionStore::load(self.workspaces.connections_path(id)) {
            Ok(s) => s,
            Err(e) => {
                self.info(Level::Error, format!("Could not open {}: {e}", to.name));
                cx.notify();
                return;
            }
        };
        if let Err(e) = self.workspaces.set_current(id) {
            self.info(Level::Error, format!("Could not switch workspace: {e}"));
            cx.notify();
            return;
        }
        self.save_session(cx);
        // Terminals and open tunnels keep running, set aside until this
        // workspace is shown again.
        let mut away = std::mem::take(&mut self.away);
        let leaving = self.park_live(cx);
        let left = live_text(leaving.terms.len(), leaving.tunnels.len());
        if left.is_some() {
            away.insert(from.id.clone(), leaving);
        }
        let root = self.workspaces.root().to_path_buf();
        let mut fresh = Self::with_store_at(store, self.secrets.clone(), root, window, cx);
        let back = away.remove(id);
        fresh.away = away;
        // The rest of the old workspace (connections, queries, tasks) is
        // dropped with it.
        *self = fresh;
        let note = match (&back, left) {
            (Some(b), _) => format!(
                "Switched to {}. {} still running.",
                to.name,
                live_text(b.terms.len(), b.tunnels.len()).unwrap_or_default()
            ),
            (None, Some(left)) => {
                let verb = if left.starts_with("1 ") && !left.contains(" and ") {
                    "keeps"
                } else {
                    "keep"
                };
                format!(
                    "Switched to {}. {left} {verb} running in {}.",
                    to.name, from.name
                )
            }
            (None, None) => format!("Switched to {}", to.name),
        };
        let front = back.and_then(|b| self.unpark_live(b));
        self.note(note, window, cx);
        match front {
            Some(ix) => self.activate_tab(ix, window, cx),
            None => self.focus_editor_now(window, cx),
        }
        cx.notify();
    }

    pub(crate) fn ask_delete_workspace(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(w) = self.workspaces.get(id) else {
            return;
        };
        if w.is_default() {
            return;
        }
        let n = self.workspaces.connection_count(id);
        let what = match n {
            0 => "Its tunnels, saved tabs and history".to_string(),
            1 => {
                "Its 1 connection (and its saved password), tunnels, saved tabs and history".into()
            }
            n => format!(
                "Its {n} connections (and their saved passwords), tunnels, saved tabs and history"
            ),
        };
        let back = self.workspaces.all()[0].name.clone();
        let current = self.workspaces.current().id == id;
        let (terms, tunnels) = if current {
            self.live_counts()
        } else {
            self.away
                .get(id)
                .map_or((0, 0), |a| (a.terms.len(), a.tunnels.len()))
        };
        let what = match live_text(terms, tunnels) {
            Some(live) => format!("{what} are deleted, and its {live} close."),
            None => format!("{what} are deleted."),
        };
        self.ask(
            format!("Delete workspace \"{}\"?", w.name),
            format!(
                "{what}{} It cannot be undone.",
                if current {
                    format!(" You go back to \"{back}\".")
                } else {
                    String::new()
                }
            ),
            "Delete",
            ConfirmAction::DeleteWorkspace(id.to_string()),
            window,
            cx,
        );
    }

    pub(crate) fn delete_workspace(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(w) = self.workspaces.get(id) else {
            return;
        };
        if self.workspaces.current().id == id {
            let home = self.workspaces.all()[0].id.clone();
            self.switch_workspace(&home, window, cx);
            if self.workspaces.current().id == id {
                return; // the switch was refused (open transaction)
            }
        }
        // Its terminals and tunnels, set aside by the switch, close now.
        self.away.remove(id);
        // Passwords live in the OS keychain by connection id: forget them too.
        if let Ok(store) = ConnectionStore::load(self.workspaces.connections_path(id)) {
            for c in store.all() {
                let _ = self.secrets.delete(c.id);
                let _ = self.secrets.delete(olv_core::key_passphrase_id(c.id));
            }
        }
        match self.workspaces.remove(id) {
            Ok(()) => self.note(format!("Deleted workspace {}", w.name), window, cx),
            Err(e) => self.info(Level::Error, format!("Could not delete {}: {e}", w.name)),
        }
        cx.notify();
    }

    /// Takes the terminal tabs and open tunnels out of this workspace, still
    /// running.
    fn park_live(&mut self, cx: &mut Context<Self>) -> Away {
        let front = match self.tabs.get(self.active_tab) {
            Some(MainTab::Terminal(t)) => Some(t.entity_id()),
            _ => None,
        };
        let mut terms = Vec::new();
        self.tabs.retain(|t| match t {
            MainTab::Terminal(v) => {
                let info = self.term_info.remove(&v.entity_id()).unwrap_or(TermInfo {
                    origin: super::TermOrigin::Shell,
                    pinned: false,
                    tunnel: None,
                });
                terms.push((v.clone(), info));
                false
            }
            MainTab::Query(_) | MainTab::Macro(_) => true,
            // It borrows a session of this workspace: it does not travel.
            MainTab::Details(_) => false,
        });
        self.active_tab = self.active_tab.min(self.tabs.len().saturating_sub(1));
        let tunnels = std::mem::take(&mut self.tunnel_runs)
            .into_iter()
            .filter(|(_, r)| matches!(r, TunnelRun::Open(_)))
            .collect();
        cx.notify();
        Away {
            terms,
            front,
            tunnels,
        }
    }

    /// Puts a workspace's running terminals and tunnels back; returns the
    /// tab index of the terminal that was in front, if one was.
    fn unpark_live(&mut self, away: Away) -> Option<usize> {
        let mut front = None;
        for (view, info) in away.terms {
            if Some(view.entity_id()) == away.front {
                front = Some(self.tabs.len());
            }
            self.term_info.insert(view.entity_id(), info);
            self.tabs.push(MainTab::Terminal(view));
        }
        // A tunnel the restored workspace would start on its own stays as
        // it was: the running one wins.
        for (id, run) in away.tunnels {
            self.tunnel_runs.insert(id, run);
        }
        front
    }

    fn focus_editor_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.doc.editor.update(cx, |e, cx| e.focus(window, cx));
    }

    pub(super) fn render_workspace_dialog(
        &self,
        f: &WorkspaceForm,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let new = f.rename.is_none();
        dialog_scrim("workspace-scrim").child(
            dialog_box("workspace-dialog", 440.)
                .key_context("WorkspaceDialog")
                .track_focus(&f.focus)
                .on_action(
                    cx.listener(|this, _: &ConnDialogClose, w, cx| this.close_workspace_form(w, cx)),
                )
                .on_action(
                    cx.listener(|this, _: &ConnDialogSubmit, w, cx| this.save_workspace_form(w, cx)),
                )
                .child(dialog_header(
                    if new { "New workspace" } else { "Rename workspace" },
                    "workspace-close",
                    cx.listener(|this, _, w, cx| this.close_workspace_form(w, cx)),
                ))
                .child(
                    div()
                        .p_4()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(dialog_field("Name", Input::new(&f.name).into_any_element()))
                        .when(new, |d| {
                            d.child(
                                div()
                                    .text_size(px(ts::SMALL))
                                    .text_color(colors::text_muted())
                                    .child(
                                        "A workspace has its own connections, tunnels, tabs and history. Theme and layout stay the same.",
                                    ),
                            )
                        }),
                )
                .child(
                    dialog_footer()
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1p5()
                                .text_size(px(ts::SMALL))
                                .text_color(colors::error_text())
                                .when_some(f.error.clone(), |d, e| {
                                    d.debug_selector(|| "workspace-error".into())
                                        .child(icons::error().size(px(14.)).flex_shrink_0())
                                        .child(div().min_w_0().child(e))
                                }),
                        )
                        .child(
                            button("workspace-cancel")
                                .debug_selector(|| "workspace-cancel".into())
                                .small()
                                .ghost()
                                .label("Cancel")
                                .tooltip("Close (Esc)")
                                .on_click(
                                    cx.listener(|this, _, w, cx| this.close_workspace_form(w, cx)),
                                ),
                        )
                        .child(
                            button("workspace-save")
                                .debug_selector(|| "workspace-save".into())
                                .small()
                                .primary()
                                .label(if new { "Create and switch" } else { "Rename" })
                                .tooltip("Enter")
                                .on_click(
                                    cx.listener(|this, _, w, cx| this.save_workspace_form(w, cx)),
                                ),
                        ),
                ),
        )
    }
}

/// A name cut for a menu label.
fn short(name: &str) -> String {
    const MAX: usize = 28;
    if name.chars().count() > MAX {
        format!(
            "{}…",
            name.chars().take(MAX - 1).collect::<String>().trim_end()
        )
    } else {
        name.to_string()
    }
}

/// Whether workspace row `row` (under the menu's heading) would be cut off
/// in a menu `menu_h` tall, with room to spare for taller rows.
pub(crate) fn below_fold(row: usize, menu_h: f32) -> bool {
    const ROW_H: f32 = 34.;
    (row as f32 + 2.) * ROW_H > menu_h - 8.
}
