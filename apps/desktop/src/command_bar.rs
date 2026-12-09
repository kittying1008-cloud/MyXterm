//! The command bar (DES-006): one 34 px row across the top of the window, the same on every OS.
//!
//! Left to right: the macOS traffic lights (macOS) or the menu titles Session · Edit · View · Pane · Tools · Help
//! (Windows/Linux; macOS has them in the native menu bar), ten labelled buttons in four groups, empty space that drags
//! the window, the command search, the pin button, and — only when the compositor wants client-side decorations
//! (GNOME Wayland) — minimize / maximize / close.
//!
//! Pinned, it is a layout row. Unpinned, it takes no space and appears as an overlay only on an explicit request
//! (☰ in the tab bar, the palette or the View menu): it never resizes a terminal and never takes focus on its own.
//! Narrow windows never wrap, clip or ellipsise it: [`fit`] drops the search text, then labels group by group, then
//! folds the menu titles into ☰, then moves buttons into "»".

use super::*;
use gpui::{CursorStyle, Decorations, ResizeEdge, SharedString};

/// Element ids of the menu titles (and of their rows in the folded ☰ list), in `palette::MENUS` order.
pub(super) const MENU_IDS: [&str; 6] = [
    "mb-session",
    "mb-edit",
    "mb-view",
    "mb-pane",
    "mb-tools",
    "mb-help",
];

/// A bar button: a command from the shared table (`palette::commands`) with a short label and its group.
struct Btn {
    cmd: &'static str,
    id: &'static str,
    label: &'static str,
    group: usize,
}

const BUTTONS: [Btn; 10] = [
    Btn {
        cmd: "a-new",
        id: "cb-new",
        label: "新建会话",
        group: 0,
    },
    Btn {
        cmd: "a-connect",
        id: "cb-connect",
        label: "连接",
        group: 0,
    },
    Btn {
        cmd: "a-local",
        id: "cb-local",
        label: "本地",
        group: 0,
    },
    Btn {
        cmd: "a-split-r",
        id: "cb-split",
        label: "分屏",
        group: 1,
    },
    Btn {
        cmd: "a-multi",
        id: "cb-multi",
        label: "同步输入",
        group: 1,
    },
    Btn {
        cmd: "a-files",
        id: "cb-files",
        label: "文件",
        group: 2,
    },
    Btn {
        cmd: "a-find",
        id: "cb-find",
        label: "查找",
        group: 2,
    },
    Btn {
        cmd: "a-tunnels",
        id: "cb-tunnels",
        label: "隧道",
        group: 3,
    },
    Btn {
        cmd: "a-nettools",
        id: "cb-network",
        label: "网络",
        group: 3,
    },
    Btn {
        cmd: "a-creds",
        id: "cb-creds",
        label: "凭据",
        group: 3,
    },
];
const GROUPS: usize = 4;

/// APP_REVIEW_R1 #7: the field names its scope; the tooltip adds "or type user@host to connect".
const SEARCH_LABEL: &str = "搜索标签页、主机或命令";
/// Fixed sizes (logical px) used both to render and to decide what fits.
const PAD: f32 = 8.0; // row padding at each end
const ICON_BTN: f32 = 30.0; // icon-only button (16 px icon + padding)
const LABEL_GAP: f32 = 6.0; // icon → label
const SEP: f32 = 17.0; // group separator: 1 px line, 8 px margin each side (R3 C3)
const ROW_GAP: f32 = 2.0; // flex gap between the bar's items
const MENU_PAD: f32 = 16.0; // horizontal padding of a menu title
const CAPTION_BTN: f32 = 40.0; // a drawn window control
const MIN_DRAG: f32 = 48.0; // empty space always left for dragging the window
const SEARCH_W: f32 = 220.0; // the search field's minimum width with its text (DES-007 R2 #11)
const SEARCH_PAD: f32 = 7.0; // the field's horizontal padding
const SEARCH_ICON: f32 = 14.0;
/// The shortcut keycaps at the field's right end (16 px caps, 2 px apart): "⌘ K" or "Ctrl ⇧ K".
const SEARCH_CAPS: f32 = if crate::platform::IS_MAC { 34.0 } else { 70.0 };

/// Width of the search field showing its text and shortcut, so neither is ever clipped.
fn search_field_w(text_w: f32) -> f32 {
    (2.0 * SEARCH_PAD + SEARCH_ICON + LABEL_GAP + text_w + LABEL_GAP + SEARCH_CAPS).max(SEARCH_W)
}

