//! Tunnels tool tab (MobaXterm's MobaSSHTunnel, TUN-001): saved local / remote / dynamic (SOCKS) forwards, each
//! carried by a saved SSH session or an explicit `user@host`, with start/stop, live state, reconnect status, the
//! LAN-exposure warning, conflict warnings and "Open in browser" for web targets.
//!
//! The runner lives as long as the app (the workspace keeps this entity when the tab is closed), so closing the tab
//! never drops a running tunnel. Authentication is key/agent only (BatchMode); see ADR-0005.

use crate::assets::icon;
use crate::text_input::TextInput;
use crate::theme::{self, c, color, size};
use crate::workspace::{Workspace, env_plate, keycap, plate};
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, FontWeight, KeyDownEvent, Window, div,
    prelude::*, px,
};
use myxterm_sessions::{Entry, Kind as SessionKind};
use myxterm_tunnels::{
    Event, Kind, RunOptions, SshVia, State, Tunnel, TunnelStore, Tunnels, Via, conflicts,
};
use std::collections::HashMap;

struct Form {
    editing: Option<String>,
    name: Entity<TextInput>,
    port: Entity<TextInput>,
    target_host: Entity<TextInput>,
    target_port: Entity<TextInput>,
    destination: Entity<TextInput>,
    /// Search over saved SSH sessions for the carrier (UI review R2: no chip wall, no preselection).
    carrier_query: Entity<TextInput>,
    /// The user chose an explicit user@host instead of a saved session.
    other: bool,
    kind: Kind,
    /// Chosen saved session id (None = explicit destination).
    session: Option<String>,
    autostart: bool,
    error: Option<String>,
}

pub struct TunnelsView {
    store: Result<TunnelStore, String>,
    runner: Tunnels,
    states: HashMap<String, State>,
    last_log: HashMap<String, String>,
    sessions: Vec<Entry>,
    form: Option<Form>,
    confirm_delete: Option<String>,
    notice: Option<String>,
    focus: FocusHandle,
    _events: gpui::Task<()>,
    _query_sub: Option<gpui::Subscription>,
}

impl Focusable for TunnelsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn open_store() -> Result<TunnelStore, String> {
    let path = if std::env::var_os("MYXTERM_DEMO").is_some() {
        Some(
            std::env::temp_dir()
                .join(format!("myxterm-demo-{}", std::process::id()))
                .join("tunnels.toml"),
        )
    } else {
        TunnelStore::default_path()
    };
    let path = path.ok_or("no home directory")?;
    TunnelStore::load(path).map_err(|e| e.to_string())
}

fn state_chip(state: &State) -> gpui::Div {
    let col = match state {
        State::Up => color::OK,
        State::Starting { .. } => color::ACCENT,
        State::Failed { .. } => color::ERROR,
        State::Stopped => color::TEXT_TERTIARY,
    };
    plate(
        state.label().to_uppercase(),
        col,
        matches!(state, State::Up),
    )
}

impl TunnelsView {
    pub fn new(sessions: Vec<Entry>, cx: &mut Context<Self>) -> TunnelsView {
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<Event>();
        let opts = RunOptions::default();
        // Close ssh masters left behind by a crash before anything starts (ADR-0005).
        let _ = myxterm_tunnels::reap_orphans(&opts);
        let runner = Tunnels::new(opts, move |e| {
            let _ = tx.unbounded_send(e);
        });
        let events = cx.spawn(async move |this, cx| {
            use futures::StreamExt;
            while let Some(first) = rx.next().await {
                let mut batch = vec![first];
                while let Ok(e) = rx.try_recv() {
                    batch.push(e);
                }
                let ok = this.update(cx, |v, cx| {
                    for e in batch {
                        match e {
                            Event::State { id, state } => {
                                v.states.insert(id, state);
                            }
                            Event::Log { id, line } => {
                                v.last_log.insert(id, line);
                            }
                        }
                    }
                    cx.notify();
                });
                if ok.is_err() {
                    break;
                }
            }
        });
        let mut view = TunnelsView {
            store: open_store(),
            runner,
            states: HashMap::new(),
            last_log: HashMap::new(),
            sessions,
            form: None,
            confirm_delete: None,
            notice: None,
            focus: cx.focus_handle(),
            _events: events,
            _query_sub: None,
        };
        view.autostart();
        view
    }

