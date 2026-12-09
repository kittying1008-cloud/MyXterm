//! Network tools tab (TOOL-001): ping, TCP port check, DNS lookup, traceroute and Wake-on-LAN, run from this
//! computer through `myxterm-nettools`.
//!
//! Nothing runs until the user presses Run (or ↩). Each run lives on its own worker thread; this view only receives
//! its events, so the UI never waits on the network. Every tool keeps its own last result, and switching tools never
//! stops a run. Results are bounded by the engine (≤ 100 echoes, ≤ 64 ports, 30 hops) and again here (`MAX_ROWS`).
//! Idle cost is zero: no timers, no animation; the RTT bars and the sparkline are static shapes.

use crate::assets::icon;
use crate::text_input::TextInput;
use crate::theme::{self, c, color, size};
use crate::workspace::{Workspace, keycap};
use futures::StreamExt;
use gpui::{
    App, ClipboardItem, Context, Entity, FocusHandle, Focusable, FontWeight, KeyDownEvent, Task,
    Window, div, prelude::*, px,
};
use myxterm_nettools::{
    self as nt, Event, Hop, Outcome, PingEvent, PingOptions, PingSummary, PortState, Run,
};

/// Most result rows kept per tool (the engine already bounds every tool below this).
const MAX_ROWS: usize = 400;
/// Width of the RTT bar track, in logical pixels.
const BAR_W: f32 = 140.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tool {
    Ping,
    Ports,
    Dns,
    Trace,
    Wol,
}

const TOOLS: [(Tool, &str, &str); 5] = [
    (Tool::Ping, "Ping", "clock"),
    (Tool::Ports, "端口检查", "plug"),
    (Tool::Dns, "DNS", "globe"),
    (Tool::Trace, "路由追踪", "link"),
    (Tool::Wol, "Wake-on-LAN", "bolt"),
];

impl Tool {
    fn index(self) -> usize {
        self as usize
    }

    fn name(self) -> &'static str {
        TOOLS[self.index()].1
    }
}

#[derive(Clone, PartialEq)]
enum Status {
    Idle,
    Running,
    Done,
    Stopped,
    TimedOut,
    Failed(String),
}

enum Row {
    Command(String),
    Note(String),
    Reply(nt::Reply),
    Lost { seq: u32, reason: Option<String> },
    Summary(PingSummary),
    Port { port: u16, state: Option<PortState> },
    Addr { kind: &'static str, ip: String },
    Timing(f64),
    Hop(Hop),
    Wol(String),
}

#[derive(Default)]
struct ToolState {
    rows: Vec<Row>,
    status: Option<Status>,
    run: Option<Run>,
    /// Largest RTT so far (scales the ping bars; only grows during a run).
    max_rtt: f64,
    /// Per-echo RTTs for the sparkline (`None` = lost), in sequence order.
    spark: Vec<Option<f64>>,
    truncated: bool,
    _task: Option<Task<()>>,
}

impl ToolState {
    fn status(&self) -> Status {
        self.status.clone().unwrap_or(Status::Idle)
    }

    fn push(&mut self, row: Row) {
        if self.rows.len() < MAX_ROWS {
            self.rows.push(row);
        } else {
            self.truncated = true;
        }
    }
}

pub struct NettoolsView {
    tool: Tool,
    states: [ToolState; 5],
    target: Entity<TextInput>,
    count: Entity<TextInput>,
    ports: Entity<TextInput>,
    mac: Entity<TextInput>,
    broadcast: Entity<TextInput>,
    resolve_names: bool,
    /// The selected session's host, offered as a one-click target when it isn't the current one.
    suggestion: Option<String>,
    error: Option<String>,
    copied: bool,
    focus: FocusHandle,
}

impl Focusable for NettoolsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn fmt_ms(v: f64) -> String {
    if v < 10.0 {
        format!("{v:.2} ms")
    } else if v < 100.0 {
        format!("{v:.1} ms")
    } else {
        format!("{v:.0} ms")
    }
}

impl NettoolsView {
    /// `prefill`: a host to put in the target field (the selected session's host). Nothing runs.
    pub fn new(prefill: Option<String>, cx: &mut Context<Self>) -> NettoolsView {
        let field = |placeholder: &str, value: &str, max: usize, cx: &mut Context<Self>| {
            let (p, v) = (placeholder.to_string(), value.to_string());
            cx.new(move |cx| {
                TextInput::new(&p, &v, cx)
                    .mono()
                    .first_line_paste()
                    .max_len(max)
            })
        };
        NettoolsView {
            tool: Tool::Ping,
            states: Default::default(),
            target: field(
                "host name or IP, e.g. 192.0.2.10 or switch01.lab.example",
                prefill.as_deref().unwrap_or(""),
                253,
                cx,
            ),
            count: field("4", "4", 3, cx),
            ports: field("e.g. 22,80,443,3389,8000-8010", "22,80,443", 200, cx),
            mac: field("e.g. 00:11:22:33:44:55 or 0011.2233.4455", "", 32, cx),
            broadcast: field("255.255.255.255", "", 15, cx),
            resolve_names: false,
            suggestion: None,
            error: None,
            copied: false,
            focus: cx.focus_handle(),
        }
    }