/// Measured text widths (UI font, 12 px), computed once.
pub(super) struct Metrics {
    labels: [f32; BUTTONS.len()],
    menus: [f32; 6],
    search: f32,
}

/// What fits in the bar at a given width.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Fit {
    pub search_text: bool,
    /// Labels shown, per group.
    pub labels: [bool; GROUPS],
    /// Menu titles folded into ☰ (Windows/Linux only).
    pub menus_folded: bool,
    /// Buttons shown; the rest are in the "»" menu.
    pub visible: usize,
}

/// Inputs of [`fit`], so it can be tested without a window.
pub(crate) struct FitInput<'a> {
    pub avail: f32,
    /// Fixed width on the left (traffic lights on macOS, 0 elsewhere).
    pub lead: f32,
    /// Width of the menu titles, or `None` when there are none (macOS).
    pub menus: Option<f32>,
    pub label_w: &'a [f32],
    pub groups: &'a [usize],
    pub search_text_w: f32,
    /// Pin button, drawn window controls: always shown.
    pub trailing: f32,
    pub labels_on: bool,
}

/// Decides what the bar shows at `avail` px: drop the search text, then labels group by group from the right, then
/// fold the menu titles, then move buttons into "»" from the right. Never wraps or clips.
pub(crate) fn fit(i: &FitInput) -> Fit {
    let n = i.label_w.len();
    let mut f = Fit {
        search_text: true,
        labels: [i.labels_on; GROUPS],
        menus_folded: false,
        visible: n,
    };
    let width = |f: &Fit| -> f32 {
        let mut w = PAD * 2.0 + i.lead + i.trailing + MIN_DRAG;
        w += match (i.menus, f.menus_folded) {
            (None, _) => 0.0,
            (Some(_), true) => ICON_BTN,
            (Some(m), false) => m,
        };
        for b in 0..f.visible {
            w += ICON_BTN;
            if f.labels[i.groups[b]] {
                w += LABEL_GAP + i.label_w[b];
            }
            if b > 0 && i.groups[b] != i.groups[b - 1] {
                w += SEP;
            }
        }
        if f.visible < n {
            w += ICON_BTN; // »
        }
        w += if f.search_text {
            search_field_w(i.search_text_w)
        } else {
            ICON_BTN
        };
        w
    };
    if width(&f) <= i.avail {
        return f;
    }
    f.search_text = false;
    for g in (0..GROUPS).rev() {
        if width(&f) <= i.avail {
            return f;
        }
        f.labels[g] = false;
    }
    if width(&f) <= i.avail {
        return f;
    }
    if i.menus.is_some() {
        f.menus_folded = true;
    }
    while f.visible > 0 && width(&f) > i.avail {
        f.visible -= 1;
    }
    f
}

/// Why the Files button is greyed (and the menus' / palette's reason for the same command).
pub(crate) const FILES_NEEDS_SSH: &str = "请选择 SSH 窗格以打开对应文件";

/// The Files button's state (APP_REVIEW_R1 #11): enabled and naming the bound target when the focused pane is an
/// SSH pane; greyed with the reason otherwise. An open panel can always be closed, so the button stays enabled
/// while the dock shows even without an SSH pane. `target`: the focused pane's `user@host` (and hop chain) and
/// whether it is PROD (UI_SPEC §5: PROD is named wherever the target is).
pub(crate) fn files_button(
    target: Option<(&str, bool)>,
    dock_open: bool,
    keys: &str,
) -> (bool, String) {
    match (target, dock_open) {
        (Some((label, prod)), _) => (
            true,
            format!(
                "{label} 的文件{}  {keys}",
                if prod { " (PROD)" } else { "" }
            ),
        ),
        (None, true) => (true, format!("隐藏文件面板。{FILES_NEEDS_SSH}  {keys}")),
        (None, false) => (false, FILES_NEEDS_SSH.to_string()),
    }
}

impl Workspace {
    /// The focused pane's SSH target as shown to the user (`user@host[:port]`, plus `via jump`), and whether that
    /// pane is PROD; `None` when the active tab isn't a terminal or its focused pane isn't SSH.
    pub(super) fn focused_ssh_target(&self, cx: &App) -> Option<(String, bool)> {
        let Some(Tab::Terminal(t)) = self.tabs.get(self.active) else {
            return None;
        };
        let pane = t.pane();
        match pane.view.read(cx).identity() {
            Identity::Ssh(target) => {
                let mut label = target.label();
                if let Some(j) = &target.jump {
                    label.push_str(" via ");
                    label.push_str(j);
                }
                Some((label, self.pane_is_prod(pane)))
            }
            _ => None,
        }
    }
    /// Height of the pinned bar (0 when unpinned).
    pub(super) fn bar_height(&self) -> f32 {
        if self.bar_pinned {
            size::COMMAND_BAR
        } else {
            0.0
        }
    }

