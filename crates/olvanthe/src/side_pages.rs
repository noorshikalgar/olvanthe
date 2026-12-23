//! Sidebar pages opened from the rail (Terminal, Tunnels) and the Settings dialog.
//!
//! A child of `workspace`, so it reads the workspace's own fields. Every page
//! has the same frame: a title row with at most one action, then sections of
//! 32 px rows (icon, name, quiet detail on the right).

use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::button::ButtonVariants;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{ContextMenuExt, DropdownMenu, PopupMenuItem};
use gpui_kit::component::{h_flex, v_flex, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::*;
use olv_core::{Engine, ThemeChoice};

use super::{
    button, colors, commands, icons, mod_key, small_text, ts, ConnDialogClose, ConnDialogSubmit,
    ConnState, MainTab, NewConnection, NewTerminal, TermOrigin, Workspace,
};

/// The title row every page starts with.
pub(super) fn page_header(title: &'static str, action: Option<AnyElement>) -> impl IntoElement {
    h_flex()
        .h(px(40.))
        .flex_shrink_0()
        .pl_4()
        .pr_2()
        .child(
            div()
                .flex_1()
                .text_size(px(ts::BODY))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title),
        )
        .children(action)
}

/// A quiet label over a group of rows.
pub(super) fn section(label: impl Into<SharedString>) -> Div {
    h_flex()
        .h(px(28.))
        .mt_2()
        .px_2()
        .text_size(px(ts::SMALL))
        .font_weight(FontWeight::MEDIUM)
        .text_color(colors::text_muted())
        .child(label.into())
}

/// One clickable row: icon, name, detail on the right.
pub(super) fn row(
    id: impl Into<ElementId>,
    icon: Icon,
    name: impl Into<SharedString>,
    detail: Option<SharedString>,
    active: bool,
) -> Stateful<Div> {
    h_flex()
        .id(id.into())
        .h(px(32.))
        .px_2()
        .gap_2()
        .rounded(px(6.))
        .cursor_pointer()
        .text_size(px(ts::BODY))
        .group("row")
        .when(active, |d| d.bg(colors::accent_soft()))
        .when(!active, |d| d.hover(|d| d.bg(colors::bg_elevated())))
        .child(
            div()
                .flex_shrink_0()
                .text_color(colors::text_muted())
                .child(icon.size(px(14.))),
        )
        .child(div().flex_1().min_w_0().truncate().child(name.into()))
        .children(detail.map(|d| {
            div()
                .flex_shrink_0()
                .max_w(px(140.))
                .truncate()
                .text_size(px(ts::SMALL))
                .text_color(colors::text_muted())
                .child(d)
        }))
}

/// A choice in a list of options: name, one line on what it does, a check
/// on the current one.
fn choice(
    id: impl Into<ElementId>,
    name: &'static str,
    about: &'static str,
    current: bool,
) -> Stateful<Div> {
    h_flex()
        .id(id.into())
        .py(px(6.))
        .px_2()
        .gap_2()
        .rounded(px(6.))
        .cursor_pointer()
        .when(current, |d| d.bg(colors::accent_soft()))
        .when(!current, |d| d.hover(|d| d.bg(colors::bg_elevated())))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .text_size(px(ts::BODY))
                        .when(current, |d| d.font_weight(FontWeight::MEDIUM))
                        .child(name),
                )
                .child(small_text(about)),
        )
        .child(
            div()
                .w(px(16.))
                .flex_shrink_0()
                .text_color(colors::accent())
                .when(current, |d| d.child(icons::commit().size(px(14.)))),
        )
}

impl Workspace {
    // ---- Terminal -----------------------------------------------------------

    pub(super) fn render_terminal_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let m = mod_key();
        let mut list = v_flex().px_2().pb_3();

