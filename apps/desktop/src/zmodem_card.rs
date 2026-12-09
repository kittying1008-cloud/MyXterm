//! In-band ZMODEM transfers in a terminal pane (XFER-101): the offer card, the progress strip and the summary.
//!
//! The pane's session output goes through `myxterm_zmodem`'s filter. When a waiting `sz`/`rz` announces itself the
//! card appears (after a short quiet period, never taking focus, no Enter default: type-ahead can't accept it). The
//! accepting button needs a second press on PROD. While a transfer runs, typed input is dropped by the session (the
//! protocol owns the wire) and Ctrl+C cancels. Everything is an overlay: the grid never resizes, the remote end
//! never sees a SIGWINCH mid-transfer.

use super::TerminalView;
use crate::theme::{c, color, size};
use gpui::{
    ClipboardItem, Context, FontWeight, IntoElement, PathPromptOptions, Task, div, prelude::*, px,
};
use myxterm_zmodem::{Direction, Offer, Outcome, Pane, Status};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Shown only after the announcing header has been followed by this much quiet (a `cat` of a capture goes on
/// printing; a waiting program doesn't).
const QUIET: Duration = Duration::from_millis(150);
/// The second press on PROD counts only after this long (no double-click acceptance).
const ARM: Duration = Duration::from_millis(1000);
/// Files listed by name on the cards; the rest are counted.
const LISTED: usize = 5;

pub(super) struct Zm {
    pane: Pane,
    /// Where downloads go (the Downloads folder unless chosen on the card).
    dir: PathBuf,
    /// Upload: the files chosen, with their sizes.
    files: Option<Vec<(PathBuf, u64)>>,
    /// PROD: when the accepting button was first pressed.
    armed: Option<Instant>,
    /// The offer the card answers (a new offer resets the arming and the chosen files).
    offer_since: Option<Instant>,
    note: Option<String>,
    _wake: Task<()>,
}

fn downloads_dir() -> PathBuf {
    crate::platform::home_dir()
        .map(|h| h.join("Downloads"))
        .unwrap_or_else(std::env::temp_dir)
}

pub(super) fn human(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

fn button(id: &'static str, label: String, strong: bool) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(22.0))
        .px_2()
        .flex()
        .flex_none()
        .items_center()
        .rounded(px(size::R_SM))
        .cursor_pointer()
        .border_1()
        .border_color(c(if strong {
            color::ACCENT
        } else {
            color::SEPARATOR_STRONG
        }))
        .hover(|s| s.bg(c(color::HOVER)))
        .text_color(c(color::TEXT))
        .child(label)
}

impl TerminalView {
    /// Puts the ZMODEM filter in front of this pane's session (each new session after a reconnect gets a new one).
    /// Sessions whose output can't be filtered (local shells on Windows) get none.
    pub(super) fn attach_zmodem(&mut self, cx: &mut Context<Self>) {
        self.zm = None;
        if !self.session.can_filter_output() {
            return;
        }
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<()>();
        let (pane, filter) = myxterm_zmodem::pane(move || {
            let _ = tx.unbounded_send(());
        });
        if self
            .session
            .set_output_filter(Some(Box::new(filter)))
            .is_err()
        {
            return;
        }
        let wake = cx.spawn(async move |this, cx| {
            use futures::StreamExt;
            while rx.next().await.is_some() {
                while rx.try_recv().is_ok() {}
                if this.update(cx, |v, cx| v.zmodem_changed(cx)).is_err() {
                    break;
                }
            }
        });
        self.zm = Some(Zm {
            pane,
            dir: downloads_dir(),
            files: None,
            armed: None,
            offer_since: None,
            note: None,
            _wake: wake,
        });
    }

    fn zmodem_changed(&mut self, cx: &mut Context<Self>) {
        let Some(z) = &mut self.zm else { return };
        match z.pane.status() {
            Status::Offered { .. } if self.session.alt_screen() => {
                // A header shown by a pager or editor is printed text, not a waiting program.
                z.pane.ignore();
            }
            Status::Offered { since, .. } => {
                if z.offer_since != Some(since) {
                    z.offer_since = Some(since);
                    z.armed = None;
                    z.files = None;
                    z.note = None;
                }
                // Draw again once the quiet period has passed.
                cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(QUIET + Duration::from_millis(10))
                        .await;
                    let _ = this.update(cx, |_, cx| cx.notify());
                })
                .detach();
            }
            Status::Idle => {
                z.files = None;
                z.armed = None;
            }
            _ => {}
        }
        cx.emit(super::TerminalEvent::Attention);
        cx.notify();
    }

    /// A ZMODEM offer waits for an answer or a transfer runs (tab badge).
    pub(super) fn zmodem_attention(&self) -> bool {
        self.zm
            .as_ref()
            .is_some_and(|z| matches!(z.pane.status(), Status::Offered { .. }))
    }

    /// While a transfer runs, plain Ctrl+C cancels it (other keys go their usual way; the session drops what they
    /// would send, and app shortcuts such as Ctrl+Shift+C keep working). Esc declines a shown offer. Returns whether
    /// the key was taken. The summary card never takes a key: it closes with its button (R2 N4).
    pub(super) fn zmodem_key(
        &mut self,
        key: &str,
        ctrl: bool,
        shift: bool,
        alt: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(z) = &mut self.zm else { return false };
        match z.pane.status() {
            Status::Running(_) if ctrl && !shift && !alt && key == "c" => {
                z.pane.cancel();
                cx.notify();
                true
            }
            Status::Offered { since, .. } if since.elapsed() >= QUIET && key == "escape" => {
                z.pane.decline(&self.session.raw_writer());
                cx.notify();
                true
            }
            _ => false,
        }
    }

    /// The session ended (exit, disconnect): a running transfer can't continue.
    pub(super) fn zmodem_session_ended(&mut self) {
        if let Some(z) = &self.zm {
            z.pane.cancel();
        }
    }

    fn zm_accept(&mut self, cx: &mut Context<Self>) {
        let prod = self.link.prod();
        let Some(z) = &mut self.zm else { return };
        if prod {
            match z.armed {
                Some(t) if t.elapsed() >= ARM => {}
                Some(_) => return,
                None => {
                    z.armed = Some(Instant::now());
                    cx.notify();
                    return;
                }
            }
        }
        z.armed = None;
        let wire = std::sync::Arc::new(self.session.raw_writer());
        let result = match z.pane.status() {
            Status::Offered {
                offer: Offer::Download,
                ..
            } => z.pane.start_download(wire, z.dir.clone()),
            Status::Offered {
                offer: Offer::Upload,
                ..
            } => match z.files.take() {
                Some(files) => z
                    .pane
                    .start_upload(wire, files.into_iter().map(|(p, _)| p).collect()),
                None => Err("choose files first".into()),
            },
            _ => Err("the remote program stopped waiting; run it again".into()),
        };
        z.note = result.err();
        cx.notify();
    }

    fn zm_choose_files(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("发送".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let _ = this.update(cx, |v, cx| {
                if let Some(z) = &mut v.zm {
                    let files: Vec<(PathBuf, u64)> = paths
                        .into_iter()
                        .map(|p| {
                            let len = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                            (p, len)
                        })
                        .collect();
                    z.files = (!files.is_empty()).then_some(files);
                    z.armed = None;
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn zm_choose_dir(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("保存到此处".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(mut paths))) = rx.await else {
                return;
            };
            let Some(dir) = paths.pop() else { return };
            let _ = this.update(cx, |v, cx| {
                if let Some(z) = &mut v.zm {
                    z.dir = dir;
                    z.armed = None;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The card or strip, if anything is to be shown.
    pub(super) fn zmodem_overlay(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let z = self.zm.as_ref()?;
        let status = z.pane.status();
        let prod = self.link.prod();
        let host = self.identity.default_title();
        let armed = z.armed.is_some();
        let mut lines: Vec<(String, u32)> = Vec::new();
        let mut buttons: Vec<gpui::Stateful<gpui::Div>> = Vec::new();
        let mut progress: Option<f32> = None;
        let title: String;
        match &status {
            Status::Idle => return None,
            Status::Offered { since, .. } if since.elapsed() < QUIET => return None,
            Status::Offered {
                offer: Offer::Download,
                ..
            } => {
                title = "ZMODEM: the remote program wants to send files".into();
                lines.push((format!("Save in {}", z.dir.display()), color::TEXT));
                lines.push((
                    format!(
                        "Names are chosen by the remote end and made safe; existing files are never replaced; at most \
                         {} files of up to 4 GiB each.",
                        myxterm_zmodem::MAX_FILES
                    ),
                    color::TEXT_SECONDARY,
                ));
                if prod {
                    lines.push((
                        if armed {
                            format!(
                                "PROD {host}: press Receive again to accept files from this host."
                            )
                        } else {
                            format!("PROD {host}: files will leave this production host.")
                        },
                        color::PROD_TEXT,
                    ));
                }
                buttons.push(
                    button(
                        "zm-accept",
                        if armed {
                            "Receive (confirm)".into()
                        } else {
                            "Receive".into()
                        },
                        true,
                    )
                    .on_click(cx.listener(|v, _, _, cx| v.zm_accept(cx))),
                );
                buttons.push(
                    button("zm-dir", "Folder…".into(), false)
                        .on_click(cx.listener(|v, _, _, cx| v.zm_choose_dir(cx))),
                );
                buttons.push(
                    button("zm-decline", "Decline (Esc)".into(), false).on_click(cx.listener(
                        |v, _, _, cx| {
                            if let Some(z) = &v.zm {
                                z.pane.decline(&v.session.raw_writer());
                            }
                            cx.notify();
                        },
                    )),
                );
            }
            Status::Offered {
                offer: Offer::Upload,
                ..
            } => {
                title = "ZMODEM: the remote program is waiting for files".into();
                match &z.files {
                    None => lines.push(("Choose the files to send.".into(), color::TEXT_SECONDARY)),
                    Some(files) => {
                        let total: u64 = files.iter().map(|(_, n)| n).sum();
                        lines.push((
                            format!(
                                "{} file{}, {} to {host}, into the remote program's current folder:",
                                files.len(),
                                if files.len() == 1 { "" } else { "s" },
                                human(total)
                            ),
                            color::TEXT,
                        ));
                        for (p, n) in files.iter().take(LISTED) {
                            let name = p
                                .file_name()
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            lines.push((format!("  {name}  {}", human(*n)), color::TEXT_SECONDARY));
                        }
                        if files.len() > LISTED {
                            lines.push((
                                format!("  and {} more", files.len() - LISTED),
                                color::TEXT_SECONDARY,
                            ));
                        }
                    }
                }
                if prod {
                    lines.push((
                        if armed {
                            format!(
                                "PROD {host}: press Send again to write these files on this host."
                            )
                        } else {
                            format!("PROD {host}: files will be written on this production host.")
                        },
                        color::PROD_TEXT,
                    ));
                }
                if z.files.is_some() {
                    buttons.push(
                        button(
                            "zm-accept",
                            if armed {
                                "Send (confirm)".into()
                            } else {
                                "发送".into()
                            },
                            true,
                        )
                        .on_click(cx.listener(|v, _, _, cx| v.zm_accept(cx))),
                    );
                }
                buttons.push(
                    button(
                        "zm-files",
                        if z.files.is_some() {
                            "Choose again…".into()
                        } else {
                            "Choose files…".into()
                        },
                        z.files.is_none(),
                    )
                    .on_click(cx.listener(|v, _, _, cx| v.zm_choose_files(cx))),
                );
                buttons.push(
                    button("zm-decline", "Decline (Esc)".into(), false).on_click(cx.listener(
                        |v, _, _, cx| {
                            if let Some(z) = &v.zm {
                                z.pane.decline(&v.session.raw_writer());
                            }
                            cx.notify();
                        },
                    )),
                );
            }
            Status::Running(p) | Status::Stopping(p) => {
                let stopping = matches!(status, Status::Stopping(_));
                let verb = match p.direction {
                    Direction::Download => "Receiving",
                    Direction::Upload => "Sending",
                };
                title = if stopping {
                    "ZMODEM: stopping…".into()
                } else if p.file.is_empty() {
                    format!("ZMODEM: {verb}… (waiting for the remote program)")
                } else {
                    format!("ZMODEM: {verb} {}", p.file)
                };
                let secs = p.started.elapsed().as_secs_f64().max(0.001);
                let mut line = if p.size > 0 {
                    format!("{} of {}", human(p.done), human(p.size))
                } else {
                    human(p.done)
                };
                line.push_str(&format!(
                    "  ·  {} file{} done{}  ·  {}/s",
                    p.files_done,
                    if p.files_done == 1 { "" } else { "s" },
                    p.files_total
                        .map(|t| format!(" of {t}"))
                        .unwrap_or_default(),
                    human((p.bytes as f64 / secs) as u64)
                ));
                lines.push((line, color::TEXT_SECONDARY));
                if prod {
                    lines.push((format!("PROD {host}"), color::PROD_TEXT));
                }
                if p.size > 0 {
                    progress = Some((p.done as f32 / p.size as f32).clamp(0.0, 1.0));
                }
                if !stopping {
                    buttons.push(
                        button("zm-cancel", "Cancel (Ctrl+C)".into(), false).on_click(cx.listener(
                            |v, _, _, cx| {
                                if let Some(z) = &v.zm {
                                    z.pane.cancel();
                                }
                                cx.notify();
                            },
                        )),
                    );
                }
            }
            Status::Done(s) => {
                let ok = s
                    .files
                    .iter()
                    .filter(|f| matches!(f.outcome, Outcome::Saved(_) | Outcome::Sent))
                    .count();
                title = match (s.direction, &s.error, s.cancelled) {
                    (_, _, true) => "ZMODEM: cancelled".into(),
                    (_, Some(_), _) => "ZMODEM: transfer failed".into(),
                    (Direction::Download, None, _) => format!(
                        "ZMODEM: received {ok} file{}",
                        if ok == 1 { "" } else { "s" }
                    ),
                    (Direction::Upload, None, _) => {
                        format!("ZMODEM: sent {ok} file{}", if ok == 1 { "" } else { "s" })
                    }
                };
                if let Some(e) = &s.error {
                    lines.push((e.clone(), color::ERROR));
                }
                for f in s.files.iter().take(LISTED) {
                    let (text, col) = match &f.outcome {
                        Outcome::Saved(p) => (
                            format!(
                                "{} → {}  {}  SHA-256 {}{}",
                                f.name,
                                p.display(),
                                human(f.size),
                                f.sha256.as_deref().unwrap_or(""),
                                if f.larger_than_announced {
                                    "  (larger than announced)"
                                } else {
                                    ""
                                }
                            ),
                            color::TEXT_SECONDARY,
                        ),
                        Outcome::Sent => (
                            format!("{}  {}  sent", f.name, human(f.size)),
                            color::TEXT_SECONDARY,
                        ),
                        Outcome::SkippedByRemote => (
                            format!(
                                "{}: skipped by the remote program (a file with that name exists there?)",
                                f.name
                            ),
                            color::WARN,
                        ),
                        Outcome::Skipped(r) => (format!("{}: skipped: {r}", f.name), color::WARN),
                        Outcome::Failed(r) => (format!("{}: {r}", f.name), color::ERROR),
                    };
                    lines.push((text, col));
                }
                if s.files.len() > LISTED {
                    lines.push((
                        format!("以及另外 {} 项", s.files.len() - LISTED),
                        color::TEXT_SECONDARY,
                    ));
                }
                if s.direction == Direction::Download && ok > 0 {
                    lines.push((
                        "SHA-256 is of what arrived (integrity, not proof of origin).".into(),
                        color::TEXT_TERTIARY,
                    ));
                }
                let report: String = s
                    .files
                    .iter()
                    .map(|f| match &f.outcome {
                        Outcome::Saved(p) => {
                            format!(
                                "{}  {}  {}\n",
                                f.sha256.as_deref().unwrap_or(""),
                                f.size,
                                p.display()
                            )
                        }
                        o => format!("{}  {}  {o:?}\n", f.name, f.size),
                    })
                    .collect();
                buttons.push(
                    button("zm-copy", "Copy list".into(), false).on_click(cx.listener(
                        move |_, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(report.clone()))
                        },
                    )),
                );
                if s.direction == Direction::Download && ok > 0 {
                    let dir = z.dir.clone();
                    buttons.push(
                        button("zm-reveal", "Show folder".into(), false)
                            .on_click(cx.listener(move |_, _, _, cx| cx.reveal_path(&dir))),
                    );
                }
                buttons.push(
                    button("zm-close", "关闭".into(), false).on_click(cx.listener(
                        |v, _, _, cx| {
                            if let Some(z) = &v.zm {
                                z.pane.dismiss();
                            }
                            cx.notify();
                        },
                    )),
                );
            }
        }
        if let Some(n) = &z.note {
            lines.push((n.clone(), color::ERROR));
        }
        let border = if prod { color::PROD } else { color::BORDER };
        Some(
            div()
                .absolute()
                .top(px(12.0))
                .left(px(12.0))
                .right(px(12.0))
                .flex()
                .justify_center()
                .child(
                    div()
                        .id("zmodem-card")
                        .max_w(px(720.0))
                        .min_w_0()
                        .p_3()
                        .bg(c(color::RAISED))
                        .border_1()
                        .border_color(c(border))
                        .rounded(px(6.0))
                        .shadow(crate::theme::elevation(2))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .text_size(px(size::UI_TEXT))
                        .text_color(c(color::TEXT))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .when(prod, |d| d.child(crate::workspace::env_plate("prod", true)))
                                .child(div().font_weight(FontWeight::SEMIBOLD).child(title)),
                        )
                        .children(lines.into_iter().map(|(t, col)| {
                            div()
                                .text_size(px(size::UI_SECONDARY))
                                .text_color(c(col))
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(t)
                        }))
                        .when_some(progress, |d, f| {
                            d.child(
                                div()
                                    .h(px(4.0))
                                    .w_full()
                                    .rounded(px(2.0))
                                    .bg(c(color::BORDER))
                                    .child(
                                        div()
                                            .h_full()
                                            .rounded(px(2.0))
                                            .bg(c(color::ACCENT))
                                            .w(gpui::relative(f)),
                                    ),
                            )
                        })
                        .child(div().pt_1().flex().gap_2().children(buttons)),
                ),
        )
    }
}