    /// Left padding the top row of the sidebar / tab bar needs for the macOS traffic lights: none while the bar
    /// (which then holds them) is pinned.
    pub(super) fn top_inset(&self) -> f32 {
        if crate::platform::IS_MAC && !self.bar_pinned {
            TRAFFIC_LIGHTS_W
        } else {
            0.0
        }
    }

    fn metrics(&mut self, window: &Window) -> &Metrics {
        self.bar_metrics.get_or_insert_with(|| {
            let measure = |t: &str| -> f32 {
                let run = gpui::TextRun {
                    len: t.len(),
                    font: gpui::font(theme::UI_FONT),
                    color: c(color::TEXT),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let line = window.text_system().shape_line(
                    t.to_string().into(),
                    px(size::UI_SECONDARY),
                    &[run],
                    None,
                );
                // Round up and add a pixel: never cut the last glyph.
                f32::from(line.width).ceil() + 1.0
            };
            let multi_widest = "多窗格输入 · 99";
            Metrics {
                labels: std::array::from_fn(|i| {
                    if BUTTONS[i].cmd == "a-multi" {
                        measure(multi_widest)
                    } else {
                        measure(BUTTONS[i].label)
                    }
                }),
                menus: std::array::from_fn(|i| measure(crate::palette::MENUS[i])),
                search: measure(SEARCH_LABEL),
            }
        })
    }

    fn csd(window: &Window) -> bool {
        matches!(window.window_decorations(), Decorations::Client { .. })
    }

    /// The command bar row. `overlay`: drawn over the window top while unpinned (peek).
    pub(super) fn command_bar(
        &mut self,
        overlay: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mac = crate::platform::IS_MAC;
        let csd = Self::csd(window);
        let avail = f32::from(window.viewport_size().width);
        let labels_on = self.bar_labels;
        let m = self.metrics(window);
        let label_w = m.labels;
        let menu_w: f32 = m.menus.iter().map(|w| w + MENU_PAD).sum();
        let search_w = m.search;
        let groups: Vec<usize> = BUTTONS.iter().map(|b| b.group).collect();
        let controls = if csd { self.caption_count(window) } else { 0 };
        let f = fit(&FitInput {
            avail,
            lead: if mac { TRAFFIC_LIGHTS_W } else { 0.0 },
            menus: (!mac).then_some(menu_w),
            label_w: &label_w,
            groups: &groups,
            search_text_w: search_w,
            trailing: 2.0 * ICON_BTN + controls as f32 * CAPTION_BTN, // theme + pin
            labels_on,
        });

        let cmds = crate::palette::commands();
        let find = |id: &str| cmds.iter().find(|c| c.id == id);
        let term = match self.tabs.get(self.active) {
            Some(Tab::Terminal(t)) => Some(t),
            _ => None,
        };
        let panes = term.map_or(0, |t| t.panes.len());
        let receiving = term.map_or(0, |t| {
            t.panes.iter().filter(|p| self.pane_receives(t, p)).count()
        });
        let broadcast = term.is_some_and(|t| t.broadcast);
        let focused_label = term.map(|t| t.pane().view.read(cx).title().to_string());
        let focused_prod = term.is_some_and(|t| self.pane_is_prod(t.pane()));

        let mut row = div()
            .id(if overlay {
                "command-bar-peek"
            } else {
                "command-bar"
            })
            .h(px(size::COMMAND_BAR))
            .flex_none()
            .w_full()
            .px(px(PAD))
            .flex()
            .items_center()
            .gap(px(ROW_GAP))
            .bg(c(color::APP))
            .border_b_1()
            .border_color(c(color::SEPARATOR))
            .text_size(px(size::UI_SECONDARY))
            .when(overlay, |d| {
                d.absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .shadow(theme::elevation(2))
                    .occlude()
                    .on_mouse_down_out(cx.listener(|ws, _, _, cx| {
                        if ws.menu.is_none() {
                            ws.bar_peek = false;
                            cx.notify();
                        }
                    }))
            })
            .when(mac, |d| d.child(div().w(px(TRAFFIC_LIGHTS_W)).flex_none()));

        // Menu titles (Windows/Linux).
        if !mac {
            if f.menus_folded {
                row = row.child(
                    Self::bar_icon_button("mb-fold", "menu", "菜单", cx).on_click(cx.listener(
                        |ws, ev: &gpui::ClickEvent, _, cx| {
                            ws.open_menu(MenuTarget::Menus, menu_anchor(ev), cx)
                        },
                    )),
                );
            } else {
                for (i, name) in crate::palette::MENUS.iter().enumerate() {
                    let open = matches!(self.menu.as_ref().map(|m| &m.target), Some(MenuTarget::Menu(j)) if *j == i);
                    row = row.child(
                        focusable(div().id(MENU_IDS[i]))
                            .h(px(26.0))
                            .px(px(MENU_PAD / 2.0))
                            .flex()
                            .flex_none()
                            .items_center()
                            .rounded(px(size::R_MD))
                            .cursor_pointer()
                            // R3 M1 / DES-007 §5.2: 12/400 secondary; open = HOVER, never the accent fill.
                            .text_size(px(size::UI_SECONDARY))
                            .font_weight(FontWeight::NORMAL)
                            .text_color(c(color::TEXT_SECONDARY))
                            .when(open, |d| d.bg(c(color::HOVER)).text_color(c(color::TEXT)))
                            .hover(|s| s.bg(c(color::HOVER)).text_color(c(color::TEXT)))
                            .child(*name)
                            .on_click(cx.listener(move |ws, ev: &gpui::ClickEvent, _, cx| {
                                ws.open_menu(MenuTarget::Menu(i), menu_anchor(ev), cx)
                            })),
                    );
                }
            }
            row = row.child(Self::bar_sep());
        }

        // Buttons.
        for (i, b) in BUTTONS.iter().enumerate().take(f.visible) {
            if i > 0 && BUTTONS[i - 1].group != b.group {
                row = row.child(Self::bar_sep());
            }
            let Some(cmd) = find(b.cmd) else { continue };
            // One rule for "can't act now" with the menus and the palette (command_blocked), and its reason is the
            // tooltip (R3 C4). Files (APP_REVIEW_R1 #11) is greyed unless the focused pane is SSH or the panel is
            // open (so it can always be closed); its tooltip names the focused pane's own target.
            let blocked = self.command_blocked(b.cmd, cx);
            let dock_open = b.cmd == "a-files" && self.dock_visible(cx);
            let files = (b.cmd == "a-files").then(|| {
                let target = self.focused_ssh_target(cx);
                files_button(
                    target.as_ref().map(|(l, prod)| (l.as_str(), *prod)),
                    dock_open,
                    cmd.shortcut,
                )
            });
            let enabled = match &files {
                Some((on, _)) => *on,
                None => blocked.is_none(),
            };
            let multi_on = b.cmd == "a-multi" && broadcast;
            let active = dock_open;
            let label: SharedString = if multi_on {
                format!("多窗格输入 · {receiving}").into()
            } else {
                b.label.into()
            };
            // Tooltips name what the button acts on (DES-006 Q7).
            let tip_text: SharedString = match (b.cmd, blocked) {
                ("a-files", _) => files.map(|(_, tip)| tip).unwrap_or_default(),
                (_, Some(why)) => format!("{}: {}", b.label, why.to_lowercase()),
                ("a-connect", _) => format!(
                    "连接：输入 user@host、ssh 命令或已存会话名称  {}",
                    crate::platform::key("⌘K", "Ctrl+Shift+K")
                ),
                ("a-split-r", _) => match &focused_label {
                    Some(l) => format!(
                        "向右分屏：新建到 {l} 的连接{}  {}",
                        if focused_prod { " (PROD)" } else { "" },
                        cmd.shortcut
                    ),
                    None => "向右分屏：请先打开终端".to_string(),
                },
                ("a-multi", _) if multi_on => format!(
                    "Multi-input is on: typing goes to {receiving} of {panes} panes in this tab. PROD panes are \
                     left out unless you include them in the strip. Click to turn off.  {}",
                    cmd.shortcut
                ),
                ("a-multi", _) => format!(
                    "多窗格输入：同步输入到当前标签页的所有窗格（跳过 PROD 窗格）  {}",
                    cmd.shortcut
                ),
                _ => format!("{}  {}", cmd.label, cmd.shortcut),
            }
            .into();
            let action = cmd.action;
            let show_label = f.labels[b.group];
            // DES-007 §5.2: ghost buttons. Labels secondary, icons tertiary; a checked toggle is an accent tint;
            // multi-input on stays loud.
            let fg = match (enabled, multi_on, active) {
                (false, _, _) => color::TEXT_TERTIARY,
                (true, true, _) => color::ON_FILL,
                (true, false, true) => color::ACCENT,
                (true, false, false) => color::TEXT_SECONDARY,
            };
            row = row.child(
                focusable(div().id(b.id))
                    .h(px(26.0))
                    .px(px(7.0))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(LABEL_GAP))
                    .rounded(px(size::R_MD))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(c(fg))
                    // Disabled must read as disabled in every theme (HC tertiary is near white).
                    .when(!enabled, |d| d.opacity(0.45))
                    .when(multi_on, |d| {
                        d.bg(c(color::BROADCAST)).font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(active, |d| d.bg(c(color::SELECTED)))
                    .when(enabled, |d| {
                        d.cursor_pointer()
                            .when(!multi_on && !active, |d| {
                                d.hover(|s| s.bg(c(color::HOVER)).text_color(c(color::TEXT)))
                            })
                            .on_click(cx.listener(move |ws, _, window, cx| {
                                ws.bar_peek = false;
                                // A bar click never leaves the keyboard nowhere: back to the pane, then act.
                                ws.refocus_active(window, cx);
                                window.dispatch_action(action(), cx);
                                cx.notify();
                            }))
                    })
                    .tooltip(crate::files_panel::tip(tip_text, &[]))
                    .child(icon(
                        cmd.icon,
                        16.0,
                        if multi_on {
                            color::ON_FILL
                        } else if active {
                            color::ACCENT
                        } else {
                            color::TEXT_TERTIARY
                        },
                    ))
                    .when(show_label, |d| d.child(label)),
            );
        }
        if f.visible < BUTTONS.len() {
            let hidden = f.visible;
            row = row.child(
                Self::bar_icon_button("cb-more", "chevron-right", "更多命令", cx).on_click(
                    cx.listener(move |ws, ev: &gpui::ClickEvent, _, cx| {
                        ws.open_menu(MenuTarget::Overflow(hidden), menu_anchor(ev), cx)
                    }),
                ),
            );
        }

        // Empty space: drags the window; double-click zooms (macOS title-bar setting) or maximizes (Linux).
        row = row.child(
            div()
                .id("cb-drag")
                .flex_1()
                .min_w(px(MIN_DRAG))
                .h_full()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|ws, _: &MouseDownEvent, _, _| ws.drag_armed = true),
                )
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|ws, _: &gpui::MouseUpEvent, _, _| ws.drag_armed = false),
                )
                .on_mouse_move(cx.listener(|ws, _: &gpui::MouseMoveEvent, window, _| {
                    if std::mem::take(&mut ws.drag_armed) {
                        window.start_window_move();
                    }
                }))
                .on_click(|ev: &gpui::ClickEvent, window, _| {
                    if ev.click_count() == 2 {
                        if crate::platform::IS_MAC {
                            window.titlebar_double_click();
                        } else {
                            window.zoom_window();
                        }
                    }
                }),
        );

        // Command search (opens the one box, ⌘K: R3 P4).
        let palette = find("a-palette").map(|c| c.shortcut).unwrap_or("");
        row = row.child(
            focusable(div().id("cb-search"))
                .h(px(26.0))
                .px(px(7.0))
                .flex()
                .flex_none()
                .items_center()
                .gap(px(LABEL_GAP))
                .rounded(px(size::R_MD))
                .cursor_pointer()
                .bg(c(color::SURFACE))
                .border_1()
                .border_color(c(color::BORDER))
                .text_color(c(color::TEXT_TERTIARY))
                .hover(|s| s.bg(c(color::HOVER)))
                .tooltip(crate::files_panel::tip(
                    format!("搜索标签页、主机和命令，或输入 user@host 连接  {palette}"),
                    &[],
                ))
                .when(f.search_text, |d| d.w(px(search_field_w(search_w))))
                .child(icon("search", 14.0, color::TEXT_TERTIARY))
                .when(f.search_text, |d| {
                    let mut caps = div().ml_auto().flex().items_center().gap(px(2.0));
                    for k in crate::platform::keys(&["⌘", "K"], &["Ctrl", "⇧", "K"]) {
                        caps = caps.child(keycap(k));
                    }
                    d.child(SEARCH_LABEL).child(caps)
                })
                .on_click(cx.listener(|ws, _, window, cx| {
                    ws.bar_peek = false;
                    ws.refocus_active(window, cx);
                    window.dispatch_action(Box::new(OpenPalette), cx);
                })),
        );

        // Theme picker (owner request 2026-11-28: light/dark one click away; overrides DES-006 "Theme not a button").
        row = row.child(
            Self::bar_icon_button(
                "cb-theme",
                "theme",
                "主题：跟随系统、深色、浅色、高对比度",
                cx,
            )
            .on_click(cx.listener(|ws, ev: &gpui::ClickEvent, _, cx| {
                let mut at = menu_anchor(ev);
                at.x -= px(160.0); // right end of the window: open leftwards
                ws.open_menu(MenuTarget::Theme, at, cx)
            })),
        );

        // Pin / unpin.
        let pinned = self.bar_pinned;
        row = row.child(
            Self::bar_icon_button(
                "cb-pin",
                "pin",
                if pinned {
                    "取消固定命令栏（点击标签栏中的 ☰ 可恢复）"
                } else {
                    "固定命令栏"
                },
                cx,
            )
            .on_click(cx.listener(|_, _, window, cx| {
                window.dispatch_action(Box::new(ToggleCommandBar), cx)
            })),
        );

        if csd {
            row = row.child(self.caption_controls(window, cx));
        }
        row
    }

    /// The tab bar's right end: ☰ (shows the bar) while unpinned, and the drawn window controls when the bar that
    /// would hold them is unpinned.
    /// The least width [`Self::tab_bar_tail`] takes (its 8 px minimum, the ☰ button while unpinned, drawn window
    /// controls), so the tab bar knows how many tabs fit (APP_REVIEW_R1 #6).
    pub(super) fn tab_bar_tail_w(&self, window: &Window) -> f32 {
        let mut w = 8.0 + 4.0; // min width + right padding
        if !self.bar_pinned {
            w += ICON_BTN;
            if Self::csd(window) {
                w += self.caption_count(window) as f32 * CAPTION_BTN;
            }
        }
        w
    }

    pub(super) fn tab_bar_tail(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let unpinned = !self.bar_pinned;
        div()
            .flex_1()
            .min_w(px(8.0))
            .h_full()
            // A tab dropped on the strip's empty end goes last (a drop outside the strip does nothing).
            .drag_over::<super::tab_menu_view::DraggedTab>(|style, _, _, _| {
                style.border_l_2().border_color(c(color::ACCENT))
            })
            .on_drop(
                cx.listener(|ws, d: &super::tab_menu_view::DraggedTab, _, cx| {
                    let n = ws.tabs.len();
                    ws.drop_tab(d, n, cx);
                }),
            )
            // The strip's empty area: New local terminal / New session… / Connect… (TAB_MENU_R1).
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|ws, ev: &MouseDownEvent, window, cx| {
                    ws.open_tab_menu(MenuTarget::Strip, ev.position, false, window, cx);
                }),
            )
            .flex()
            .items_center()
            .justify_end()
            .pr_1()
            .when(unpinned, |d| {
                d.child(
                    Self::bar_icon_button("tb-show-bar", "menu", "菜单与命令", cx)
                        .when(self.bar_peek, |d| d.bg(c(color::SELECTED)))
                        .on_click(cx.listener(|_, _, window, cx| {
                            window.dispatch_action(Box::new(ShowCommandBar), cx)
                        })),
                )
                .when(Self::csd(window), |d| {
                    d.child(self.caption_controls(window, cx))
                })
            })
    }

    fn caption_count(&self, window: &Window) -> usize {
        let wc = window.window_controls();
        1 + usize::from(wc.minimize) + usize::from(wc.maximize)
    }

    /// Minimize / maximize / close, drawn only when the compositor asked for client-side decorations.
    fn caption_controls(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let wc = window.window_controls();
        let maximized = window.is_maximized();
        let btn = |id: &'static str, icon_name: &'static str, tip: &'static str, danger: bool| {
            focusable(div().id(id))
                .w(px(CAPTION_BTN))
                .h(px(26.0))
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .rounded(px(size::R_MD))
                .cursor_pointer()
                .hover(move |s| s.bg(c(if danger { color::PROD } else { color::HOVER })))
                .tooltip(crate::files_panel::tip(tip, &[]))
                .child(icon(icon_name, 14.0, color::TEXT_SECONDARY))
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .ml_1()
            .when(wc.minimize, |d| {
                d.child(
                    btn("wc-min", "minus", "最小化", false)
                        .on_click(|_, window, _| window.minimize_window()),
                )
            })
            .when(wc.maximize, |d| {
                d.child(
                    btn(
                        "wc-max",
                        "maximize",
                        if maximized { "还原" } else { "最大化" },
                        false,
                    )
                    .on_click(|_, window, _| window.zoom_window()),
                )
            })
            .child(
                // Same live-session guard as Quit: a drawn close button is still the window's close button.
                btn("wc-close", "close", "关闭", true).on_click(cx.listener(
                    |ws, _, window, cx| {
                        if ws.request_quit(window, cx) {
                            cx.quit();
                        }
                    },
                )),
            )
    }

    /// Invisible 5 px handles on the window edges for resizing, only with client-side decorations.
    pub(super) fn csd_resize_edges(&self, window: &Window) -> Option<impl IntoElement + use<>> {
        if !Self::csd(window) || window.is_maximized() {
            return None;
        }
        const E: f32 = 5.0;
        let edge = |id: &'static str, e: ResizeEdge, cursor: CursorStyle| {
            div().id(id).absolute().cursor(cursor).on_mouse_down(
                MouseButton::Left,
                move |_, window, cx| {
                    cx.stop_propagation();
                    window.start_window_resize(e);
                },
            )
        };
        Some(
            div()
                .absolute()
                .inset_0()
                .child(
                    edge("rz-t", ResizeEdge::Top, CursorStyle::ResizeUpDown)
                        .top_0()
                        .left(px(E))
                        .right(px(E))
                        .h(px(E)),
                )
                .child(
                    edge("rz-b", ResizeEdge::Bottom, CursorStyle::ResizeUpDown)
                        .bottom_0()
                        .left(px(E))
                        .right(px(E))
                        .h(px(E)),
                )
                .child(
                    edge("rz-l", ResizeEdge::Left, CursorStyle::ResizeLeftRight)
                        .left_0()
                        .top(px(E))
                        .bottom(px(E))
                        .w(px(E)),
                )
                .child(
                    edge("rz-r", ResizeEdge::Right, CursorStyle::ResizeLeftRight)
                        .right_0()
                        .top(px(E))
                        .bottom(px(E))
                        .w(px(E)),
                )
                .child(
                    edge(
                        "rz-tl",
                        ResizeEdge::TopLeft,
                        CursorStyle::ResizeUpLeftDownRight,
                    )
                    .top_0()
                    .left_0()
                    .size(px(E)),
                )
                .child(
                    edge(
                        "rz-tr",
                        ResizeEdge::TopRight,
                        CursorStyle::ResizeUpRightDownLeft,
                    )
                    .top_0()
                    .right_0()
                    .size(px(E)),
                )
                .child(
                    edge(
                        "rz-bl",
                        ResizeEdge::BottomLeft,
                        CursorStyle::ResizeUpRightDownLeft,
                    )
                    .bottom_0()
                    .left_0()
                    .size(px(E)),
                )
                .child(
                    edge(
                        "rz-br",
                        ResizeEdge::BottomRight,
                        CursorStyle::ResizeUpLeftDownRight,
                    )
                    .bottom_0()
                    .right_0()
                    .size(px(E)),
                ),
        )
    }

    /// The "»" menu: the buttons that didn't fit, in bar order.
    pub(super) fn overflow_items(&self, from: usize) -> Vec<&'static str> {
        BUTTONS.iter().skip(from).map(|b| b.cmd).collect()
    }

    fn bar_icon_button(
        id: &'static str,
        icon_name: &'static str,
        tip: &'static str,
        _cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        focusable(div().id(id))
            .w(px(ICON_BTN))
            .h(px(26.0))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded(px(size::R_MD))
            .cursor_pointer()
            .hover(|s| s.bg(c(color::HOVER)))
            .tooltip(crate::files_panel::tip(tip, &[]))
            .child(icon(icon_name, 16.0, color::TEXT_SECONDARY))
    }

    fn bar_sep() -> impl IntoElement {
        // R3 C3: in BORDER (SEPARATOR vanished on APP), 8 px clear each side: the row's 2 px gap + 6 px margin.
        div()
            .w(px(1.0))
            .h(px(16.0))
            .mx(px((SEP - 1.0) / 2.0 - ROW_GAP))
            .flex_none()
            .bg(c(color::BORDER))
    }
}