        // Open sessions, in tab order.
        list = list.child(section("Open"));
        let mut open = 0;
        for (ix, tab) in self.tabs.iter().enumerate() {
            let MainTab::Terminal(t) = tab else { continue };
            open += 1;
            let view = t.read(cx);
            let origin = self.term_info.get(&t.entity_id()).map(|i| &i.origin);
            let icon = match origin {
                Some(TermOrigin::Ssh(_)) => icons::server(),
                Some(TermOrigin::Cli(_)) => icons::database(),
                _ => icons::terminal(),
            };
            let exited = view.exited.map(|code| match code {
                Some(c) => format!("Exited ({c})"),
                None => "Exited".into(),
            });
            list = list.child(
                row(
                    ("term-open", ix),
                    icon,
                    view.title.clone(),
                    None,
                    ix == self.active_tab,
                )
                .debug_selector(move || format!("term-open-{ix}"))
                // Status is a word and an icon, not colour alone.
                .children(exited.map(|e| {
                    h_flex()
                        .flex_shrink_0()
                        .gap_1()
                        .text_size(px(ts::SMALL))
                        .text_color(colors::text_muted())
                        .child(icons::stop().size(px(11.)))
                        .child(e)
                }))
                .child(
                    div().invisible().group_hover("row", |s| s.visible()).child(
                        button(("term-close", ix))
                            .ghost()
                            .xsmall()
                            .icon(icons::close())
                            .tooltip(format!("Close ({m}+W)"))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                cx.stop_propagation();
                                this.close_tab(ix, w, cx)
                            })),
                    ),
                )
                .on_click(cx.listener(move |this, _, w, cx| this.activate_tab(ix, w, cx))),
            );
        }
        if open == 0 {
            list = list.child(div().px_2().pb_1().child(small_text("No terminals open.")));
        }

        // Start something new.
        list = list.child(section("Start")).child(
            row(
                "term-local",
                icons::terminal(),
                "Local shell",
                Some(olv_term::default_shell().0.into()),
                false,
            )
            .debug_selector(|| "term-local".into())
            .tooltip(move |window, cx| {
                crate::menu_state::Tip::new(format!("New local terminal ({m}+Shift+`)"))
                    .build(window, cx)
            })
            .on_click(cx.listener(|this, _, w, cx| this.new_terminal(&NewTerminal, w, cx))),
        );

        let hosts: Vec<_> = self
            .store
            .all()
            .iter()
            .filter(|c| c.engine == Engine::Ssh)
            .map(|c| {
                // The address only when the name does not already say it.
                // A host behind others shows its chain instead: its address
                // is as seen from inside, and the row has room for one.
                let target = c.display_target();
                let plain = target.trim_end_matches(":22");
                let detail = match route_names(self.store.all(), c) {
                    Some(r) => Some(format!("via {r}")),
                    None => (!c.name.contains(plain)).then_some(target),
                }
                .map(SharedString::from);
                (c.id, c.name.clone(), detail)
            })
            .collect();
        list = list.child(
            section("SSH hosts").child(div().flex_1()).child(
                button("term-add-host")
                    .debug_selector(|| "term-add-host".into())
                    .ghost()
                    .xsmall()
                    .icon(icons::plus())
                    .tooltip("Add an SSH host")
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.open_form(&NewConnection, w, cx);
                        this.pick_engine(Engine::Ssh, w, cx);
                    })),
            ),
        );
        if hosts.is_empty() {
            list = list.child(
                div()
                    .px_2()
                    .pb_1()
                    .child(small_text("No SSH hosts yet. Add one with the + beside SSH hosts.")),
            );
        }
        for (id, name, detail) in hosts {
            list = list.child(
                row(
                    SharedString::from(format!("term-host-{id}")),
                    icons::server(),
                    name.clone(),
                    detail,
                    false,
                )
                .debug_selector(move || format!("term-host-{name}"))
                .on_click(cx.listener(move |this, _, w, cx| this.open_ssh_terminal(id, w, cx)))
                // Edit and delete live here now that hosts left the tree.
                .context_menu(super::connection_menu(
                    cx.entity().downgrade(),
                    id,
                    true,
                )),
            );
        }

        let dbs: Vec<_> = self
            .store
            .all()
            .iter()
            .filter_map(|c| Some((c.id, c.name.clone(), crate::cli::client_name(c.engine)?)))
            .collect();
        if !dbs.is_empty() {
            list = list.child(section("Database shells"));
        }
        for (id, name, cli) in dbs {
            list = list.child(
                row(
                    SharedString::from(format!("term-cli-{id}")),
                    icons::database(),
                    name,
                    Some(cli.into()),
                    false,
                )
                .tooltip(move |window, cx| {
                    crate::menu_state::Tip::new(format!("Open {cli} on this connection, signed in"))
                        .build(window, cx)
                })
                .on_click(cx.listener(move |this, _, w, cx| this.open_cli_for(id, w, cx))),
            );
        }

        v_flex()
            .size_full()
            .child(page_header(
                "Terminal",
                Some(
                    button("term-new")
                        .ghost()
                        .small()
                        .icon(icons::plus())
                        .tooltip(format!("New local terminal ({m}+Shift+`)"))
                        .on_click(
                            cx.listener(|this, _, w, cx| this.new_terminal(&NewTerminal, w, cx)),
                        )
                        .into_any_element(),
                ),
            ))
            .child(
                div()
                    .id("terminal-page")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(list),
            )
    }

    // ---- Settings -----------------------------------------------------------

    // ---- Settings (a dialog) -------------------------------------------------

    pub(super) fn open_settings(
        &mut self,
        _: &super::OpenSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_dialog.is_some() {
            return;
        }
        let before = window.focused(cx);
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        self.settings_dialog = Some(SettingsDialog {
            section: SettingsSection::Appearance,
            focus,
            before,
        });
        cx.notify();
    }

    pub(super) fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(d) = self.settings_dialog.take() {
            if let Some(h) = d.before {
                h.focus(window, cx);
            }
        }
        cx.notify();
    }

    fn settings_section(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        if let Some(d) = &mut self.settings_dialog {
            d.section = section;
        }
        cx.notify();
    }

    /// Settings: sections on the left, the chosen one on the right, the
    /// same frame as New connection. Everything applies at once.
    pub(super) fn render_settings_dialog(
        &self,
        d: &SettingsDialog,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut nav = v_flex().w(px(200.)).flex_shrink_0().p_2().gap_1();
        for s in SettingsSection::ALL {
            let on = d.section == s;
            let sel = s.selector();
            nav = nav.child(
                h_flex()
                    .id(sel)
                    .debug_selector(move || sel.into())
                    .h(px(36.))
                    .px_3()
                    .gap_2()
                    .rounded(px(8.))
                    .cursor_pointer()
                    .text_size(px(ts::BODY))
                    .when(on, |d| {
                        d.bg(colors::accent_soft()).font_weight(FontWeight::MEDIUM)
                    })
                    .when(!on, |d| d.hover(|d| d.bg(colors::bg_selected())))
                    .child(
                        div()
                            .text_color(if on {
                                colors::accent()
                            } else {
                                colors::text_muted()
                            })
                            .child(s.icon().size(px(16.))),
                    )
                    .child(s.name())
                    .on_click(cx.listener(move |this, _, _, cx| this.settings_section(s, cx))),
            );
        }

        let mut body = v_flex().px_4().pb_4();
        match d.section {
            SettingsSection::Appearance => {
                body = body.child(section("Theme"));
                for (t, about) in [
                    // Same order as the theme menu and the palette.
                    (ThemeChoice::Dark, "Soft slate: dark, but not too dark. The default."),
                    (ThemeChoice::Light, "Clean near-white with calm greys."),
                    (
                        ThemeChoice::Bathory,
                        "Pure black, grey text, burnt-orange accent.",
                    ),
                ] {
                    body = body.child(
                        choice(
                            SharedString::from(format!("set-theme-{}", colors::name(t))),
                            colors::name(t),
                            about,
                            colors::current() == t
                                || (t == ThemeChoice::Dark
                                    && colors::current() == ThemeChoice::Graphite),
                        )
                        .debug_selector(move || format!("set-theme-{}", colors::name(t)))
                        .on_click(cx.listener(move |this, _, _, cx| this.set_theme(t, cx))),
                    );
                }
                body = body.child(div().px_2().pt_2().child(small_text(format!(
                    "{m}+K {m}+T switches themes from anywhere.",
                    m = mod_key()
                ))));
            }
            SettingsSection::Results => {
                // Also on the results footer (the caret beside Fetch next);
                // here so it can be set before the first big read.
                body = body.child(section("Rows per fetch"));
                for (n, name, about) in [
                    (100, "100 rows", "Quickest first page, for slow links."),
                    (500, "500 rows", "The default."),
                    (1_000, "1,000 rows", "Fewer fetches while scrolling."),
                    (
                        5_000,
                        "5,000 rows",
                        "Long scrolls; each fetch takes longer.",
                    ),
                ] {
                    let sel: &'static str =
                        Box::leak(format!("set-page-rows-{n}").into_boxed_str());
                    body = body.child(
                        choice(sel, name, about, self.page_rows == n)
                            .debug_selector(move || sel.into())
                            .on_click(
                                cx.listener(move |this, _, w, cx| this.set_page_rows(n, w, cx)),
                            ),
                    );
                }
            }
            SettingsSection::Keyboard => {
                // Every command with its real shortcut, read from the key map.
                body = body.child(section("Keyboard shortcuts"));
                for (name, action) in commands() {
                    let Some(keys) = window
                        .highest_precedence_binding_for_action(action.as_ref())
                        .map(|b| {
                            b.keystrokes()
                                .iter()
                                .map(|k| gpui_kit::component::kbd::Kbd::format(k.as_keystroke()))
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                    else {
                        continue;
                    };
                    body = body.child(
                        h_flex()
                            .min_h(px(32.))
                            .px_2()
                            .gap_3()
                            .text_size(px(ts::BODY))
                            .child(div().flex_1().min_w_0().child(name))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_family(crate::fonts::mono())
                                    .text_size(px(ts::SMALL))
                                    .text_color(colors::text_muted())
                                    .child(keys),
                            ),
                    );
                }
            }
            SettingsSection::Data => {
                // Where things are kept, for backups and moving machines.
                let dir = self
                    .settings_path
                    .parent()
                    .map(|d| d.display().to_string())
                    .unwrap_or_default();
                body = body
                    .child(section("Your data"))
                    .child(
                        div()
                            .px_2()
                            .child(small_text("Connections, history and settings live in:")),
                    )
                    .child(
                        div()
                            .px_2()
                            .pt_1()
                            .font_family(crate::fonts::mono())
                            .text_size(px(ts::SMALL))
                            .text_color(colors::text_soft())
                            .child(dir.clone()),
                    )
                    .child(div().px_2().pt_1().child(small_text(
                        "Passwords are not in this folder: they stay in the system keychain.",
                    )))
                    .child(
                        h_flex().px_2().pt_3().child(
                            button("open-data-dir")
                                .debug_selector(|| "open-data-dir".into())
                                .small()
                                .outline()
                                .icon(icons::folder())
                                .label("Open folder")
                                .on_click(move |_, _, cx| cx.open_url(&format!("file:///{dir}"))),
                        ),
                    );
            }
        }

        super::dialog_scrim("settings-scrim").child(
            super::dialog_box("settings-dialog", 760.)
                .h(px(560.))
                .key_context("SettingsDialog")
                .track_focus(&d.focus)
                .on_action(
                    cx.listener(|this, _: &ConnDialogClose, w, cx| this.close_settings(w, cx)),
                )
                .on_action(
                    cx.listener(|this, _: &ConnDialogSubmit, w, cx| this.close_settings(w, cx)),
                )
                .child(super::dialog_header(
                    "Settings",
                    "settings-close",
                    cx.listener(|this, _, w, cx| this.close_settings(w, cx)),
                ))
                .child(
                    h_flex()
                        .flex_1()
                        .min_h_0()
                        .items_start()
                        .child(nav.h_full().border_r_1().border_color(colors::border()))
                        .child(
                            div()
                                .id("settings-body")
                                .debug_selector(|| "settings-body".into())
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .overflow_y_scrollbar()
                                .child(body),
                        ),
                ),
        )
    }
}

