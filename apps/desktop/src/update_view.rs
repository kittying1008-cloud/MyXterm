//! Update UI (DES-002 §5, owner decisions 1–3): the first-run consent strip, the status-bar indicator, the Updates
//! tab (status, offer with signed plain-text notes and the verification line, Update now / Skip / Remind me later,
//! settings, what is sent, keys, revert) and the restart sheet. Nothing here is modal by itself, nothing takes focus;
//! the sheet appears only after the user asked to restart.
//!
//! Timers: one one-shot after the first frame (10–60 s) for the launch check, one for "started" (10 s), and one for
//! the next due check (re-armed after each check). Network work runs on a worker thread; its result comes back
//! through a channel the UI awaits (no polling; idle stays at 0 %).
// The Flatpak build (no `update-checker`) keeps the page and the state but has no network or install path.
#![cfg_attr(not(feature = "update-checker"), allow(dead_code, unused_imports))]

use super::*;
use crate::updates::{Indicator, Phase, Prepared, SheetAction, SheetButton};
use myxterm_update::decision::Snooze;
use myxterm_update::schedule::{Consent, Frequency, Trigger};
use myxterm_update::target::Method;
use std::time::Duration;

/// What the restart sheet is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SheetMode {
    Install,
    Revert,
}

pub(crate) struct UpdateSheet {
    pub mode: SheetMode,
    pub focus: SheetButton,
}

/// The sheet's Cancel: an opaque secondary button. A ghost button has no fill, so the focus ring (a spread shadow
/// drawn behind the element) filled it with the accent colour and washed out its label (owner report).
pub(crate) const SHEET_CANCEL: ButtonKind = ButtonKind::Secondary;

/// The fixed request shown under "What is sent" (verbatim).
const WHAT_IS_SENT: &str = "GET /adramelech/MyXterm/releases/latest/download/latest.json HTTP/1.1\nHost: github.com\nUser-Agent: MyXterm-Update\nAccept: */*\nAccept-Encoding: identity\nConnection: close\n\n(the same for latest.json.minisig; redirects only to github.com, objects.githubusercontent.com and release-assets.githubusercontent.com, then myxterm.org. No cookies, no query string, no language, no version, no identifiers. With preview builds on, the release list at api.github.com is read first.)";

/// Under "Include preview builds" (BUG-051: a pre-release copy follows pre-releases until the user decides).
const PREVIEWS_HELP: &str = "Release candidates and other pre-release builds, checked against the same MyXterm signature. On by default while this copy is itself a pre-release; a stable copy gets stable releases only unless you turn this on.";