/// Where a menu opens: under the element for a keyboard click, under the pointer for a mouse click.
fn menu_anchor(ev: &gpui::ClickEvent) -> gpui::Point<gpui::Pixels> {
    match ev {
        gpui::ClickEvent::Keyboard(k) => k.bounds.bottom_left(),
        _ => gpui::point(ev.position().x - px(10.0), px(size::COMMAND_BAR)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(avail: f32, menus: Option<f32>) -> (Vec<f32>, Vec<usize>, f32, Option<f32>) {
        let labels: Vec<f32> = BUTTONS.iter().map(|b| b.label.len() as f32 * 7.0).collect();
        let groups: Vec<usize> = BUTTONS.iter().map(|b| b.group).collect();
        (labels, groups, avail, menus)
    }

    fn run(avail: f32, menus: Option<f32>, labels_on: bool) -> Fit {
        let (l, g, avail, menus) = input(avail, menus);
        fit(&FitInput {
            avail,
            lead: if menus.is_none() {
                TRAFFIC_LIGHTS_W
            } else {
                0.0
            },
            menus,
            label_w: &l,
            groups: &g,
            search_text_w: 100.0,
            trailing: ICON_BTN,
            labels_on,
        })
    }

    #[test]
    fn wide_windows_show_everything() {
        let f = run(2400.0, Some(300.0), true);
        assert_eq!(
            f,
            Fit {
                search_text: true,
                labels: [true; GROUPS],
                menus_folded: false,
                visible: BUTTONS.len()
            }
        );
    }

    #[test]
    fn narrowing_drops_search_text_then_labels_from_the_right_then_menus_then_buttons() {
        let mut last = run(4000.0, Some(300.0), true);
        let rank = |f: &Fit| {
            (
                f.search_text as u32,
                f.labels.iter().filter(|l| **l).count() as u32,
                (!f.menus_folded) as u32,
                f.visible as u32,
            )
        };
        for w in (300..4000).rev().step_by(10) {
            let f = run(w as f32, Some(300.0), true);
            assert!(rank(&f) <= rank(&last), "{w}: {f:?} after {last:?}");
            // Labels always drop from the right: a group never shows a label when a group to its left lost it.
            for g in 1..GROUPS {
                assert!(!f.labels[g] || f.labels[g - 1], "{w}: {f:?}");
            }
            if f.visible < BUTTONS.len() {
                assert!(
                    f.menus_folded && !f.search_text && f.labels == [false; GROUPS],
                    "{w}: {f:?}"
                );
            }
            last = f;
        }
    }

    #[test]
    fn labels_off_is_honoured_at_any_width() {
        assert_eq!(run(4000.0, None, false).labels, [false; GROUPS]);
    }

    #[test]
    fn at_the_minimum_window_width_something_always_fits() {
        // 480 px is the minimum window width; the bar must still offer the menus (☰) and the palette.
        let f = run(480.0, Some(300.0), true);
        assert!(f.menus_folded);
        let f = run(480.0, None, true);
        assert!(!f.search_text);
    }

    #[test]
    fn search_field_names_its_scope_and_fits_text_and_shortcut() {
        assert_eq!(SEARCH_LABEL, "搜索标签页、主机或命令");
        assert_eq!(search_field_w(10.0), SEARCH_W);
        // A long label widens the field: padding, icon, text and keycaps all inside it.
        let w = search_field_w(200.0);
        assert!(w >= 2.0 * SEARCH_PAD + SEARCH_ICON + 200.0 + SEARCH_CAPS + 2.0 * LABEL_GAP);
    }

    #[test]
    fn files_button_names_the_focused_ssh_target() {
        let (on, tip) = files_button(Some(("admin@192.0.2.1", false)), false, "⌘⇧L");
        assert!(on);
        assert_eq!(tip, "admin@192.0.2.1 的文件  ⌘⇧L");
        let (on, tip) = files_button(Some(("admin@fw via bastion", true)), true, "⌘⇧L");
        assert!(on);
        assert_eq!(tip, "admin@fw via bastion 的文件 (PROD)  ⌘⇧L");
    }

    #[test]
    fn files_button_is_greyed_without_an_ssh_pane_unless_the_panel_is_open() {
        let (on, tip) = files_button(None, false, "⌘⇧L");
        assert!(!on);
        assert_eq!(tip, "请选择 SSH 窗格以打开对应文件");
        // An open panel can always be closed.
        let (on, tip) = files_button(None, true, "⌘⇧L");
        assert!(on);
        assert!(tip.starts_with("隐藏文件面板。请选择 SSH 窗格"));
    }

    #[test]
    fn every_button_is_a_known_command_and_ids_are_unique() {
        let cmds = crate::palette::commands();
        let mut ids: Vec<&str> = BUTTONS.iter().map(|b| b.id).collect();
        ids.extend(MENU_IDS);
        let n = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), n);
        for b in &BUTTONS {
            assert!(
                cmds.iter().any(|c| c.id == b.cmd),
                "{} is not in the command table",
                b.cmd
            );
        }
    }
}