    /// Tunnels running now (each one stops when the app quits): the quit and restart guards count them (BUG-064).
    pub fn running_count(&self) -> usize {
        self.runner.running_ids().len()
    }

    pub fn set_sessions(&mut self, sessions: Vec<Entry>, cx: &mut Context<Self>) {
        self.sessions = sessions;
        cx.notify();
    }

    /// Starts tunnels marked autostart, except ones carried by PROD sessions (UI_SPEC §5).
    fn autostart(&mut self) {
        let Ok(store) = self.store.as_ref() else {
            return;
        };
        let plan = store.autostart_plan(&self.sessions);
        for (id, carrier) in plan {
            if let (Ok(carrier), Some(t)) = (carrier, store.get(&id).cloned()) {
                let _ = self.runner.start(&t, &carrier.ssh);
            }
        }
    }

    fn ssh_sessions(&self) -> Vec<&Entry> {
        self.sessions
            .iter()
            .filter(|e| e.kind == SessionKind::Ssh)
            .collect()
    }

    fn toggle(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.runner.is_running(id) {
            self.runner.stop(id);
        } else if let Ok(store) = self.store.as_ref()
            && let Some(t) = store.get(id).cloned()
        {
            self.notice = match t.via.resolve(&self.sessions) {
                Ok(carrier) => self
                    .runner
                    .start(&t, &carrier.ssh)
                    .err()
                    .map(|e| e.to_string()),
                Err(e) => Some(e.to_string()),
            };
        }
        cx.notify();
    }

    fn field(placeholder: &str, value: &str, cx: &mut Context<Self>) -> Entity<TextInput> {
        cx.new(|cx| TextInput::new(placeholder, value, cx).mono().max_len(256))
    }

    fn open_form(&mut self, editing: Option<Tunnel>, window: &mut Window, cx: &mut Context<Self>) {
        let t = editing.clone().unwrap_or_default();
        let (destination, session) = match &t.via {
            Via::Ssh(v) => (v.destination.clone(), None),
            Via::Session(id) => (String::new(), Some(id.clone())),
        };
        let num = |p: Option<u16>| p.map(|p| p.to_string()).unwrap_or_default();
        let form = Form {
            editing: editing.map(|t| t.id),
            name: cx.new(|cx| TextInput::new("e.g. Grafana via bastion", &t.name, cx).max_len(64)),
            port: Self::field("8080", &num((t.bind_port != 0).then_some(t.bind_port)), cx),
            target_host: Self::field(
                "host as seen from the SSH server, e.g. 127.0.0.1",
                t.target_host.as_deref().unwrap_or(""),
                cx,
            ),
            target_port: Self::field("80", &num(t.target_port), cx),
            other: !destination.is_empty(),
            destination: Self::field("user@ssh-server[:port]", &destination, cx),
            carrier_query: Self::field("Find a saved SSH session, or type user@host", "", cx),
            kind: t.kind,
            // Never preselect a carrier: tunnelling through the wrong (e.g. PROD) host must be a deliberate choice.
            session,
            autostart: t.autostart,
            error: None,
        };
        let q = form.carrier_query.clone();
        self._query_sub = Some(
            cx.subscribe(&q, |_, _, _: &crate::text_input::InputEvent, cx| {
                cx.notify()
            }),
        );
        window.focus(&form.name.focus_handle(cx), cx);
        self.form = Some(form);
        self.notice = None;
        cx.notify();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = self.form.as_mut() else { return };
        let Ok(store) = self.store.as_mut() else {
            return;
        };
        let text = |e: &Entity<TextInput>| e.read(cx).text().trim().to_string();
        let port = |s: String, what: &str| -> Result<Option<u16>, String> {
            if s.is_empty() {
                return Ok(None);
            }
            s.parse()
                .map(Some)
                .map_err(|_| format!("{what}: `{s}` is not a port number"))
        };
        let built = (|| -> Result<Tunnel, String> {
            let bind_port = port(text(&f.port), "监听端口")?.ok_or("请输入监听端口")?;
            let via = match (&f.session, f.other) {
                (Some(id), _) => Via::Session(id.clone()),
                (None, true) => Via::Ssh(SshVia {
                    destination: text(&f.destination),
                    ..SshVia::default()
                }),
                // Typed `user@host` (or a host) in the search without picking a row: use it directly instead of
                // failing with "choose the server" (found in the lab test: it looked like a dead end).
                (None, false) if !text(&f.carrier_query).is_empty() => Via::Ssh(SshVia {
                    destination: text(&f.carrier_query),
                    ..SshVia::default()
                }),
                (None, false) => {
                    return Err("请选择承载隧道的 SSH 服务器。".into());
                }
            };
            let mut t = Tunnel::new(&text(&f.name), f.kind, bind_port, via);
            if let Some(id) = &f.editing
                && let Some(old) = store.get(id)
            {
                t.id = id.clone();
                t.bind_host = old.bind_host.clone();
                t.allow_lan = old.allow_lan;
                t.group = old.group.clone();
            }
            if f.kind != Kind::Dynamic {
                let h = text(&f.target_host);
                t.target_host = (!h.is_empty()).then_some(h);
                t.target_port = port(text(&f.target_port), "目标端口")?;
            }
            t.autostart = f.autostart;
            t.validate().map_err(|e| e.to_string())?;
            Ok(t)
        })();
        let result = built.and_then(|t| {
            let name = t.name.clone();
            if t.id.is_empty() {
                store
                    .add(t)
                    .map(|_| format!("Saved \u{201c}{name}\u{201d}."))
            } else {
                store
                    .update(t)
                    .map(|_| format!("Updated \u{201c}{name}\u{201d}."))
            }
            .map_err(|e| e.to_string())
        });
        match result {
            Ok(msg) => {
                self.form = None;
                self.notice = Some(msg);
                window.focus(&self.focus, cx);
            }
            Err(e) => f.error = Some(e),
        }
        cx.notify();
    }