fn local_time(t: myxterm_update::Secs) -> String {
    jiff::Timestamp::from_second(t)
        .map(|ts| {
            ts.to_zoned_datetime(jiff::tz::TimeZone::system())
                .strftime("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

fn size_text(bytes: u64) -> String {
    if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    } else {
        format!("{} KB", bytes.div_ceil(1000))
    }
}

impl Workspace {
    /// Once, after the first frame: the "started" marker (10 s) and the launch check (10–60 s).
    pub(super) fn updates_after_first_frame(&mut self, cx: &mut Context<Self>) {
        if self.upd_started {
            return;
        }
        self.upd_started = true;
        if let Some(l) = self.upd.layout().cloned() {
            cx.spawn(async move |_, cx| {
                cx.background_executor()
                    .timer(Duration::from_secs(myxterm_update::boot::ALIVE_SECS))
                    .await;
                myxterm_update::boot::mark_started(&l);
            })
            .detach();
        }
        let seed = std::process::id() as u64 ^ myxterm_update::now_secs() as u64;
        let delay = myxterm_update::schedule::launch_delay(seed);
        self.upd_timer = Some(cx.spawn(async move |ws, cx| {
            cx.background_executor().timer(delay).await;
            let _ = ws.update(cx, |ws, cx| ws.updates_run(Trigger::Launch, cx));
        }));
    }

    /// One OS timer for the next due check (none when checks are off or manual).
    pub(super) fn updates_arm_timer(&mut self, cx: &mut Context<Self>) {
        let Some(due) = self.upd.next_due() else {
            self.upd_timer = None;
            return;
        };
        let wait = (due - myxterm_update::now_secs()).clamp(60, 7 * 24 * 3600) as u64;
        self.upd_timer = Some(cx.spawn(async move |ws, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(wait))
                .await;
            let _ = ws.update(cx, |ws, cx| ws.updates_run(Trigger::Timer, cx));
        }));
    }

    /// A check, if the schedule allows it (manual "Check now" included).
    pub(super) fn updates_run(&mut self, trigger: Trigger, cx: &mut Context<Self>) {
        #[cfg(feature = "update-checker")]
        {
            let Some(rx) = self.upd.start_check(trigger) else {
                if trigger != Trigger::Manual {
                    self.updates_arm_timer(cx);
                }
                cx.notify();
                return;
            };
            self.upd_job = Some(cx.spawn(async move |ws, cx| {
                let Ok(outcome) = rx.await else { return };
                let _ = ws.update(cx, |ws, cx| {
                    let auto = ws.upd.state.auto_download;
                    ws.upd.finish(outcome);
                    ws.updates_arm_timer(cx);
                    if auto && ws.upd.indicator().is_some() && ws.upd.method().downloads() {
                        ws.updates_download(false, cx);
                    }
                    cx.notify();
                });
            }));
            cx.notify();
        }
        #[cfg(not(feature = "update-checker"))]
        {
            let _ = trigger;
            cx.notify();
        }
    }

    /// Downloads, verifies and stages the offer (a user action, or the opt-in "download it" setting).
    pub(super) fn updates_download(&mut self, restart: bool, cx: &mut Context<Self>) {
        #[cfg(feature = "update-checker")]
        {
            use futures::StreamExt;
            if matches!(self.upd.phase, Phase::Ready { .. }) {
                if restart {
                    self.updates_restart_request(cx);
                }
                return;
            }
            if matches!(self.upd.phase, Phase::Downloading { .. } | Phase::Verifying) {
                return;
            }
            // Today's policy decides where the file comes from (a mirror added since the check, a damaged policy).
            self.upd.reload_policy();
            if let Some(why) = self.upd.unavailable.clone() {
                self.upd.phase = Phase::Failed(why);
                cx.notify();
                return;
            }
            let Some(found) = self.upd.found.clone() else {
                return;
            };
            if self
                .upd
                .state
                .decisions
                .failed
                .contains(&found.version().to_string())
            {
                return; // "Try again" first
            }
            let policy = self.upd.policy.clone();
            let Some(permit) = myxterm_update::schedule::download_permit(self.upd.env()) else {
                return;
            };
            let Some(staging) = self.upd.staging(&found.version().to_string()) else {
                return;
            };
            self.upd.refresh_kind();
            let kind = self.upd.kind.clone();
            let method = found.method(&kind);
            if !method.downloads() {
                return;
            }
            let total = found.target().map_or(0, |t| t.size);
            self.upd
                .cancel
                .store(false, std::sync::atomic::Ordering::SeqCst);
            let cancel = self.upd.cancel.clone();
            self.upd.state.decisions.update_now();
            self.upd.save();
            self.upd.phase = Phase::Downloading { bytes: 0, total };
            let (tx, mut rx) = futures::channel::mpsc::unbounded::<Result<Option<u64>, String>>();
            let (done_tx, done_rx) =
                futures::channel::oneshot::channel::<Result<Prepared, String>>();
            let version = found.version().to_string();
            let spawned = std::thread::Builder::new()
                .name("myxterm-update-download".into())
                .spawn(move || {
                    let result = (|| {
                        let client =
                            myxterm_update::net::Client::system().map_err(|e| e.to_string())?;
                        let mut last = std::time::Instant::now();
                        let mut progress = |n: u64| {
                            // At most once a second (DES-002 §5.3).
                            if last.elapsed() >= Duration::from_secs(1) {
                                last = std::time::Instant::now();
                                let _ = tx.unbounded_send(Ok(Some(n)));
                            }
                        };
                        let file = myxterm_update::check::download(
                            &client,
                            &permit,
                            &found,
                            &policy,
                            &staging,
                            &mut progress,
                            &cancel,
                        )
                        .map_err(|e| e.to_string())?;
                        let _ = tx.unbounded_send(Ok(None));
                        match method {
                            Method::MsiAfterQuit => Ok(Prepared::Msi {
                                file,
                                target: found.target().cloned().ok_or("no target")?,
                            }),
                            _ => crate::updates::stage(&kind, &file, &staging)
                                .map(|pairs| Prepared::Swap { pairs }),
                        }
                    })();
                    let _ = done_tx.send(result);
                });
            if spawned.is_err() {
                self.upd.phase = Phase::Failed("couldn't start the download".into());
                return;
            }
            self.upd_job = Some(cx.spawn(async move |ws, cx| {
                while let Some(msg) = rx.next().await {
                    let _ = ws.update(cx, |ws, cx| {
                        ws.upd.phase = match msg {
                            Ok(Some(bytes)) => Phase::Downloading { bytes, total },
                            _ => Phase::Verifying,
                        };
                        cx.notify();
                    });
                }
                let Ok(result) = done_rx.await else { return };
                let _ = ws.update(cx, |ws, cx| {
                    match result {
                        Ok(p) => {
                            ws.upd.prepared = Some(p);
                            ws.upd.phase = Phase::Ready {
                                version: version.clone(),
                            };
                            // A finished download never opens a sheet, takes focus or quits by itself: it waits as
                            // "installs when you quit", and "Restart now…" is the user's next click.
                        }
                        Err(e) => ws.upd.phase = Phase::Failed(e),
                    }
                    cx.notify();
                });
            }));
            cx.notify();
        }
        #[cfg(not(feature = "update-checker"))]
        {
            let _ = (restart, cx);
        }
    }

    /// "Restart now": with live sessions, running tunnels, transfers or file operations, or an open session editor,
    /// the sheet (Enter there installs at quit, never restarts); with nothing running, straight to quit-and-install.
    fn updates_restart_request(&mut self, cx: &mut Context<Self>) {
        let live: usize = (0..self.tabs.len()).map(|i| self.live_panes(i, cx).0).sum();
        let work = self.quit_work(cx);
        if !crate::updates::restart_asks(live, self.editor.is_some(), &work) {
            self.upd.restart_after = true;
            cx.quit();
            return;
        }
        self.upd_sheet = Some(UpdateSheet {
            mode: SheetMode::Install,
            focus: SheetButton::InstallOnQuit,
        });
        self.upd_sheet_focus = true;
        cx.notify();
    }

    fn sheet_act(&mut self, a: SheetAction, window: &mut Window, cx: &mut Context<Self>) {
        let mode = self.upd_sheet.as_ref().map(|s| s.mode);
        match a {
            SheetAction::Focus(f) => {
                if let Some(s) = self.upd_sheet.as_mut() {
                    s.focus = f;
                }
            }
            SheetAction::Cancel => {
                if mode == Some(SheetMode::Revert) {
                    self.upd.revert_on_quit = false;
                }
                self.upd_sheet = None;
                self.refocus_active(window, cx);
            }
            SheetAction::InstallOnQuit => {
                self.upd.restart_after = false;
                if mode == Some(SheetMode::Revert) {
                    self.upd.revert_on_quit = true;
                }
                self.upd_sheet = None;
                self.refocus_active(window, cx);
            }
            SheetAction::RestartNow => {
                self.upd.restart_after = true;
                if mode == Some(SheetMode::Revert) {
                    self.upd.revert_on_quit = true;
                }
                self.upd_sheet = None;
                cx.quit();
            }
            SheetAction::Nothing => return,
        }
        cx.notify();
    }

    pub(super) fn open_updates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        let i = match self.tabs.iter().position(|t| matches!(t, Tab::Updates)) {
            Some(i) => i,
            None => {
                self.tabs.push(Tab::Updates);
                self.tabs.len() - 1
            }
        };
        self.activate(i, window, cx);
    }

    /// The first-run strip (DES-002 §5.1): one line, never takes focus; also used for update notices' actions.
    pub(super) fn updates_strip(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.upd.strip {
            return None;
        }
        Some(
            div()
                .id("upd-strip")
                .min_h(px(34.0))
                .flex_none()
                .px_3()
                .py_1()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .bg(c(color::SURFACE))
                .border_b_1()
                .border_color(c(color::SEPARATOR))
                .text_size(px(size::UI_SECONDARY))
                .child(icon("arrow-down", 14.0, color::TEXT_TERTIARY))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(240.0))
                        .text_color(c(color::TEXT))
                        .child("Check for updates daily? Fetches a small signed file from github.com. No identifiers, no version, no system details. GitHub sees your IP address, as with any download."),
                )
                .child(
                    Self::button_kind("upd-turn-on", "", "Turn on", ButtonKind::Primary).on_click(
                        cx.listener(|ws, _, _, cx| {
                            ws.upd.answer(true);
                            // The first check runs 10 s later, so a mis-click can be undone before any packet leaves.
                            ws.upd_timer = Some(cx.spawn(async move |ws, cx| {
                                cx.background_executor().timer(Duration::from_secs(10)).await;
                                let _ = ws.update(cx, |ws, cx| ws.updates_run(Trigger::Launch, cx));
                            }));
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    Self::button_kind("upd-keep-off", "", "Keep off", ButtonKind::Secondary).on_click(
                        cx.listener(|ws, _, _, cx| {
                            ws.upd.answer(false);
                            ws.upd_timer = None;
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    Self::button_kind("upd-details", "", "详情", ButtonKind::Ghost)
                        .on_click(cx.listener(|ws, _, window, cx| ws.open_updates(window, cx))),
                )
                .child(
                    focusable(div().id("upd-strip-close"))
                        .size(px(22.0))
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .rounded(px(size::R_SM))
                        .cursor_pointer()
                        .hover(|s| s.bg(c(color::HOVER)))
                        .tooltip(crate::files_panel::tip(
                            "Not now (asked once more on a later launch)",
                            &[],
                        ))
                        .on_click(cx.listener(|ws, _, _, cx| {
                            ws.upd.dismiss_strip();
                            cx.notify();
                        }))
                        .child(icon("close", 12.0, color::TEXT_TERTIARY)),
                )
                .into_any_element(),
        )
    }

    /// The status-bar segment (DES-002 §5.2): changes on events only; click opens the Updates tab.
    pub(super) fn updates_indicator(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let ind = self.upd.indicator()?;
        let warn = ind.warning();
        let glyph = match ind {
            Indicator::Security(_) | Indicator::BelowMinSafe => "lock",
            Indicator::Attention => "info",
            Indicator::Ready(_) => "check",
            _ => "arrow-down",
        };
        Some(
            focusable(div().id("upd-indicator"))
                .h(px(20.0))
                .px_2()
                .flex()
                .flex_none()
                .items_center()
                .gap_1()
                .rounded(px(size::R_SM))
                .cursor_pointer()
                .hover(|s| s.bg(c(color::HOVER)))
                .text_color(c(if warn {
                    color::WARN
                } else {
                    color::TEXT_SECONDARY
                }))
                .tooltip(crate::files_panel::tip(ind.accessible(), &[]))
                .on_click(cx.listener(|ws, _, window, cx| ws.open_updates(window, cx)))
                .child(icon(
                    glyph,
                    12.0,
                    if warn {
                        color::WARN
                    } else {
                        color::TEXT_TERTIARY
                    },
                ))
                .child(ind.text())
                .into_any_element(),
        )
    }

    fn upd_card(rows: Vec<gpui::AnyElement>) -> gpui::Div {
        let n = rows.len();
        let mut card = div()
            .rounded(px(size::R_LG))
            .bg(c(color::SURFACE))
            .border_1()
            .border_color(c(color::BORDER))
            .shadow(theme::elevation(1))
            .min_w_0()
            .flex()
            .flex_col();
        for (i, r) in rows.into_iter().enumerate() {
            // Rows may shrink below their text's width (so text wraps) and never paint outside the card.
            card = card.child(
                div()
                    .px_4()
                    .py_3()
                    .min_w_0()
                    .overflow_hidden()
                    .when(i + 1 < n, |d| {
                        d.border_b_1().border_color(c(color::SEPARATOR))
                    })
                    .child(r),
            );
        }
        card
    }

    fn upd_fact(label: &'static str, value: impl Into<gpui::SharedString>) -> gpui::AnyElement {
        div()
            .flex()
            .gap_4()
            .child(
                div()
                    .w(px(150.0))
                    .flex_none()
                    .text_color(c(color::TEXT_TERTIARY))
                    .child(label),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_color(c(color::TEXT))
                    .child(value.into()),
            )
            .into_any_element()
    }

    fn upd_section(title: &'static str, card: gpui::Div) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c(color::TEXT))
                    .child(title),
            )
            .child(card)
    }

    /// The Updates tab (DES-002 §5.3 + §5.7).
    pub(super) fn updates_page(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let u = &self.upd;
        let mut page = div()
            .w(px(size::TOOL_PAGE))
            .max_w_full()
            .px_6()
            .pt_8()
            .pb_8()
            .flex()
            .flex_col()
            .gap_5()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(20.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c(color::TEXT))
                            .child("更新"),
                    )
                    .child(div().text_color(c(color::TEXT_SECONDARY)).child(format!(
                        "{} {} · {}",
                        about::NAME,
                        about::version(),
                        u.method().describe()
                    ))),
            );

        // Status.
        let mut status: Vec<gpui::AnyElement> = Vec::new();
        if let myxterm_update::policy::Loaded::Untrusted(why) = &u.policy_load {
            status.push(Self::upd_fact("Policy", why.clone()));
        }
        if let Some(why) = &u.unavailable {
            status.push(
                div()
                    .text_color(c(color::TEXT_SECONDARY))
                    .child(why.clone())
                    .into_any_element(),
            );
        } else {
            let consent = match u.state.consent {
                Consent::Undecided => {
                    "You have not chosen yet: no checks are made until you do.".to_string()
                }
                Consent::Off => "Update checks are off.".to_string(),
                Consent::On => format!("On: {}.", u.state.frequency.label()),
            };
            status.push(Self::upd_fact("Checks", consent));
            status.push(Self::upd_fact(
                "Last check",
                match &u.state.last_result {
                    Some(r) => format!("{} · {}", local_time(r.at), r.text),
                    None => "从不".into(),
                },
            ));
            status.push(Self::upd_fact(
                "Next check",
                match u.next_due() {
                    Some(t) => local_time(t.max(myxterm_update::now_secs())),
                    None => "Only when you ask".into(),
                },
            ));
            if let Some(contact) = &u.policy.contact {
                status.push(Self::upd_fact("Managed by", contact.clone()));
            }
            if !u.policy.mirrors.is_empty() {
                status.push(Self::upd_fact(
                    "Source",
                    format!("Mirror only: {}", u.policy.mirrors.join(", ")),
                ));
            }
            let phase_line = match &u.phase {
                Phase::Idle => None,
                Phase::Checking { since } => Some(format!(
                    "Checking… {} s",
                    (myxterm_update::now_secs() - since).max(0)
                )),
                Phase::Downloading { bytes, total } => Some(format!(
                    "Downloading {} of {}",
                    size_text(*bytes),
                    size_text(*total)
                )),
                Phase::Verifying => Some("Verifying the download…".into()),
                Phase::Ready { version } => {
                    Some(format!("{version} is ready and installs when you quit."))
                }
                Phase::Failed(e) => Some(e.clone()),
            };
            if let Some(p) = phase_line {
                status.push(Self::upd_fact("Now", p));
            }
            status.push(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Self::button_kind(
                            "upd-check-now",
                            "refresh",
                            "Check now",
                            ButtonKind::Secondary,
                        )
                        .on_click(cx.listener(|ws, _, _, cx| ws.updates_run(Trigger::Manual, cx))),
                    )
                    .when(matches!(u.phase, Phase::Downloading { .. }), |d| {
                        d.child(
                            Self::button_kind(
                                "upd-cancel",
                                "",
                                "Cancel download",
                                ButtonKind::Ghost,
                            )
                            .on_click(cx.listener(|ws, _, _, cx| {
                                ws.upd
                                    .cancel
                                    .store(true, std::sync::atomic::Ordering::SeqCst);
                                cx.notify();
                            })),
                        )
                    })
                    .into_any_element(),
            );
        }
        page = page.child(Self::upd_section("Status", Self::upd_card(status)));

        // The offer.
        #[cfg(feature = "update-checker")]
        if let Some(f) = &u.found {
            page = page.child(Self::upd_section(
                "Available",
                Self::upd_card(self.updates_offer_rows(f, cx)),
            ));
        }

        // Settings.
        let freq = Frequency::ALL
            .iter()
            .position(|f| *f == u.state.frequency && u.state.consent == Consent::On)
            .unwrap_or(4);
        let labels: Vec<&'static str> = Frequency::ALL.iter().map(|f| f.label()).collect();
        let settings: Vec<gpui::AnyElement> = vec![
            div()
                .flex()
                .flex_col()
                .gap_2()
                .min_w_0()
                .child(div().text_color(c(color::TEXT)).child("检查更新"))
                .child(self.segments(
                    "upd-freq",
                    &labels,
                    freq,
                    u.unavailable.is_none(),
                    cx,
                    |ws, i| {
                        ws.upd.set_frequency(Frequency::ALL[i.min(4)]);
                    },
                ))
                .into_any_element(),
            div()
                .flex()
                .items_center()
                .gap_4()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_color(c(color::TEXT))
                                .child("Include preview builds"),
                        )
                        .child(
                            div()
                                .text_size(px(size::UI_SECONDARY))
                                .text_color(c(color::TEXT_SECONDARY))
                                .child(PREVIEWS_HELP),
                        ),
                )
                .child(self.switch(
                    "upd-previews",
                    u.previews(),
                    u.unavailable.is_none() && u.policy.allow_previews != Some(false),
                    cx,
                    |ws, _, cx| {
                        let on = !ws.upd.previews();
                        ws.upd.set_previews(on);
                        cx.notify();
                    },
                ))
                .into_any_element(),
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_color(c(color::TEXT))
                        .child("When an update is found"),
                )
                .child(self.segments(
                    "upd-auto",
                    &["Tell me", "Download it, install when I quit"],
                    usize::from(u.state.auto_download),
                    u.unavailable.is_none(),
                    cx,
                    |ws, i| {
                        ws.upd.state.auto_download = i == 1;
                        ws.upd.save();
                    },
                ))
                .into_any_element(),
        ];
        page = page.child(Self::upd_section("设置", Self::upd_card(settings)));

        // Previous version (revert, 14 days).
        if let Some(l) = u.layout()
            && let Some(rec) = myxterm_update::boot::read_installed(l)
            && myxterm_update::boot::can_revert(&rec, myxterm_update::now_secs())
        {
            let until = local_time(rec.at + myxterm_update::boot::KEEP);
            let armed = u.revert_on_quit;
            page = page.child(Self::upd_section(
                "Previous version",
                Self::upd_card(vec![
                    div()
                        .flex()
                        .items_center()
                        .gap_4()
                        .child(div().flex_1().min_w_0().text_color(c(color::TEXT)).child(
                            if armed {
                                format!("Reverts to {} when you quit.", rec.from)
                            } else {
                                format!("{} kept until {until}.", rec.from)
                            },
                        ))
                        .child(if armed {
                            Self::button_kind(
                                "upd-revert-cancel",
                                "",
                                "Don't revert",
                                ButtonKind::Secondary,
                            )
                            .on_click(cx.listener(|ws, _, _, cx| {
                                ws.upd.revert_on_quit = false;
                                cx.notify();
                            }))
                        } else {
                            Self::button_kind("upd-revert", "", "Revert…", ButtonKind::Secondary)
                                .on_click(cx.listener(|ws, _, window, cx| {
                                    ws.upd_sheet = Some(UpdateSheet {
                                        mode: SheetMode::Revert,
                                        focus: SheetButton::InstallOnQuit,
                                    });
                                    window.focus(&ws.close_focus, cx);
                                    cx.notify();
                                }))
                        })
                        .into_any_element(),
                ]),
            ));
        } else if u.unavailable.is_none()
            && let Some(why) = myxterm_update::target::revert_unavailable(&u.kind)
        {
            // BUG-062: an MSI update is Windows Installer's; say why there is no Revert instead of showing nothing.
            page = page.child(Self::upd_section(
                "Previous version",
                Self::upd_card(vec![
                    div()
                        .min_w_0()
                        .text_color(c(color::TEXT_SECONDARY))
                        .child(why)
                        .into_any_element(),
                ]),
            ));
        }

        // Skipped versions.
        if !u.state.decisions.skipped.is_empty() {
            let rows = u
                .state
                .decisions
                .skipped
                .iter()
                .rev()
                .take(8)
                .enumerate()
                .map(|(i, v)| {
                    let v2 = v.clone();
                    div()
                        .flex()
                        .items_center()
                        .gap_4()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .font_family(theme::MONO_FONT)
                                .child(v.clone()),
                        )
                        .child(
                            focusable(div().id(("upd-unskip", i)))
                                .px_2()
                                .rounded(px(size::R_SM))
                                .cursor_pointer()
                                .text_color(c(color::ACCENT))
                                .hover(|s| s.bg(c(color::HOVER)))
                                .on_click(cx.listener(move |ws, _, _, cx| {
                                    ws.upd.state.decisions.unskip(&v2);
                                    ws.upd.save();
                                    cx.notify();
                                }))
                                .child("Un-skip"),
                        )
                        .into_any_element()
                })
                .collect();
            page = page.child(Self::upd_section("Skipped versions", Self::upd_card(rows)));
        }

        // What is sent, and the keys.
        let keys = match myxterm_update::keys::compiled() {
            Ok(a) => format!(
                "Release key {} · root key {} (published in docs/release/UPDATE_KEYS.md)",
                a.release.fingerprint(),
                a.root.fingerprint()
            ),
            Err(_) => "No signing keys in this build: it trusts no update data.".into(),
        };
        page = page
            .child(Self::upd_section(
                "What is sent",
                Self::upd_card(vec![
                    div()
                        .font_family(theme::MONO_FONT)
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::TEXT_SECONDARY))
                        .child(WHAT_IS_SENT)
                        .into_any_element(),
                ]),
            ))
            .child(Self::upd_section(
                "Signing keys",
                Self::upd_card(vec![
                    div()
                        .font_family(theme::MONO_FONT)
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::TEXT_SECONDARY))
                        .child(keys)
                        .into_any_element(),
                ]),
            ));

        div()
            .id("updates-page")
            .size_full()
            .overflow_y_scroll()
            .bg(c(color::TERMINAL))
            .flex()
            .justify_center()
            .text_size(px(size::UI_TEXT))
            .child(page)
            .into_any_element()
    }

    #[cfg(feature = "update-checker")]
    fn updates_offer_rows(
        &self,
        f: &myxterm_update::check::Found,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        let r = &f.verified.release;
        let u = &self.upd;
        let method = f.method(&u.kind);
        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        rows.push(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(16.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c(color::TEXT))
                        .child(format!("{} {}", about::NAME, r.version)),
                )
                .child(div().text_color(c(color::TEXT_SECONDARY)).child(format!(
                    "Released {} · you have {}{}",
                    myxterm_update::metadata::rfc3339(r.date)
                        .get(..10)
                        .unwrap_or_default(),
                    about::version(),
                    f.target()
                        .map(|t| format!(" · download {}", size_text(t.size)))
                        .unwrap_or_default()
                )))
                .child(
                    div()
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::OK))
                        .child(format!(
                            "Signed by the MyXterm release key …{} · verified {} · source: {}",
                            f.verified.signer.short,
                            u.state
                                .offer
                                .as_ref()
                                .map(|o| local_time(o.verified_at))
                                .unwrap_or_default(),
                            f.source
                        )),
                )
                .into_any_element(),
        );
        if r.severity.is_high() || u.offer().is_some_and(|o| o.installed_unsafe) {
            let mut line = format!("Security update, severity {}.", r.severity.word());
            if !r.advisories.is_empty() {
                line.push(' ');
                line.push_str(&r.advisories.join("; "));
            }
            if u.offer().is_some_and(|o| o.installed_unsafe) {
                line.push_str(" This version has a known security issue. Nothing will restart unless you choose it.");
            }
            rows.push(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_color(c(color::WARN))
                    .child(icon("lock", 14.0, color::WARN))
                    .child(line)
                    .into_any_element(),
            );
        }
        if !r.notes.is_empty() {
            // Signed plain text only; never HTML or remote content.
            let mut notes = div().flex().flex_col().gap_1().text_color(c(color::TEXT));
            for l in r.notes.lines().take(80) {
                notes = notes.child(div().min_h(px(16.0)).child(l.to_string()));
            }
            rows.push(notes.into_any_element());
        }
        if let Some(url) = &r.notes_url {
            let s = url.to_string();
            rows.push(
                focusable(div().id("upd-notes-url"))
                    .cursor_pointer()
                    .text_color(c(color::ACCENT))
                    .on_click(cx.listener(move |_, _, _, cx| cx.open_url(&s)))
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_color(c(color::TEXT_SECONDARY))
                            .child("Full notes on the web:"),
                    )
                    .child(div().min_w_0().child(url.to_string()))
                    .into_any_element(),
            );
        }
        // Actions by install type.
        let skip_label = if u.offer().is_some_and(|o| o.security_relevant()) {
            "Mute for 7 days"
        } else {
            "Skip this version"
        };
        let mut actions = div().flex().flex_wrap().items_center().gap_2();
        let failed_here = u.state.decisions.failed.contains(&r.version.to_string());
        if failed_here {
            // M5: rolled back here; reported (security releases keep the indicator), installed only after this click.
            let v = r.version.to_string();
            rows.push(
                div()
                    .text_color(c(color::WARN))
                    .child(format!(
                        "{} failed to start on this computer and was rolled back.",
                        r.version
                    ))
                    .into_any_element(),
            );
            actions = actions.child(
                Self::button_kind("upd-retry", "refresh", "重试", ButtonKind::Secondary).on_click(
                    cx.listener(move |ws, _, _, cx| {
                        ws.upd.retry(&v);
                        cx.notify();
                    }),
                ),
            );
            rows.push(actions.into_any_element());
            return rows;
        }
        match &method {
            Method::SelfReplace | Method::MsiAfterQuit => {
                let ready = matches!(u.phase, Phase::Ready { .. });
                actions = actions
                    .when(!ready, |d| {
                        d.child(
                            Self::button_kind(
                                "upd-install-quit",
                                "arrow-down",
                                "Download and install when I quit",
                                ButtonKind::Primary,
                            )
                            .on_click(cx.listener(|ws, _, _, cx| ws.updates_download(false, cx))),
                        )
                    })
                    .when(ready, |d| {
                        d.child(
                            Self::button_kind(
                                "upd-restart",
                                "",
                                "Restart now…",
                                ButtonKind::Secondary,
                            )
                            .on_click(cx.listener(|ws, _, _, cx| ws.updates_download(true, cx))),
                        )
                    });
            }
            Method::NotifyOnly { .. } => {
                if let Some(cmd) = myxterm_update::target::notify_command(&u.kind, f.target()) {
                    let copy = cmd.clone();
                    actions = actions
                        .child(
                            div()
                                .px_2()
                                .py_1()
                                .rounded(px(size::R_SM))
                                .bg(c(color::APP))
                                .font_family(theme::MONO_FONT)
                                .child(cmd),
                        )
                        .child(
                            Self::button_kind(
                                "upd-copy-cmd",
                                "copy",
                                "Copy command",
                                ButtonKind::Primary,
                            )
                            .on_click(cx.listener(
                                move |_, _, _, cx| {
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                        copy.clone(),
                                    ))
                                },
                            )),
                        );
                }
                if myxterm_update::target::offers_browser_download(&u.kind)
                    && let Ok((url, _)) = f.download_url(&u.policy)
                {
                    let s = url.to_string();
                    actions = actions.child(
                        Self::button_kind(
                            "upd-open-download",
                            "",
                            "Download in the browser",
                            ButtonKind::Secondary,
                        )
                        .tooltip(crate::files_panel::tip(s.clone(), &[]))
                        .on_click(cx.listener(move |_, _, _, cx| cx.open_url(&s))),
                    );
                }
            }
            Method::Managed(why) | Method::Blocked(why) => {
                actions = actions.child(div().text_color(c(color::TEXT_SECONDARY)).child(*why));
            }
        }
        actions = actions
            .child(
                Self::button_kind("upd-skip", "", skip_label, ButtonKind::Ghost).on_click(
                    cx.listener(|ws, _, _, cx| {
                        ws.upd.skip();
                        cx.notify();
                    }),
                ),
            )
            .child(
                Self::button_kind(
                    "upd-later-day",
                    "clock",
                    "Remind me tomorrow",
                    ButtonKind::Ghost,
                )
                .on_click(cx.listener(|ws, _, _, cx| {
                    ws.upd.remind_later(Snooze::Day);
                    cx.notify();
                })),
            )
            .child(
                Self::button_kind("upd-later-week", "", "In a week", ButtonKind::Ghost).on_click(
                    cx.listener(|ws, _, _, cx| {
                        ws.upd.remind_later(Snooze::Week);
                        cx.notify();
                    }),
                ),
            );
        rows.push(actions.into_any_element());
        rows
    }

    /// The restart / revert sheet (DES-002 §5.4). Enter = install (or revert) when I quit; restart needs a click or
    /// Tab + Space; Esc cancels. Lists live sessions with PROD flagged; an open session editor disables restart.
    pub(super) fn updates_sheet(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let sheet = self.upd_sheet.as_ref()?;
        let tabs: Vec<usize> = (0..self.tabs.len()).collect();
        let live: Vec<crate::close_sheet::LivePane> = tabs
            .iter()
            .filter_map(|i| match self.tabs.get(*i) {
                Some(Tab::Terminal(t)) => Some(t.panes.iter()),
                _ => None,
            })
            .flatten()
            .filter(|p| !p.view.read(cx).exited())
            .map(|p| self.closing_pane(p, cx))
            .collect();
        let n = live.len();
        let prod_n = live
            .iter()
            .filter(|p| p.env.as_deref().is_some_and(myxterm_sessions::is_prod_env))
            .count();
        let text = crate::close_sheet::sheet(&crate::close_sheet::Scope::Quit, &live);
        // BUG-064: tunnels, transfers and file operations stop too; the sheet says so.
        let work = self.quit_work(cx).phrase();
        let unsaved = self.editor.is_some();
        let revert = sheet.mode == SheetMode::Revert;
        let quit_label = if revert {
            "Revert when I quit"
        } else {
            "Install when I quit"
        };
        let sessions = if n == 1 {
            "1 session".to_string()
        } else {
            format!("{n} sessions")
        };
        let verb = if revert { "Revert" } else { "Restart" };
        let restart_label = match (n, prod_n) {
            (0, _) => format!("{verb} now"),
            (_, 0) => format!("{verb} now and close {sessions}"),
            (_, p) => format!("{verb} now and close {sessions} ({p} PRODUCTION)"),
        };
        let focus = sheet.focus;
        // The sheet owns its keyboard (Tab, Space, Enter, Esc): its buttons take no focus of their own, so the ring
        // drawn here is always the button Space would press.
        let ring =
            |b: SheetButton, id: &'static str, label: gpui::SharedString, kind: ButtonKind| {
                Self::button_kind(id, "", label, kind)
                    .tab_index(-1)
                    .when(focus == b, |d| d.shadow(theme::focus_ring()))
            };
        let mut hosts = div().flex().flex_col().gap_1();
        for h in &text.hosts {
            hosts = hosts.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .overflow_hidden()
                    .child(
                        div()
                            .w(px(44.0))
                            .flex_none()
                            .when_some(h.env.as_deref(), |d, e| d.child(env_plate(e, true))),
                    )
                    .child(hop_chain(&h.address, h.jump.as_deref())),
            );
        }
        if text.more > 0 {
            hosts = hosts.child(
                div()
                    .pl(px(52.0))
                    .text_color(c(color::TEXT_TERTIARY))
                    .child(format!("以及另外 {} 项", text.more)),
            );
        }
        Some(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(theme::scrim())
                .occlude()
                .child(
                    div()
                        .track_focus(&self.close_focus)
                        .key_context("UpdateSheet")
                        .on_key_down(cx.listener(move |ws, ev: &KeyDownEvent, window, cx| {
                            let k = &ev.keystroke;
                            let key = if k.key == "tab" && k.modifiers.shift {
                                "shift-tab"
                            } else {
                                k.key.as_str()
                            };
                            let a = crate::updates::sheet_key(key, focus, !unsaved);
                            if a != SheetAction::Nothing {
                                ws.sheet_act(a, window, cx);
                                cx.stop_propagation();
                            }
                        }))
                        .w(px(520.0))
                        .max_w(gpui::relative(0.92))
                        .p_4()
                        .bg(c(color::SURFACE))
                        .border_1()
                        .border_color(c(if prod_n > 0 { color::PROD } else { color::SEPARATOR_STRONG }))
                        .rounded(px(size::R_XL))
                        .shadow(theme::elevation(3))
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(
                            div()
                                .text_size(px(14.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c(color::TEXT))
                                .child(match (n, revert) {
                                    (0, true) => "Reverting stops what is running".to_string(),
                                    (0, false) => "Restarting stops what is running".to_string(),
                                    (_, true) => format!("Reverting will close {sessions}"),
                                    (_, false) => format!("Restarting will close {sessions}"),
                                }),
                        )
                        .child(hosts)
                        .when(n > 0 && !text.tail.is_empty(), |d| {
                            d.child(div().text_color(c(color::TEXT_SECONDARY)).child(text.tail.clone()))
                        })
                        .when(!work.is_empty(), |d| {
                            d.child(div().text_color(c(color::WARN)).child(format!("Also stops: {work}.")))
                        })
                        .when(n > 0, |d| {
                            d.child(div().text_color(c(color::TEXT_SECONDARY)).child(
                                "Sessions will be closed, not suspended. They reopen as cold tabs; nothing reconnects by itself.",
                            ))
                        })
                        .when(revert, |d| {
                            d.child(div().text_color(c(color::TEXT_SECONDARY)).child(
                                "Reverting restores the session store from the snapshot taken before the update: changes made since then are lost unless you export them first.",
                            ))
                        })
                        .when(unsaved, |d| {
                            d.child(div().text_color(c(color::WARN)).child(
                                "The session editor has unsaved changes: save or close it before restarting.",
                            ))
                        })
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .justify_end()
                                .gap_2()
                                .child(
                                    ring(SheetButton::Cancel, "upd-sheet-cancel", "取消".into(), SHEET_CANCEL)
                                        .on_click(cx.listener(|ws, _, window, cx| {
                                            ws.sheet_act(SheetAction::Cancel, window, cx)
                                        })),
                                )
                                .when(!unsaved, |d| {
                                    d.child(
                                        ring(
                                            SheetButton::RestartNow,
                                            "upd-sheet-restart",
                                            restart_label.clone().into(),
                                            ButtonKind::Danger,
                                        )
                                        .on_click(cx.listener(|ws, _, window, cx| {
                                            ws.sheet_act(SheetAction::RestartNow, window, cx)
                                        })),
                                    )
                                })
                                .child(
                                    ring(
                                        SheetButton::InstallOnQuit,
                                        "upd-sheet-quit",
                                        quit_label.into(),
                                        ButtonKind::Primary,
                                    )
                                    .on_click(cx.listener(|ws, _, window, cx| {
                                        ws.sheet_act(SheetAction::InstallOnQuit, window, cx)
                                    })),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(size::CAPTION))
                                .text_color(c(color::TEXT_TERTIARY))
                                .child(if revert {
                                    "↩ reverts when you quit · tab, then space to revert now · esc cancels"
                                } else {
                                    "↩ installs when you quit · tab, then space to restart · esc cancels"
                                }),
                        ),
                )
                .into_any_element(),
        )
    }
}