    /// Offers `host` (the selected session's) as a target when the tab is shown again. Never runs anything.
    pub fn suggest(&mut self, host: Option<String>, cx: &mut Context<Self>) {
        let current = self.target.read(cx).text();
        self.suggestion = host.filter(|h| !h.is_empty() && *h != current.trim());
        cx.notify();
    }

    fn state(&self) -> &ToolState {
        &self.states[self.tool.index()]
    }

    fn select(&mut self, tool: Tool, window: &mut Window, cx: &mut Context<Self>) {
        self.tool = tool;
        self.error = None;
        self.copied = false;
        let field = if tool == Tool::Wol {
            &self.mac
        } else {
            &self.target
        };
        window.focus(&field.focus_handle(cx), cx);
        cx.notify();
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        let tool = self.tool;
        if self.states[tool.index()].run.is_some() {
            return;
        }
        self.error = None;
        self.copied = false;
        let text = |e: &Entity<TextInput>, cx: &Context<Self>| e.read(cx).text().trim().to_string();
        let target = text(&self.target, cx);
        // The engine's events arrive on its worker thread; forward them to this view on the UI thread.
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<Event>();
        let notify = move |e| {
            let _ = tx.unbounded_send(e);
        };
        let started = match tool {
            Tool::Ping => match text(&self.count, cx).parse::<u32>() {
                Ok(n @ 1..=100) => nt::ping(
                    &target,
                    PingOptions {
                        count: n,
                        ..PingOptions::default()
                    },
                    notify,
                ),
                _ => Err("次数：请输入 1 至 100 的数字。".into()),
            },
            Tool::Ports => nt::port_check(
                &target,
                &text(&self.ports, cx),
                nt::port::DEFAULT_TIMEOUT,
                notify,
            ),
            Tool::Dns => nt::dns_lookup(&target, notify),
            Tool::Trace => nt::traceroute(&target, self.resolve_names, notify),
            Tool::Wol => nt::wake_on_lan(&text(&self.mac, cx), &text(&self.broadcast, cx), notify),
        };
        match started {
            Err(e) => self.error = Some(e),
            Ok(run) => {
                let task = cx.spawn(async move |this, cx| {
                    while let Some(e) = rx.next().await {
                        if this.update(cx, |v, cx| v.handle(tool, e, cx)).is_err() {
                            break;
                        }
                    }
                });
                // Replacing the state drops the previous run's task and handle.
                self.states[tool.index()] = ToolState {
                    status: Some(Status::Running),
                    run: Some(run),
                    _task: Some(task),
                    ..ToolState::default()
                };
            }
        }
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(run) = &self.states[self.tool.index()].run {
            run.stop(); // the engine kills the tool and reports Finished(Stopped)
        }
        cx.notify();
    }