/// The parts of Settings, in the order of the list on the left.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SettingsSection {
    Appearance,
    Results,
    Keyboard,
    Data,
}

impl SettingsSection {
    const ALL: [SettingsSection; 4] = [
        SettingsSection::Appearance,
        SettingsSection::Results,
        SettingsSection::Keyboard,
        SettingsSection::Data,
    ];

    fn name(self) -> &'static str {
        match self {
            SettingsSection::Appearance => "Appearance",
            SettingsSection::Results => "Results",
            SettingsSection::Keyboard => "Keyboard",
            SettingsSection::Data => "Your data",
        }
    }

    fn selector(self) -> &'static str {
        match self {
            SettingsSection::Appearance => "settings-nav-appearance",
            SettingsSection::Results => "settings-nav-results",
            SettingsSection::Keyboard => "settings-nav-keyboard",
            SettingsSection::Data => "settings-nav-data",
        }
    }

    fn icon(self) -> Icon {
        match self {
            SettingsSection::Appearance => icons::palette(),
            SettingsSection::Results => icons::table(),
            SettingsSection::Keyboard => icons::keyboard(),
            SettingsSection::Data => icons::folder(),
        }
    }
}

/// The open Settings dialog.
pub(crate) struct SettingsDialog {
    pub(crate) section: SettingsSection,
    focus: FocusHandle,
    /// Where focus was before it opened; it goes back there.
    before: Option<FocusHandle>,
}

