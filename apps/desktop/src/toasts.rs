//! Toasts (APP-005, DES-007 §5.10): short confirmations ("Saved…", "Moved to…", "Opened … in Windows App") appear
//! bottom-right above the status bar and go away by themselves; warnings and errors stay banners until dismissed.
//! At most three; each has one one-shot timer (nothing polls, idle stays at 0 %). A toast may carry one action
//! ("Undo", SESSION_TREE_R1 §1.6): it stays 8 s, waits while the pointer is on it, and never takes keyboard focus.

use super::*;
use std::time::Duration;

/// How long a toast stays.
const TOAST_TTL: Duration = Duration::from_secs(4);
/// How long a toast with an action stays (R1 §1.6).
const ACTION_TTL: Duration = Duration::from_secs(8);
/// While the pointer rests on a toast, its timer re-checks after this long.
const HOVER_RECHECK: Duration = Duration::from_secs(2);
pub(super) const TOAST_MAX: usize = 3;

pub(crate) struct Toast {
    pub id: u64,
    pub text: String,
    pub action: Option<ToastAction>,
}

/// The one action a toast can offer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ToastAction {
    /// Undo the tree operation with this sequence number (only while it is still the latest one).
    Undo(u64),
}

/// Whether a banner text is a warning (stays a banner) rather than a confirmation (becomes a toast).
pub(crate) fn is_warning(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "couldn't",
        "can't",
        "cannot",
        "failed",
        "error",
        "not saved",
        "refused",
        "denied",
        "invalid",
        "no ",
        "isn't",
        "doesn't",
        "won't",
    ]
    .iter()
    .any(|w| lower.contains(w))
}

impl Workspace {
    pub(crate) fn push_toast(&mut self, text: String, cx: &mut Context<Self>) {
        self.push_toast_with(text, None, cx);
    }

    pub(crate) fn push_toast_with(
        &mut self,
        text: String,
        action: Option<ToastAction>,
        cx: &mut Context<Self>,
    ) {
        self.toast_seq += 1;
        let id = self.toast_seq;
        self.toasts.push(Toast { id, text, action });
        while self.toasts.len() > TOAST_MAX {
            self.toasts.remove(0);
        }
        let ttl = if action.is_some() {
            ACTION_TTL
        } else {
            TOAST_TTL
        };
        Self::expire_toast(id, ttl, cx);
        cx.notify();
    }

    /// One one-shot timer per toast; a hovered toast re-arms it instead of disappearing under the pointer.
    fn expire_toast(id: u64, after: Duration, cx: &mut Context<Self>) {
        cx.spawn(async move |ws, cx| {
            cx.background_executor().timer(after).await;
            let _ = ws.update(cx, |ws, cx| {
                if ws.toast_hover == Some(id) {
                    Self::expire_toast(id, HOVER_RECHECK, cx);
                    return;
                }
                ws.toasts.retain(|t| t.id != id);
                cx.notify();
            });
        })
        .detach();
    }

    fn run_toast_action(&mut self, id: u64, action: ToastAction, cx: &mut Context<Self>) {
        self.toasts.retain(|t| t.id != id);
        match action {
            ToastAction::Undo(seq) => self.tree_undo(Some(seq), cx),
        }
        cx.notify();
    }

    pub(crate) fn toast_stack(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        if self.toasts.is_empty() {
            return None;
        }
        let mut stack = div()
            .absolute()
            .right(px(16.0))
            .bottom(px(size::STATUS_BAR + 12.0))
            .flex()
            .flex_col()
            .gap_2()
            .items_end();
        for t in &self.toasts {
            let id = t.id;
            let action = t.action;
            stack = stack.child(
                div()
                    .id(("toast", id as usize))
                    .w(px(320.0))
                    .px_3()
                    .py(px(10.0))
                    .rounded(px(size::R_LG))
                    .bg(c(color::RAISED))
                    .border_1()
                    .border_color(c(color::BORDER))
                    .shadow(theme::elevation(2))
                    .occlude()
                    .on_hover(cx.listener(move |ws, hovered: &bool, _, _| {
                        if *hovered {
                            ws.toast_hover = Some(id);
                        } else if ws.toast_hover == Some(id) {
                            ws.toast_hover = None;
                        }
                    }))
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(size::UI_SECONDARY))
                    .text_color(c(color::TEXT))
                    .child(icon("status-ok", 14.0, color::OK))
                    .child(div().flex_1().min_w_0().child(t.text.clone()))
                    // The action is a plain click target, not a tab stop: a toast never takes focus.
                    .when_some(action, |d, action| {
                        d.child(
                            div()
                                .id(("toast-action", id as usize))
                                .h(px(22.0))
                                .px_2()
                                .flex()
                                .flex_none()
                                .items_center()
                                .rounded(px(size::R_SM))
                                .cursor_pointer()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(c(color::ACCENT))
                                .hover(|s| s.bg(c(color::HOVER)))
                                .on_click(cx.listener(move |ws, _, _, cx| {
                                    ws.run_toast_action(id, action, cx)
                                }))
                                .child(match action {
                                    ToastAction::Undo(_) => "撤销",
                                }),
                        )
                    })
                    .child(
                        focusable(div().id(("toast-close", id as usize)))
                            .size(px(20.0))
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .rounded(px(size::R_SM))
                            .cursor_pointer()
                            .hover(|s| s.bg(c(color::HOVER)))
                            .on_click(cx.listener(move |ws, _, _, cx| {
                                ws.toasts.retain(|t| t.id != id);
                                cx.notify();
                            }))
                            .child(icon("close", 12.0, color::TEXT_TERTIARY)),
                    ),
            );
        }
        Some(stack)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmations_become_toasts_and_problems_stay_banners() {
        for ok in [
            "Saved \"rdp-via-db\".",
            "Moved to DC-East.",
            "Opened \"win-lab\" in Windows App.",
            "Updated \"x\".",
        ] {
            assert!(!is_warning(ok), "{ok}");
        }
        for warn in [
            "Couldn't save the session: disk full",
            "Can't open: no terminal",
            "Import failed: bad file",
            "Host key refused",
        ] {
            assert!(is_warning(warn), "{warn}");
        }
    }
}