    fn handle(&mut self, tool: Tool, e: Event, cx: &mut Context<Self>) {
        let st = &mut self.states[tool.index()];
        match e {
            Event::Started(cmd) => st.push(Row::Command(cmd)),
            Event::Note(n) => st.push(Row::Note(n)),
            Event::Ping(PingEvent::Reply(r)) => {
                st.max_rtt = st.max_rtt.max(r.rtt_ms);
                st.spark.push(Some(r.rtt_ms));
                st.push(Row::Reply(r));
            }
            Event::Ping(PingEvent::Lost { seq, reason }) => {
                st.spark.push(None);
                st.push(Row::Lost { seq, reason });
            }
            Event::PingSummary(s) => st.push(Row::Summary(s)),
            Event::PortsPlanned { ports, .. } => {
                for port in ports {
                    st.push(Row::Port { port, state: None });
                }
            }
            Event::Port(r) => {
                if let Some(Row::Port { state, .. }) = st
                    .rows
                    .iter_mut()
                    .find(|row| matches!(row, Row::Port { port, .. } if *port == r.port))
                {
                    *state = Some(r.state);
                }
            }
            Event::Dns(a) => {
                for ip in a.v4 {
                    st.push(Row::Addr {
                        kind: "A",
                        ip: ip.to_string(),
                    });
                }
                for ip in a.v6 {
                    st.push(Row::Addr {
                        kind: "AAAA",
                        ip: ip.to_string(),
                    });
                }
                st.push(Row::Timing(a.elapsed_ms));
            }
            Event::Hop(h) => st.push(Row::Hop(h)),
            Event::WolSent { mac, to, copies } => st.push(Row::Wol(format!(
                "Sent {copies} magic packets for {mac} to {to}. The computer should wake within a few seconds if Wake-on-LAN is enabled on it."
            ))),
            Event::Finished(o) => {
                st.run = None;
                st.status = Some(match o {
                    Outcome::Done => Status::Done,
                    Outcome::Stopped => Status::Stopped,
                    Outcome::TimedOut => Status::TimedOut,
                    Outcome::Failed(m) => Status::Failed(m),
                });
            }
        }
        cx.notify();
    }