    fn delete(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.confirm_delete.as_deref() != Some(id) {
            self.confirm_delete = Some(id.to_string());
            cx.notify();
            return;
        }
        self.confirm_delete = None;
        self.runner.stop(id);
        if let Ok(store) = self.store.as_mut()
            && let Err(e) = store.remove(id)
        {
            self.notice = Some(format!("Couldn't delete: {e}"));
        }
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.form.is_none() {
            return;
        }
        match ev.keystroke.key.as_str() {
            "escape" => {
                self.form = None;
                window.focus(&self.focus, cx);
            }
            "enter" => self.save(window, cx),
            "tab" if ev.keystroke.modifiers.shift => window.focus_prev(cx),
            "tab" => window.focus_next(cx),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn chip(
        id: impl Into<gpui::ElementId>,
        on: bool,
        label: impl Into<gpui::SharedString>,
    ) -> gpui::Stateful<gpui::Div> {
        crate::workspace::focusable(div().id(id))
            .h(px(26.0))
            .px_2()
            .flex()
            .items_center()
            .gap_1()
            .rounded(px(size::R_MD))
            .cursor_pointer()
            .border_1()
            .border_color(c(if on {
                color::ACCENT
            } else {
                color::SEPARATOR_STRONG
            }))
            .when(on, |d| d.bg(c(color::SELECTED)))
            .hover(|s| s.bg(c(color::HOVER)))
            .text_size(px(size::UI_SECONDARY))
            .child(label.into())
    }

    /// "Through SSH": the chosen carrier as a summary with Change, or a search over saved SSH sessions.
    fn carrier_picker(&self, f: &Form, cx: &mut Context<Self>) -> gpui::Div {
        if let Some(e) = f
            .session
            .as_deref()
            .and_then(|id| self.sessions.iter().find(|e| e.id == id))
        {
            return div()
                .flex()
                .items_center()
                .gap_2()
                .child(icon("server", 14.0, color::TEXT_SECONDARY))
                .child(div().text_color(c(color::TEXT)).child(e.name.clone()))
                .children(e.environment.as_deref().map(|env| env_plate(env, true)))
                .child(
                    div()
                        .font_family(theme::MONO_FONT)
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::TEXT_SECONDARY))
                        .child(e.label()),
                )
                .child(
                    Self::chip("via-change", false, "更改").on_click(cx.listener(
                        |this, _, window, cx| {
                            if let Some(f) = this.form.as_mut() {
                                f.session = None;
                                f.other = false;
                                window.focus(&f.carrier_query.focus_handle(cx), cx);
                            }
                            cx.notify();
                        },
                    )),
                );
        }
        if f.other {
            return div().flex().items_center().gap_2().child(
                Self::chip("via-saved", false, "改用已存会话").on_click(cx.listener(
                    |this, _, window, cx| {
                        if let Some(f) = this.form.as_mut() {
                            f.other = false;
                            window.focus(&f.carrier_query.focus_handle(cx), cx);
                        }
                        cx.notify();
                    },
                )),
            );
        }
        let q = f.carrier_query.read(cx).text();
        let mut ranked: Vec<(i32, &Entry)> = self
            .ssh_sessions()
            .into_iter()
            .filter_map(|e| {
                let hay = format!("{} {} {}", e.name, e.label(), e.folder.join(" "));
                crate::palette::fuzzy_score(&q, &hay).map(|s| (s, e))
            })
            .collect();
        ranked.sort_by_key(|(s, _)| std::cmp::Reverse(*s));
        let mut list = div().flex().flex_col().gap(px(2.0)).pt_1();
        for (row, (_, e)) in ranked.iter().take(6).enumerate() {
            let id = e.id.clone();
            list = list.child(
                crate::workspace::focusable(div().id(("via", row)))
                    .h(px(28.0))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(px(size::R_SM))
                    .cursor_pointer()
                    .hover(|s| s.bg(c(color::HOVER)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(f) = this.form.as_mut() {
                            f.session = Some(id.clone());
                            f.other = false;
                        }
                        cx.notify();
                    }))
                    .child(icon("server", 14.0, color::TEXT_SECONDARY))
                    .child(div().text_color(c(color::TEXT)).child(e.name.clone()))
                    // ENV_COLOUR_R1 §2.1: the list form (PROD plate, quiet marker, label), as in every list.
                    .children(crate::workspace::env_marker(e.environment.as_deref()))
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .justify_end()
                            .font_family(theme::MONO_FONT)
                            .text_size(px(size::UI_SECONDARY))
                            .text_color(c(color::TEXT_TERTIARY))
                            .child(e.label()),
                    ),
            );
        }
        let typed = q.trim().to_string();
        if typed.contains('@') {
            list = list.child(
                Self::chip("via-typed", false, format!("直接使用 {typed}")).on_click(cx.listener(
                    move |this, _, _, cx| {
                        if let Some(f) = this.form.as_mut() {
                            f.other = true;
                            f.session = None;
                            let t = typed.clone();
                            f.destination.update(cx, |d, cx| d.set_text(&t, cx));
                        }
                        cx.notify();
                    },
                )),
            );
        } else if ranked.is_empty() {
            list = list.child(
                div()
                    .text_size(px(size::UI_SECONDARY))
                    .text_color(c(color::TEXT_TERTIARY))
                    .child("没有匹配的已存 SSH 会话，可输入 user@host 直接指定服务器。"),
            );
        }
        div()
            .flex()
            .flex_col()
            .child(f.carrier_query.clone())
            .child(list)
    }

    fn form_view(&self, f: &Form, cx: &mut Context<Self>) -> gpui::AnyElement {
        let row = |label: &'static str, control: gpui::AnyElement| {
            div()
                .flex()
                .items_center()
                .gap_3()
                .min_h(px(32.0))
                .child(
                    div()
                        .w(px(140.0))
                        .flex_none()
                        .text_color(c(color::TEXT_SECONDARY))
                        .child(label),
                )
                .child(div().flex_1().min_w_0().child(control))
        };
        let mut kinds = div().flex().gap_2();
        for (k, label) in [
            // Short labels: the long ones ran past the form at 1280 px (lab test). The hint under the row explains.
            (Kind::Local, "本地 → 远程"),
            (Kind::Remote, "远程 → 本地"),
            (Kind::Dynamic, "SOCKS 代理"),
        ] {
            kinds = kinds.child(Self::chip(label, f.kind == k, label).on_click(cx.listener(
                move |this, _, _, cx| {
                    if let Some(f) = this.form.as_mut() {
                        f.kind = k;
                    }
                    cx.notify();
                },
            )));
        }
        let carriers = self.carrier_picker(f, cx);
        let autostart = f.autostart;
        let mut d = div()
            .on_key_down(cx.listener(Self::on_key))
            .p_4()
            .rounded(px(8.0))
            .bg(c(color::RAISED))
            .border_1()
            .border_color(c(color::BORDER))
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_size(px(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c(color::TEXT))
                    .child(if f.editing.is_some() {
                        "编辑隧道"
                    } else {
                        "新建隧道"
                    }),
            )
            .child(row("名称", f.name.clone().into_any_element()))
            .child(row("类型", kinds.into_any_element()))
            .child(row(
                "监听端口",
                div().w(px(110.0)).child(f.port.clone()).into_any_element(),
            ));
        if f.kind != Kind::Dynamic {
            d = d.child(row(
                "目标",
                div()
                    .flex()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(f.target_host.clone()))
                    .child(div().w(px(90.0)).child(f.target_port.clone()))
                    .into_any_element(),
            ));
        }
        d = d.child(row("通过 SSH", carriers.into_any_element()));
        if f.other {
            d = d.child(row("SSH 服务器", f.destination.clone().into_any_element()));
        }
        d.child(row(
            "",
            div()
                .id("t-autostart")
                .flex()
                .items_center()
                .gap_2()
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(f) = this.form.as_mut() {
                        f.autostart = !f.autostart;
                    }
                    cx.notify();
                }))
                .child(
                    div()
                        .size(px(16.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(size::R_SM))
                        .border_1()
                        .border_color(c(if autostart {
                            color::ACCENT
                        } else {
                            color::CONTROL_BORDER
                        }))
                        .when(autostart, |d| {
                            d.bg(c(color::ACCENT))
                                .child(icon("check", 12.0, color::ON_FILL))
                        }),
                )
                .child("MyXterm 启动时开启（不适用于 PROD 会话）")
                .into_any_element(),
        ))
        .when_some(f.error.clone(), |d, e| {
            d.child(div().text_color(c(color::ERROR)).child(e))
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(px(size::CAPTION))
                        .text_color(c(color::TEXT_TERTIARY))
                        .child(keycap("↩"))
                        .child(" save   ")
                        .child(keycap("esc"))
                        .child(" cancel   · listens on 127.0.0.1 only · key / agent sign-in"),
                )
                .child(
                    Workspace::button("t-cancel", "close", "取消", false).on_click(cx.listener(
                        |this, _, window, cx| {
                            this.form = None;
                            window.focus(&this.focus, cx);
                            cx.notify();
                        },
                    )),
                )
                .child(
                    Workspace::button("t-save", "check", "保存隧道", true)
                        .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                ),
        )
        .into_any_element()
    }
}