// ---- Tunnels ------------------------------------------------------------------

/// A tunnel the user started this session. Not saved: tunnels start stopped.
pub(super) enum TunnelRun {
    Starting,
    Open(std::sync::Arc<olv_ssh::LocalForward>),
    Failed(String),
}

/// The add/edit form at the top of the Tunnels page.
pub(super) struct TunnelForm {
    /// Editing this saved tunnel; `None` adds a new one.
    pub(super) editing: Option<uuid::Uuid>,
    pub(super) name: Entity<InputState>,
    pub(super) local_port: Entity<InputState>,
    pub(super) remote_host: Entity<InputState>,
    pub(super) remote_port: Entity<InputState>,
    pub(super) via: Option<uuid::Uuid>,
    pub(super) error: Option<String>,
    focus: FocusHandle,
    /// Where focus was before the dialog opened; it goes back there.
    before: Option<FocusHandle>,
}

/// Reads a port field: empty is `empty`, otherwise 1-65535.
fn port_field(text: &str, empty: Option<u16>, what: &str) -> Result<u16, String> {
    let t = text.trim();
    if t.is_empty() {
        return empty.ok_or_else(|| format!("Enter the {what} (1-65535)."));
    }
    t.parse::<u16>()
        .ok()
        .filter(|p| *p > 0)
        .ok_or_else(|| format!("The {what} must be a number from 1 to 65535."))
}