    fn results_text(&self) -> String {
        let st = self.state();
        let mut out = format!(
            "MyXterm {} \u{2014} {}\n",
            self.tool.name(),
            status_label(&st.status())
        );
        for row in &st.rows {
            out.push_str(&row_text(row));
            out.push('\n');
        }
        if st.truncated {
            out.push_str("(more results were not kept)\n");
        }
        out
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        if k.modifiers.platform || k.modifiers.control || k.modifiers.alt {
            return;
        }
        match k.key.as_str() {
            "enter" if self.state().run.is_none() => self.start(cx),
            "escape" if self.state().run.is_some() => self.stop(cx),
            "tab" if k.modifiers.shift => window.focus_prev(cx),
            "tab" => window.focus_next(cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn form(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let row = |label: &'static str, control: gpui::AnyElement| {
            div()
                .flex()
                .items_center()
                .gap_3()
                .min_h(px(32.0))
                .child(
                    div()
                        .w(px(110.0))
                        .flex_none()
                        .text_color(c(color::TEXT_SECONDARY))
                        .child(label),
                )
                .child(div().flex_1().min_w_0().child(control))
        };
        let caption = |text: &'static str| {
            div()
                .text_size(px(size::UI_SECONDARY))
                .text_color(c(color::TEXT_TERTIARY))
                .child(text)
        };
        let mut d = div()
            .p_4()
            .rounded(px(crate::theme::size::R_LG))
            .bg(c(color::SURFACE))
            .border_1()
            .border_color(c(color::BORDER))
            .flex()
            .flex_col()
            .gap_2();
        if self.tool != Tool::Wol {
            d = d.child(row("目标", self.target.clone().into_any_element()));
            if let Some(host) = self.suggestion.clone() {
                let h = host.clone();
                d = d.child(row(
                    "",
                    div()
                        .id("nt-suggest")
                        .flex()
                        .items_center()
                        .gap_1()
                        .cursor_pointer()
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::ACCENT))
                        .hover(|s| s.underline())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let h = h.clone();
                            this.target.update(cx, |t, cx| t.set_text(&h, cx));
                            this.suggestion = None;
                            cx.notify();
                        }))
                        .child(icon("server", 12.0, color::ACCENT))
                        .child(format!("Use the selected session's host: {host}"))
                        .into_any_element(),
                ));
            }
        }
        match self.tool {
            Tool::Ping => {
                d = d.child(row(
                    "次数",
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().w(px(64.0)).child(self.count.clone()))
                        .child(caption(
                            "echo requests (1\u{2013}100), 2 s wait for each reply",
                        ))
                        .into_any_element(),
                ));
            }
            Tool::Ports => {
                d = d
                    .child(row("端口", self.ports.clone().into_any_element()))
                    .child(row(
                        "",
                        caption("Up to 64 ports, 16 at a time, 3 s each. A reachability check with a full TCP connect, not a port scanner: no SYN scans, no host ranges.")
                            .into_any_element(),
                    ));
            }
            Tool::Dns => {
                d = d.child(row(
                    "",
                    caption("A and AAAA records from this computer's resolver (hosts file, VPN DNS included). Reverse (PTR) lookup isn't available yet.")
                        .into_any_element(),
                ));
            }
            Tool::Trace => {
                let on = self.resolve_names;
                d = d.child(row(
                    "",
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .id("nt-resolve")
                                .flex()
                                .items_center()
                                .gap_2()
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.resolve_names = !this.resolve_names;
                                    cx.notify();
                                }))
                                .child(
                                    div()
                                        .size(px(16.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(px(4.0))
                                        .border_1()
                                        .border_color(c(if on { color::ACCENT } else { color::CONTROL_BORDER }))
                                        .when(on, |d| d.bg(c(color::ACCENT)).child(icon("check", 12.0, color::ON_FILL))),
                                )
                                .child("解析路由节点名称（较慢）"),
                        )
                        .child(caption("Up to 30 hops, 3 probes per hop, 2 s wait, using this computer's traceroute."))
                        .into_any_element(),
                ));
            }
            Tool::Wol => {
                d = d
                    .child(row("MAC 地址", self.mac.clone().into_any_element()))
                    .child(row("广播地址", self.broadcast.clone().into_any_element()))
                    .child(row(
                        "",
                        caption("Sends 3 magic packets to UDP port 9. Reaches the local network (or a directed broadcast such as 192.0.2.255 that your router forwards).")
                            .into_any_element(),
                    ));
            }
        }
        let running = self.state().run.is_some();
        let has_rows = !self.state().rows.is_empty();
        d.when_some(self.error.clone(), |d, e| {
            d.child(div().text_color(c(color::ERROR)).child(e))
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .pt_1()
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(px(size::CAPTION))
                        .text_color(c(color::TEXT_TERTIARY))
                        .child(keycap("↩"))
                        .child(if self.tool == Tool::Wol {
                            " send   "
                        } else {
                            " run   "
                        })
                        .child(keycap("esc"))
                        .child(" stop"),
                )
                .child(
                    Workspace::button(
                        "nt-copy",
                        if self.copied { "check" } else { "copy" },
                        if self.copied {
                            "已复制"
                        } else {
                            "复制结果"
                        },
                        false,
                    )
                    .when(!has_rows, |d| d.opacity(0.5))
                    .when(has_rows, |d| {
                        d.on_click(cx.listener(|this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(this.results_text()));
                            this.copied = true;
                            cx.notify();
                        }))
                    }),
                )
                .child(if running {
                    Workspace::button("nt-stop", "close", "停止", false)
                        .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
                } else {
                    Workspace::button(
                        "nt-run",
                        "chevron-right",
                        if self.tool == Tool::Wol {
                            "发送"
                        } else {
                            "运行"
                        },
                        true,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.start(cx)))
                }),
        )
        .into_any_element()
    }

    fn results(&self) -> gpui::AnyElement {
        let st = self.state();
        let status = st.status();
        if status == Status::Idle {
            return div()
                .pt_6()
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .text_color(c(color::TEXT_TERTIARY))
                .child(icon(TOOLS[self.tool.index()].2, 28.0, color::TEXT_TERTIARY))
                .child("结果将显示在此处，点击“运行”后才会开始。")
                .into_any_element();
        }
        let (label_color, label) = (status_color(&status), status_label(&status));
        let mut list = div()
            .flex()
            .flex_col()
            .rounded(px(8.0))
            .border_1()
            .border_color(c(color::SEPARATOR))
            .bg(c(color::SURFACE))
            .px_3()
            .py_2()
            .gap(px(2.0))
            .font_family(theme::MONO_FONT)
            .text_size(px(size::UI_SECONDARY))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .pb_1()
                    .font_family(theme::UI_FONT)
                    .child(div().size(px(8.0)).rounded_full().bg(c(label_color)))
                    .child(
                        div()
                            .text_color(c(label_color))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(label),
                    ),
            );
        for row in &st.rows {
            list = list.child(self.row_view(row, st));
        }
        if st.truncated {
            list = list.child(
                div()
                    .text_color(c(color::TEXT_TERTIARY))
                    .child("(more results were not kept)"),
            );
        }
        list.into_any_element()
    }

    fn row_view(&self, row: &Row, st: &ToolState) -> gpui::AnyElement {
        let line = || div().flex().items_center().gap_3().min_h(px(18.0));
        let cell = |w: f32, text: String, col: u32| {
            div().w(px(w)).flex_none().text_color(c(col)).child(text)
        };
        match row {
            Row::Command(cmd) => line()
                .text_color(c(color::TEXT_TERTIARY))
                .child(format!("$ {cmd}"))
                .into_any_element(),
            Row::Note(n) => line()
                .text_color(c(color::TEXT_SECONDARY))
                .child(n.clone())
                .into_any_element(),
            Row::Reply(r) => {
                let frac = if st.max_rtt > 0.0 {
                    (r.rtt_ms / st.max_rtt).clamp(0.02, 1.0)
                } else {
                    0.02
                };
                line()
                    .child(cell(70.0, format!("seq {}", r.seq), color::TEXT_TERTIARY))
                    .child(cell(
                        64.0,
                        r.ttl.map_or_else(String::new, |t| format!("ttl {t}")),
                        color::TEXT_TERTIARY,
                    ))
                    .child(cell(
                        80.0,
                        if r.below {
                            format!("<{}", fmt_ms(r.rtt_ms))
                        } else {
                            fmt_ms(r.rtt_ms)
                        },
                        color::TEXT,
                    ))
                    .child(
                        div()
                            .w(px(BAR_W))
                            .h(px(6.0))
                            .rounded(px(3.0))
                            .bg(c(color::SEPARATOR))
                            .child(
                                div()
                                    .h_full()
                                    .w(px(BAR_W * frac as f32))
                                    .rounded(px(3.0))
                                    .bg(c(color::ACCENT)),
                            ),
                    )
                    .into_any_element()
            }
            Row::Lost { seq, reason } => line()
                .child(cell(70.0, format!("seq {seq}"), color::TEXT_TERTIARY))
                .child(div().text_color(c(color::WARN)).child(match reason {
                    Some(r) => format!("no reply \u{2014} {r}"),
                    None => "timeout, no reply".to_string(),
                }))
                .into_any_element(),
            Row::Summary(s) => {
                let max = st.spark.iter().flatten().copied().fold(0.0, f64::max);
                let mut spark = div().flex().items_end().gap(px(1.0)).h(px(18.0));
                for v in st.spark.iter().take(100) {
                    spark = spark.child(match v {
                        Some(v) => div()
                            .w(px(3.0))
                            .h(px((if max > 0.0 {
                                (v / max).clamp(0.1, 1.0)
                            } else {
                                0.1
                            } * 18.0) as f32))
                            .bg(c(color::ACCENT)),
                        None => div()
                            .w(px(3.0))
                            .h(px(18.0))
                            .bg(c(color::ERROR))
                            .opacity(0.6),
                    });
                }
                div()
                    .pt_1()
                    .mt_1()
                    .border_t_1()
                    .border_color(c(color::SEPARATOR))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_color(c(if s.received == s.sent {
                                color::OK
                            } else if s.received == 0 {
                                color::ERROR
                            } else {
                                color::WARN
                            }))
                            .child(summary_text(s)),
                    )
                    .when(!st.spark.is_empty(), |d| d.child(spark))
                    .into_any_element()
            }
            Row::Port { port, state } => {
                let (col, text) = match state {
                    None => (color::TEXT_TERTIARY, "\u{2026}".to_string()),
                    Some(PortState::Open(ms)) => (color::OK, format!("open      {}", fmt_ms(*ms))),
                    Some(PortState::Closed) => (
                        color::TEXT_SECONDARY,
                        "closed    (connection refused)".into(),
                    ),
                    Some(PortState::Filtered) => (
                        color::WARN,
                        "filtered  (no answer before the timeout)".into(),
                    ),
                    Some(PortState::Error(e)) => (color::ERROR, format!("error     {e}")),
                };
                line()
                    .child(cell(80.0, format!("{port}/tcp"), color::TEXT))
                    .child(div().text_color(c(col)).child(text))
                    .into_any_element()
            }
            Row::Addr { kind, ip } => line()
                .child(cell(48.0, (*kind).to_string(), color::TEXT_TERTIARY))
                .child(div().text_color(c(color::TEXT)).child(ip.clone()))
                .into_any_element(),
            Row::Timing(ms) => line()
                .text_color(c(color::TEXT_TERTIARY))
                .child(format!("answered in {}", fmt_ms(*ms)))
                .into_any_element(),
            Row::Hop(h) => line()
                .child(cell(
                    28.0,
                    h.hop.map_or_else(String::new, |n| n.to_string()),
                    color::TEXT_TERTIARY,
                ))
                .child(cell(
                    300.0,
                    hop_addr(h),
                    if h.silent() {
                        color::TEXT_TERTIARY
                    } else {
                        color::TEXT
                    },
                ))
                .child(
                    div()
                        .text_color(c(color::TEXT_SECONDARY))
                        .child(hop_rtts(h)),
                )
                .into_any_element(),
            Row::Wol(text) => line()
                .text_color(c(color::OK))
                .child(text.clone())
                .into_any_element(),
        }
    }
}