impl Render for TunnelsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut body = div().flex_1().flex().flex_col().gap_3();
        if let Some(n) = &self.notice {
            body = body.child(
                div()
                    .px_3()
                    .py_2()
                    .rounded(px(6.0))
                    .bg(c(color::SURFACE))
                    .text_color(c(color::TEXT_SECONDARY))
                    .child(n.clone()),
            );
        }
        if let Some(f) = &self.form {
            body = body.child(self.form_view(f, cx));
        }
        match &self.store {
            Err(e) => {
                body = body.child(div().text_color(c(color::WARN)).child(format!(
                    "Saved tunnels couldn't be read: {e}. The file was left untouched."
                )))
            }
            Ok(store) if store.tunnels().is_empty() && self.form.is_none() => {
                // DES-007 §5.12: the empty state carries the action itself (the header button hides meanwhile).
                body = body.child(Workspace::empty_state(
                    "link",
                    "尚无隧道",
                    "将远程端口转发到本机（例如跳板机后的数据库或 Web 控制台），或运行 SOCKS 代理。",
                    Workspace::button("t-new-empty", "plus", "新建隧道", true)
                                    .on_click(cx.listener(|this, _, window, cx| this.open_form(None, window, cx))),
                ))
            }
            Ok(store) => {
                let clashes = conflicts(store.tunnels());
                for cl in &clashes {
                    body = body.child(
                        div()
                            .px_3()
                            .py_1()
                            .rounded(px(6.0))
                            .bg(c(color::SURFACE))
                            .text_color(c(color::WARN))
                            .child(format!("Conflict: {cl}")),
                    );
                }
                let mut list = div()
                    .flex()
                    .flex_col()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(c(color::SEPARATOR))
                    .overflow_hidden();
                for (i, t) in store.tunnels().iter().enumerate() {
                    let state = self.states.get(&t.id).cloned().unwrap_or(State::Stopped);
                    let active = state.is_active();
                    let carrier = match &t.via {
                        Via::Session(id) => self
                            .sessions
                            .iter()
                            .find(|e| &e.id == id)
                            .map_or_else(|| "missing session".to_string(), |e| e.name.clone()),
                        Via::Ssh(v) => v.destination.clone(),
                    };
                    let (id1, id2, id3, edit) =
                        (t.id.clone(), t.id.clone(), t.id.clone(), t.clone());
                    let url = t.browser_url().filter(|_| matches!(state, State::Up));
                    let confirming = self.confirm_delete.as_deref() == Some(t.id.as_str());
                    let detail = match &state {
                        State::Failed { reason, .. } => Some(reason.clone()),
                        _ => None,
                    };
                    list = list.child(
                        div()
                            .id(("tun", i))
                            .px_3()
                            .py_2()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .bg(c(color::SURFACE))
                            .when(i > 0, |d| d.border_t_1().border_color(c(color::SEPARATOR)))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .child(state_chip(&state))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .child(
                                                div()
                                                    .text_color(c(color::TEXT))
                                                    .child(t.name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .font_family(theme::MONO_FONT)
                                                    .text_size(px(size::CAPTION))
                                                    .text_color(c(color::TEXT_TERTIARY))
                                                    .child(format!(
                                                        "{} · via {carrier}",
                                                        t.summary()
                                                    )),
                                            ),
                                    )
                                    .when_some(url, |d, url| {
                                        d.child(
                                            Workspace::button("t-open", "globe", "打开", false)
                                                .id(("open", i))
                                                .h(px(28.0))
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    cx.open_url(&url)
                                                })),
                                        )
                                    })
                                    .child(
                                        Workspace::button(
                                            "t-run",
                                            if active { "close" } else { "plug" },
                                            if active { "停止" } else { "启动" },
                                            !active,
                                        )
                                        .id(("run", i))
                                        .h(px(28.0))
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.toggle(&id1, cx)
                                            }),
                                        ),
                                    )
                                    .child(
                                        Workspace::button("t-edit", "gear", "编辑", false)
                                            .id(("edit", i))
                                            .h(px(28.0))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.open_form(Some(edit.clone()), window, cx)
                                            })),
                                    )
                                    .child(
                                        Workspace::button(
                                            "t-del",
                                            "close",
                                            if confirming { "点击删除" } else { "删除" },
                                            false,
                                        )
                                        .id(("del", i))
                                        .h(px(28.0))
                                        .when(confirming, |d| d.text_color(c(color::ERROR)))
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.delete(&id2, cx)
                                            }),
                                        ),
                                    ),
                            )
                            .when_some(detail, |d, r| {
                                d.child(
                                    div()
                                        .pl_1()
                                        .text_size(px(size::CAPTION))
                                        .text_color(c(color::ERROR))
                                        .child(r),
                                )
                            })
                            .when_some(
                                self.last_log
                                    .get(&id3)
                                    .filter(|_| !matches!(state, State::Up))
                                    .cloned(),
                                |d, l| {
                                    d.child(
                                        div()
                                            .pl_1()
                                            .font_family(theme::MONO_FONT)
                                            .text_size(px(size::CAPTION))
                                            .text_color(c(color::TEXT_TERTIARY))
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .child(l),
                                    )
                                },
                            ),
                    );
                }
                body = body.child(list);
            }
        }
        div()
            .id("tunnels")
            .track_focus(&self.focus)
            .size_full()
            .overflow_y_scroll()
            .bg(c(color::TERMINAL))
            .text_size(px(size::UI_TEXT))
            .flex()
            .justify_center()
            .child(
                div()
                    .w_full()
                    .max_w(px(size::TOOL_PAGE))
                    .px_6()
                    .py_6()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_size(px(20.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(c(color::TEXT))
                                            .child("隧道"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(size::UI_SECONDARY))
                                            .text_color(c(color::TEXT_TERTIARY))
                                            .child("SSH 端口转发。关闭此标签页后隧道继续运行，退出 MyXterm 时停止。"),
                                    ),
                            )
                            .when(
                                self.form.is_none()
                                    && self.store.as_ref().is_ok_and(|st| !st.tunnels().is_empty()),
                                |d| {
                                d.child(
                                    Workspace::button("t-new", "plus", "新建隧道", true)
                                        .on_click(cx.listener(|this, _, window, cx| this.open_form(None, window, cx))),
                                )
                            }),
                    )
                    .child(body),
            )
    }
}