impl Workspace {
    /// Opens the form: empty for a new tunnel, filled for `edit`.
    pub(super) fn open_tunnel_form(
        &mut self,
        edit: Option<uuid::Uuid>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let saved = edit.and_then(|id| self.store.tunnel(id).cloned());
        let before = window.focused(cx);
        let field =
            |placeholder: &str, value: String, window: &mut Window, cx: &mut Context<Self>| {
                let p = placeholder.to_owned();
                cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(p)
                        .default_value(value)
                })
            };
        let s = saved.as_ref();
        let name = field(
            "Prod database",
            s.map(|t| t.name.clone()).unwrap_or_default(),
            window,
            cx,
        );
        let local_port = field(
            "Any free port",
            s.filter(|t| t.local_port != 0)
                .map(|t| t.local_port.to_string())
                .unwrap_or_default(),
            window,
            cx,
        );
        let remote_host = field(
            "localhost",
            s.map(|t| t.remote_host.clone()).unwrap_or_default(),
            window,
            cx,
        );
        let remote_port = field(
            "5432",
            s.map(|t| t.remote_port.to_string()).unwrap_or_default(),
            window,
            cx,
        );
        name.update(cx, |i, cx| i.focus(window, cx));
        // A new tunnel starts on the first SSH host, the usual case.
        let via = s.map(|t| t.via).or_else(|| {
            self.store
                .all()
                .iter()
                .find(|c| c.engine == Engine::Ssh)
                .map(|c| c.id)
        });
        self.tunnel_form = Some(TunnelForm {
            editing: edit,
            name,
            local_port,
            remote_host,
            remote_port,
            via,
            error: None,
            focus: cx.focus_handle(),
            before,
        });
        self.show_side = true;
        self.side_view = super::SideView::Tunnels;
        cx.notify();
    }

    pub(super) fn close_tunnel_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(f) = self.tunnel_form.take() {
            if let Some(h) = f.before {
                h.focus(window, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn save_tunnel_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = &self.tunnel_form else { return };
        let read = |e: &Entity<InputState>| e.read(cx).value().to_string();
        let built = (|| {
            let via = f.via.ok_or("Pick the SSH host to go through.")?;
            let local_port = port_field(&read(&f.local_port), Some(0), "local port")?;
            let remote_port = port_field(&read(&f.remote_port), None, "port to reach")?;
            let mut t = olv_core::TunnelConfig::new(
                read(&f.name).trim(),
                via,
                read(&f.remote_host).trim(),
                remote_port,
            );
            t.local_port = local_port;
            if let Some(id) = f.editing {
                t.id = id;
            }
            t.validate()?;
            Ok::<_, String>(t)
        })();
        let result = built.and_then(|t| {
            let id = t.id;
            self.store
                .upsert_tunnel(t)
                .map(|_| id)
                .map_err(|e| e.to_string())
        });
        match result {
            Ok(id) => {
                self.close_tunnel_form(window, cx);
                // An edited tunnel that was running restarts on its next start.
                if let Some(TunnelRun::Open(_)) = self.tunnel_runs.get(&id) {
                    self.info(
                        super::Level::Info,
                        "Tunnel saved. Stop and start it to use the new settings.",
                    );
                }
            }
            Err(e) => {
                if let Some(f) = &mut self.tunnel_form {
                    f.error = Some(e);
                }
            }
        }
        cx.notify();
    }

    pub(super) fn start_tunnel(
        &mut self,
        id: uuid::Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(t) = self.store.tunnel(id).cloned() else {
            return;
        };
        let Some(host) = self.store.get(t.via).cloned() else {
            self.tunnel_runs.insert(
                id,
                TunnelRun::Failed("Its SSH host was deleted. Edit the tunnel to pick one.".into()),
            );
            cx.notify();
            return;
        };
        // The host may itself sit behind others (a jump chain).
        let chain = match olv_core::ssh_route(self.store.all(), &host) {
            Ok(mut r) => {
                r.push(host);
                r
            }
            Err(why) => {
                self.tunnel_runs.insert(id, TunnelRun::Failed(why));
                cx.notify();
                return;
            }
        };
        self.tunnel_runs.insert(id, TunnelRun::Starting);
        let secrets = self.secrets.clone();
        let pool = self.ssh_pool.clone();
        let known_hosts = self.known_hosts.clone();
        let pending = super::io::spawn(async move {
            let ssh = crate::ssh::session_for(&chain, &*secrets, &pool, &known_hosts).await?;
            ssh.forward_on(t.local_port, &t.remote_host, t.remote_port)
                .await
                .map_err(|e| e.to_string())
        });
        cx.spawn_in(window, async move |this, cx| {
            let executor = cx.background_executor().clone();
            let result = pending.wait(&executor).await.and_then(|r| r);
            let _ = this.update(cx, |this, cx| {
                // Stopped while it was starting: let the forward drop.
                if !matches!(this.tunnel_runs.get(&id), Some(TunnelRun::Starting)) {
                    return;
                }
                this.tunnel_runs.insert(
                    id,
                    match result {
                        Ok(fwd) => TunnelRun::Open(std::sync::Arc::new(fwd)),
                        Err(e) => TunnelRun::Failed(e),
                    },
                );
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Some SQL tab is connected to `id` right now.
    pub(super) fn connection_is_live(&self, id: uuid::Uuid, _cx: &App) -> bool {
        std::iter::once(&self.doc)
            .chain(self.parked.iter())
            .any(|d| d.active == Some(id) && matches!(d.conn, ConnState::Connected { .. }))
    }

    /// Closes the local port (dropping the forward stops it).
    pub(super) fn stop_tunnel(&mut self, id: uuid::Uuid, cx: &mut Context<Self>) {
        self.tunnel_runs.remove(&id);
        cx.notify();
    }

    pub(super) fn delete_tunnel(&mut self, id: uuid::Uuid, cx: &mut Context<Self>) {
        self.tunnel_runs.remove(&id);
        if let Err(e) = self.store.remove_tunnel(id) {
            self.info(
                super::Level::Error,
                format!("Could not delete the tunnel: {e}"),
            );
        }
        cx.notify();
    }

    /// The new/edit tunnel dialog: same look and keys as the connection one.
    pub(super) fn render_tunnel_dialog(
        &self,
        f: &TunnelForm,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let field = |label: &'static str, input: &Entity<InputState>| {
            super::dialog_field(label, Input::new(input).into_any_element())
        };
        let hosts: Vec<(uuid::Uuid, String)> = self
            .store
            .all()
            .iter()
            .filter(|c| c.engine == Engine::Ssh)
            .map(|c| (c.id, c.name.clone()))
            .collect();
        let no_hosts = hosts.is_empty();
        let via_name = f
            .via
            .and_then(|id| hosts.iter().find(|(h, _)| *h == id))
            .map(|(_, n)| n.clone());
        let ws = cx.entity().downgrade();
        let picked = f.via;
        let via = button("tunnel-via")
            .debug_selector(|| "tunnel-via".into())
            .outline()
            .w_full()
            // Reads as a select: what is picked on the left, caret right.
            .dropdown_caret(true)
            .child(
                h_flex()
                    .min_w_0()
                    .gap_2()
                    .child(
                        icons::server()
                            .size(px(14.))
                            .text_color(colors::text_muted()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(via_name.unwrap_or_else(|| {
                                if no_hosts {
                                    "No SSH hosts yet".into()
                                } else {
                                    "Pick a host".into()
                                }
                            })),
                    ),
            )
            .dropdown_menu(move |mut menu, _, cx| {
                menu = crate::menu_state::track_menu(menu, cx).min_w(px(super::MENU_MIN_W));
                for (id, name) in hosts.clone() {
                    let ws = ws.clone();
                    menu = menu.item(
                        PopupMenuItem::new(name)
                            .checked(picked == Some(id))
                            .on_click(move |_, _, cx| {
                                let _ = ws.update(cx, |this, cx| {
                                    if let Some(f) = &mut this.tunnel_form {
                                        f.via = Some(id);
                                        f.error = None;
                                    }
                                    cx.notify();
                                });
                            }),
                    );
                }
                menu
            });
        let body = v_flex()
            .gap_4()
            .p_4()
            .child(field("Name", &f.name))
            .child(
                v_flex()
                    .gap_1()
                    .child(super::dialog_field(
                        "Through SSH host",
                        via.into_any_element(),
                    ))
                    .when(no_hosts, |d| {
                        d.child(small_text(
                            "Add the server as an SSH host first (New connection, SSH host).",
                        ))
                    }),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_start()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(field("Reach host", &f.remote_host)),
                            )
                            .child(div().w(px(96.)).child(field("Port", &f.remote_port))),
                    )
                    .child(small_text(
                        "As the SSH server sees it: localhost is the server itself.",
                    )),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(field("Local port", &f.local_port))
                    .child(small_text(
                        "The port on this computer. Leave it empty for any free one.",
                    )),
            );
        let footer = super::dialog_footer()
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .text_size(px(ts::SMALL))
                    .text_color(colors::error_text())
                    .when_some(f.error.clone(), |d, e| {
                        d.debug_selector(|| "tunnel-error".into())
                            .child(icons::error().size(px(14.)).flex_shrink_0())
                            .child(div().min_w_0().child(e))
                    }),
            )
            .child(
                button("tunnel-cancel")
                    .debug_selector(|| "tunnel-cancel".into())
                    .small()
                    .ghost()
                    .label("Cancel")
                    .tooltip("Close without saving (Esc)")
                    .on_click(cx.listener(|this, _, w, cx| this.close_tunnel_form(w, cx))),
            )
            .child(
                button("tunnel-save")
                    .debug_selector(|| "tunnel-save".into())
                    .small()
                    .primary()
                    .label("Save")
                    .tooltip("Save (Enter)")
                    .on_click(cx.listener(|this, _, w, cx| this.save_tunnel_form(w, cx))),
            );
        super::dialog_scrim("tunnel-scrim").child(
            super::dialog_box("tunnel-dialog", 480.)
                .key_context("TunnelDialog")
                .track_focus(&f.focus)
                .on_action(
                    cx.listener(|this, _: &ConnDialogClose, w, cx| this.close_tunnel_form(w, cx)),
                )
                .on_action(
                    cx.listener(|this, _: &ConnDialogSubmit, w, cx| this.save_tunnel_form(w, cx)),
                )
                .child(super::dialog_header(
                    if f.editing.is_some() {
                        "Edit tunnel"
                    } else {
                        "New tunnel"
                    },
                    "tunnel-close",
                    cx.listener(|this, _, w, cx| this.close_tunnel_form(w, cx)),
                ))
                .child(
                    div()
                        .id("tunnel-body")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scrollbar()
                        .child(body),
                )
                .child(footer),
        )
    }

    pub(super) fn render_tunnels_page(
        &self,
        _window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut list = v_flex().px_2().pb_3();

        list = list.child(section("Port forwards"));
        if self.store.tunnels().is_empty() {
            list = list.child(div().px_2().pb_1().child(small_text(
                "None yet. A tunnel opens a port on this computer that reaches a host behind an SSH server. Add one with the + above.",
            )));
        }
        for t in self.store.tunnels() {
            let id = t.id;
            let host = self.store.get(t.via).map(|h| h.name.clone());
            let run = self.tunnel_runs.get(&id);
            let address = match run {
                Some(TunnelRun::Open(f)) => Some(format!("localhost:{}", f.local.port())),
                _ => None,
            };
            // The port actually open, else the saved one.
            let local = match run {
                Some(TunnelRun::Open(f)) => format!("Port {}", f.local.port()),
                _ if t.local_port == 0 => "Any free port".into(),
                _ => format!("Port {}", t.local_port),
            };
            // Status: icon, word and colour together.
            let (icon, word, color) = match run {
                Some(TunnelRun::Open(_)) => {
                    (icons::ok_mark(), "Open".to_string(), colors::ok_text())
                }
                Some(TunnelRun::Starting) => {
                    (icons::spinner(), "Starting".into(), colors::text_muted())
                }
                Some(TunnelRun::Failed(_)) => {
                    (icons::error(), "Failed".into(), colors::error_text())
                }
                None => (icons::stop(), "Stopped".into(), colors::text_muted()),
            };
            let failed = match run {
                Some(TunnelRun::Failed(e)) => Some(e.clone()),
                Some(TunnelRun::Open(f)) => f.last_error().map(|e| format!("Last use failed: {e}")),
                _ => None,
            };
            let running = matches!(run, Some(TunnelRun::Open(_) | TunnelRun::Starting));
            let name = t.name.clone();
            let menu_addr = address.clone();
            let ws = cx.entity().downgrade();
            list = list.child(
                v_flex()
                    .id(SharedString::from(format!("tunnel-{id}")))
                    .debug_selector(move || format!("tunnel-{name}"))
                    .px_2()
                    .py(px(6.))
                    .gap(px(2.))
                    .rounded(px(6.))
                    .group("row")
                    .hover(|d| d.bg(colors::bg_elevated()))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(ts::BODY))
                                    .child(t.name.clone()),
                            )
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .gap_1()
                                    .text_size(px(ts::SMALL))
                                    .text_color(color)
                                    .child(icon.size(px(12.)))
                                    .child(word),
                            )
                            .when_some(address.clone(), |d, addr| {
                                d.child(
                                    button(SharedString::from(format!("tunnel-copy-{id}")))
                                        .ghost()
                                        .xsmall()
                                        .icon(icons::copy())
                                        .tooltip(format!("Copy {addr}"))
                                        .on_click(move |_, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                addr.clone(),
                                            ))
                                        }),
                                )
                            })
                            .child(
                                button(SharedString::from(format!("tunnel-toggle-{id}")))
                                    .debug_selector(move || format!("tunnel-toggle-{id}"))
                                    .ghost()
                                    .xsmall()
                                    .icon(if running {
                                        icons::stop()
                                    } else {
                                        icons::play()
                                    })
                                    .tooltip(if running {
                                        "Stop: close the local port"
                                    } else {
                                        "Start"
                                    })
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        if running {
                                            this.stop_tunnel(id, cx)
                                        } else {
                                            this.start_tunnel(id, w, cx)
                                        }
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .text_size(px(ts::SMALL))
                            .text_color(colors::text_muted())
                            .child(div().flex_shrink_0().child(local))
                            .child(icons::arrow_right().size(px(11.)))
                            .child(div().min_w_0().truncate().child(t.remote())),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(ts::SMALL))
                            .text_color(if host.is_some() {
                                colors::text_muted()
                            } else {
                                colors::warn()
                            })
                            .child(match &host {
                                Some(h) => format!("via {h}"),
                                None => "SSH host missing: edit to pick one".into(),
                            }),
                    )
                    .children(failed.map(|e| {
                        div()
                            .text_size(px(ts::SMALL))
                            .text_color(colors::error_text())
                            .child(e)
                    }))
                    .context_menu(move |menu, _, cx| {
                        let menu =
                            crate::menu_state::track_menu(menu, cx).min_w(px(super::MENU_MIN_W));
                        let (a, b) = (ws.clone(), ws.clone());
                        let mut menu = menu.item(
                            PopupMenuItem::new("Edit…")
                                .icon(icons::in_menu(icons::edit()))
                                .on_click(move |_, window, cx| {
                                    let _ = a.update(cx, |this, cx| {
                                        this.open_tunnel_form(Some(id), window, cx)
                                    });
                                }),
                        );
                        if let Some(addr) = menu_addr.clone() {
                            menu = menu.item(
                                PopupMenuItem::new("Copy address")
                                    .icon(icons::in_menu(icons::copy()))
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            addr.clone(),
                                        ))
                                    }),
                            );
                        }
                        menu.separator().item(
                            PopupMenuItem::new("Delete…")
                                .icon(icons::in_menu(icons::delete()))
                                .on_click(move |_, window, cx| {
                                    let _ = b.update(cx, |this, cx| {
                                        this.ask_delete_tunnel(id, window, cx)
                                    });
                                }),
                        )
                    }),
            );
        }

        // Databases reached through SSH: open in a SQL tab, live when one is.
        let through: Vec<_> = self
            .store
            .all()
            .iter()
            .filter(|c| c.via.is_some() && c.engine != Engine::Ssh)
            .map(|c| {
                let host =
                    route_names(self.store.all(), c).unwrap_or_else(|| "missing host".into());
                (c.id, c.name.clone(), host)
            })
            .collect();
        if !through.is_empty() {
            list = list.child(section("Databases through SSH"));
        }
        for (id, name, host) in through {
            let live = self.connection_is_live(id, cx);
            list = list.child(
                row(
                    SharedString::from(format!("tunnel-db-{id}")),
                    icons::database(),
                    name,
                    Some(format!("via {host}").into()),
                    false,
                )
                .when(live, |d| {
                    d.child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1()
                            .text_size(px(ts::SMALL))
                            .text_color(colors::ok_text())
                            .child(icons::ok_mark().size(px(11.)))
                            .child("Open"),
                    )
                })
                .on_click(cx.listener(move |this, _, w, cx| this.open_connection(id, w, cx))),
            );
        }

        v_flex()
            .size_full()
            .child(page_header(
                "Tunnels",
                Some(
                    button("tunnel-add")
                        .debug_selector(|| "tunnel-add".into())
                        .ghost()
                        .small()
                        .icon(icons::plus())
                        .tooltip("New tunnel")
                        .on_click(cx.listener(|this, _, w, cx| this.open_tunnel_form(None, w, cx)))
                        .into_any_element(),
                ),
            ))
            .child(
                div()
                    .id("tunnels-page")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(list),
            )
    }
}

/// "bastion → app-1": the SSH hosts a connection goes through, or `None`
/// when it connects directly or its chain is broken.
fn route_names(
    all: &[olv_core::ConnectionConfig],
    c: &olv_core::ConnectionConfig,
) -> Option<String> {
    let route = olv_core::ssh_route(all, c).ok()?;
    (!route.is_empty()).then(|| {
        route
            .iter()
            .map(|h| h.name.as_str())
            .collect::<Vec<_>>()
            .join(" → ")
    })
}