fn status_label(s: &Status) -> String {
    match s {
        Status::Idle => "就绪".into(),
        Status::Running => "正在运行…".into(),
        Status::Done => "完成".into(),
        Status::Stopped => "已停止".into(),
        Status::TimedOut => "Timed out (the run's time limit was reached)".into(),
        Status::Failed(m) => format!("错误：{m}"),
    }
}

fn status_color(s: &Status) -> u32 {
    match s {
        Status::Idle | Status::Stopped => color::TEXT_SECONDARY,
        Status::Running => color::ACCENT,
        Status::Done => color::OK,
        Status::TimedOut => color::WARN,
        Status::Failed(_) => color::ERROR,
    }
}

fn summary_text(s: &PingSummary) -> String {
    let mut t = format!(
        "{} sent \u{00b7} {} received \u{00b7} {:.0}% loss",
        s.sent,
        s.received,
        s.loss_pct()
    );
    if let (Some(min), Some(avg), Some(max)) = (s.min_ms, s.avg_ms, s.max_ms) {
        t.push_str(&format!(
            " \u{00b7} min/avg/max {min:.2}/{avg:.2}/{max:.2} ms"
        ));
    }
    t
}

fn hop_addr(h: &Hop) -> String {
    match (&h.host, h.ip) {
        (Some(name), Some(ip)) => format!("{name} ({ip})"),
        (Some(name), None) => name.clone(),
        (None, Some(ip)) => ip.to_string(),
        (None, None) => h.note.clone().unwrap_or_else(|| "* no answer".into()),
    }
}

fn hop_rtts(h: &Hop) -> String {
    let mut t = h
        .rtts
        .iter()
        .map(|r| r.map_or_else(|| "*".to_string(), fmt_ms))
        .collect::<Vec<_>>()
        .join("  ");
    if let Some(n) = h.note.as_ref().filter(|n| n.starts_with('!')) {
        t.push_str("  ");
        t.push_str(n);
    }
    t
}

fn row_text(row: &Row) -> String {
    match row {
        Row::Command(c) => format!("$ {c}"),
        Row::Note(n) => n.clone(),
        Row::Reply(r) => format!(
            "seq {:<4} {:<8} {}{}",
            r.seq,
            r.ttl.map_or_else(String::new, |t| format!("ttl {t}")),
            if r.below { "<" } else { "" },
            fmt_ms(r.rtt_ms)
        ),
        Row::Lost { seq, reason } => format!(
            "seq {seq:<4} no reply{}",
            reason
                .as_ref()
                .map_or_else(String::new, |r| format!(" ({r})"))
        ),
        Row::Summary(s) => summary_text(s),
        Row::Port { port, state } => format!(
            "{:<10} {}",
            format!("{port}/tcp"),
            match state {
                None => "not checked".to_string(),
                Some(PortState::Open(ms)) => format!("open ({})", fmt_ms(*ms)),
                Some(PortState::Closed) => "closed".into(),
                Some(PortState::Filtered) => "filtered (timeout)".into(),
                Some(PortState::Error(e)) => format!("error: {e}"),
            }
        ),
        Row::Addr { kind, ip } => format!("{kind:<5} {ip}"),
        Row::Timing(ms) => format!("answered in {}", fmt_ms(*ms)),
        Row::Hop(h) => format!(
            "{:>2}  {:<45} {}",
            h.hop.map_or_else(String::new, |n| n.to_string()),
            hop_addr(h),
            hop_rtts(h)
        ),
        Row::Wol(t) => t.clone(),
    }
}

impl Render for NettoolsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = div().flex().items_center().gap_3().child(
            div()
                .flex_1()
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_size(px(20.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c(color::TEXT))
                        .child("网络工具"),
                )
                .child(
                    div()
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::TEXT_TERTIARY))
                        .child(format!(
                            "从 {} 运行。点击“运行”后才会发送请求。",
                            crate::platform::local_label()
                        )),
                ),
        );
        // DES-007 §5.12: the tool picker is one segmented control.
        let mut segments = div()
            .flex()
            .flex_wrap()
            .p(px(2.0))
            .gap(px(2.0))
            .rounded(px(crate::theme::size::R_LG))
            .bg(c(if crate::theme::theme() == crate::theme::Theme::Light {
                color::HOVER
            } else {
                color::APP
            }));
        for (i, (tool, label, icon_name)) in TOOLS.iter().copied().enumerate() {
            let on = self.tool == tool;
            let busy = self.states[i].run.is_some();
            segments = segments.child(
                crate::workspace::focusable(div().id(("nt-tool", i)))
                    .h(px(28.0))
                    .px_3()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(px(crate::theme::size::R_MD))
                    .cursor_pointer()
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .when(on, |d| {
                        d.bg(c(color::RAISED))
                            .border_1()
                            .border_color(c(color::BORDER))
                            .shadow(crate::theme::elevation(1))
                    })
                    .when(!on, |d| d.hover(|s| s.text_color(c(color::TEXT))))
                    .text_color(c(if on {
                        color::TEXT
                    } else {
                        color::TEXT_SECONDARY
                    }))
                    .on_click(cx.listener(move |this, _, window, cx| this.select(tool, window, cx)))
                    .child(icon(
                        icon_name,
                        14.0,
                        if on {
                            color::ACCENT
                        } else {
                            color::TEXT_TERTIARY
                        },
                    ))
                    .child(label)
                    // A running tool is marked (static dot, no animation).
                    .when(busy, |d| {
                        d.child(div().size(px(6.0)).rounded_full().bg(c(color::ACCENT)))
                    }),
            );
        }
        div()
            .id("nettools")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .size_full()
            .overflow_y_scroll()
            .bg(c(color::TERMINAL))
            .text_size(px(size::UI_TEXT))
            .text_color(c(color::TEXT))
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
                    .child(header)
                    .child(segments)
                    .child(self.form(cx))
                    .child(self.results()),
            )
    }
}

impl Drop for NettoolsView {
    fn drop(&mut self) {
        // Closing the tab stops every run (each `Run` stops on drop; explicit for clarity).
        for st in &self.states {
            if let Some(r) = &st.run {
                r.stop();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copied_text_is_plain_and_complete() {
        let reply = Row::Reply(nt::Reply {
            seq: 1,
            rtt_ms: 0.5,
            below: true,
            ttl: Some(64),
        });
        assert_eq!(row_text(&reply), "seq 1    ttl 64   <0.50 ms");
        let lost = Row::Lost {
            seq: 2,
            reason: None,
        };
        assert_eq!(row_text(&lost), "seq 2    no reply");
        let port = Row::Port {
            port: 22,
            state: Some(PortState::Closed),
        };
        assert_eq!(row_text(&port), "22/tcp     closed");
        let s = PingSummary {
            sent: 4,
            received: 3,
            min_ms: Some(1.0),
            avg_ms: Some(2.0),
            max_ms: Some(3.0),
        };
        assert_eq!(
            summary_text(&s),
            "4 sent \u{00b7} 3 received \u{00b7} 25% loss \u{00b7} min/avg/max 1.00/2.00/3.00 ms"
        );
        let hop = Hop {
            hop: Some(3),
            host: None,
            ip: None,
            rtts: vec![None, None, None],
            note: None,
        };
        assert!(row_text(&Row::Hop(hop)).contains("* no answer"));
    }

    #[test]
    fn tools_table_matches_the_enum() {
        for (i, (tool, _, _)) in TOOLS.iter().enumerate() {
            assert_eq!(tool.index(), i);
        }
    }
}
