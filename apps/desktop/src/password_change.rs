//! "Change password" for a stored login password (GitHub Discussion #87): the two masked fields, the store write and
//! its messages, shared by the session editor's "Change password…" and the quick "Change saved password…" sheet
//! ([`PasswordSheet`], from the tab menu and the session tree's right-click menu) for every session kind (SSH, RDP,
//! Telnet, serial).
//!
//! - The fields are [`SecureInput`]s: wiped fixed buffers, never a `String`; "type it again" is compared in place,
//!   the value leaves only as the vault's zeroizing secret, and both fields are wiped whatever happens (BUG-074).
//! - The write runs on the vault thread ([`crate::vault_io`], BUG-019), serialized with every other credential write.
//!   It replaces the secret of the **same** credential (same id: every session using it gets the new password) in
//!   the OS keychain or the opt-in vault (ADR-0008); nothing goes to the sessions file, nothing is logged. A rejected
//!   mark goes with the old secret.
//! - A password that lives in a password manager is changed there; a key passphrase is not offered here.

use crate::secure_input::{Again, SecureInput};
use crate::theme::{self, c, color, size};
use crate::workspace::Workspace;
use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, KeyDownEvent, Task,
    Window, div, prelude::*, px,
};

/// What the editor says when the first field is empty.
pub(crate) const EMPTY: &str = "Type the new password.";
/// What it says when the two entries differ.
pub(crate) const MISMATCH: &str = "两次输入不一致，请重新输入。";

/// The two masked fields of a password change.
pub(crate) struct PasswordFields {
    pub(crate) secret: Entity<SecureInput>,
    pub(crate) again: Entity<SecureInput>,
}

impl PasswordFields {
    pub(crate) fn new<T: 'static>(cx: &mut Context<T>) -> PasswordFields {
        PasswordFields {
            secret: cx.new(|cx| SecureInput::new("new password", cx)),
            again: cx.new(|cx| SecureInput::new("再次输入", cx)),
        }
    }

    /// Wipes both fields.
    pub(crate) fn clear(&self, cx: &mut App) {
        for f in [&self.secret, &self.again] {
            f.update(cx, |t, cx| t.clear(cx));
        }
    }

    /// The typed password as the vault's zeroizing secret, or why not ([`EMPTY`], [`MISMATCH`]). Both fields are
    /// wiped either way.
    pub(crate) fn take(&self, cx: &mut App) -> Result<myxterm_vault::Secret, &'static str> {
        let verdict = self.secret.read(cx).check_again(self.again.read(cx));
        let secret = self.secret.update(cx, |t, cx| {
            t.take_with(cx, |s| myxterm_vault::Secret::from_slice(s.as_bytes()))
        });
        self.again.update(cx, |t, cx| t.clear(cx));
        match verdict {
            Ok(()) => Ok(secret),
            Err(Again::Empty) => Err(EMPTY),
            Err(Again::Mismatch) => Err(MISMATCH),
            Err(Again::Composing) => Err(crate::secure_input::COMPOSING_TEXT),
            Err(Again::Dropped) => Err(crate::secure_input::DROPPED_TEXT),
        }
    }
}

/// The label of credential `id` when it is a login password stored by MyXterm (keychain or vault), the kind a
/// "Change saved password…" can replace. `None` for a key passphrase, a password-manager source, or no such
/// credential. Reads the credential index only (no secret, no keychain).
pub(crate) fn stored_password(id: &str) -> Option<String> {
    let store = crate::credentials_view::open_store().ok()?;
    stored_password_in(&store, id)
}

fn stored_password_in<S: myxterm_vault::SecretStore>(
    store: &myxterm_vault::CredentialStore<S>,
    id: &str,
) -> Option<String> {
    let row = store.get(id)?;
    (row.kind == myxterm_vault::Kind::Password && row.provider.is_none()).then(|| row.label.clone())
}

/// The store write of a password change (blocking: run it with [`run_job`]). The same credential gets the new
/// secret; it may be released again (its rejected mark is cleared everywhere in this run).
pub(crate) fn rotate_blocking(id: &str, secret: &myxterm_vault::Secret) -> Result<(), String> {
    let _one_at_a_time = crate::vault_io::write_lock();
    let mut s = crate::credentials_view::open_store()?;
    s.rotate(id, secret).map_err(|e| e.to_string())?;
    crate::ssh_tab::clear_rejected(id);
    Ok(())
}

/// After a successful change.
pub(crate) fn saved_text(label: &str, store: &str) -> String {
    format!(
        "New password saved for \u{201c}{label}\u{201d} in the {store}. Every session that uses it sends the new one from now on."
    )
}

/// After a failed change.
pub(crate) fn not_saved_text(e: &str) -> String {
    format!("Not changed: {e}. The old password is still stored; nothing was saved anywhere else.")
}

/// Runs a store `job` on the vault thread for view `T`. If the store hasn't answered after
/// [`crate::vault_io::STORE_TIMEOUT`], `slow` runs once (say so) and the wait goes on; `done` gets the result on the
/// UI thread (a job that panicked reports [`crate::vault_io::LOST`]).
pub(crate) fn run_job<T: 'static>(
    window: &mut Window,
    cx: &mut Context<T>,
    job: impl FnOnce() -> Result<(), String> + Send + 'static,
    slow: impl FnOnce(&mut T, &mut Context<T>) + 'static,
    done: impl FnOnce(&mut T, Result<(), String>, &mut Window, &mut Context<T>) + 'static,
) -> Task<()> {
    let rx = crate::vault_io::spawn(job);
    cx.spawn_in(window, async move |this, cx| {
        let timer = cx
            .background_executor()
            .timer(crate::vault_io::STORE_TIMEOUT);
        let result = match crate::vault_io::first_or_late(rx, timer).await {
            crate::vault_io::Waited::Done(r) => r,
            crate::vault_io::Waited::Late(rx) => {
                let _ = this.update(cx, |v, cx| slow(v, cx));
                rx.await.ok()
            }
        };
        let result = result.unwrap_or_else(|| Err(crate::vault_io::LOST.to_string()));
        let _ = this.update_in(cx, |v, window, cx| done(v, result, window, cx));
    })
}

/// What the quick sheet tells the workspace.
pub(crate) enum SheetEvent {
    /// The new password is stored: show `info`, re-read the credential index (Credentials tab, pickers).
    Saved { info: String },
    /// Cancel / Esc: nothing changed.
    Closed,
}

/// The sheet's Tab stops, in order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stop {
    Secret,
    Again,
    Save,
    Cancel,
}

const STOPS: [Stop; 4] = [Stop::Secret, Stop::Again, Stop::Save, Stop::Cancel];

/// The stop after (or before, `back`) `from`; from outside the sheet, the first field.
fn next_stop(from: Option<Stop>, back: bool) -> Stop {
    let Some(i) = from.and_then(|f| STOPS.iter().position(|s| *s == f)) else {
        return Stop::Secret;
    };
    let n = STOPS.len();
    STOPS[if back { (i + n - 1) % n } else { (i + 1) % n }]
}

/// "Change saved password…" without opening the session editor: a small modal with the editor's two masked fields
/// for the session's stored login password.
pub(crate) struct PasswordSheet {
    id: String,
    label: String,
    session: String,
    /// Saved sessions that use this credential.
    shared: usize,
    fields: PasswordFields,
    save_focus: FocusHandle,
    cancel_focus: FocusHandle,
    focus: FocusHandle,
    busy: Option<String>,
    error: Option<String>,
    _task: Option<Task<()>>,
}

impl EventEmitter<SheetEvent> for PasswordSheet {}

impl Focusable for PasswordSheet {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl PasswordSheet {
    /// A sheet for credential `id` (`label`) of saved session `session`, used by `shared` saved sessions. Focuses
    /// the first field.
    pub(crate) fn new(
        id: String,
        label: String,
        session: String,
        shared: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PasswordSheet {
        let fields = PasswordFields::new(cx);
        window.focus(&fields.secret.focus_handle(cx), cx);
        PasswordSheet {
            id,
            label,
            session,
            shared,
            fields,
            save_focus: cx.focus_handle(),
            cancel_focus: cx.focus_handle(),
            focus: cx.focus_handle(),
            busy: None,
            error: None,
            _task: None,
        }
    }

    fn handle(&self, s: Stop, cx: &App) -> FocusHandle {
        match s {
            Stop::Secret => self.fields.secret.focus_handle(cx),
            Stop::Again => self.fields.again.focus_handle(cx),
            Stop::Save => self.save_focus.clone(),
            Stop::Cancel => self.cancel_focus.clone(),
        }
    }

    fn focused(&self, window: &Window, cx: &App) -> Option<Stop> {
        STOPS
            .into_iter()
            .find(|s| self.handle(*s, cx).is_focused(window))
    }

    /// Cancel / Esc: wipes what was typed.
    fn close(&mut self, cx: &mut Context<Self>) {
        self.fields.clear(cx);
        self._task = None;
        cx.emit(SheetEvent::Closed);
    }

    /// Saves the typed password as the credential's new secret (vault thread). The fields are wiped at once.
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let secret = match self.fields.take(cx) {
            Ok(s) => s,
            Err(why) => {
                self.error = Some(why.into());
                window.focus(&self.fields.secret.focus_handle(cx), cx);
                cx.notify();
                return;
            }
        };
        // Checked again right before writing: the credential may have been deleted or changed meanwhile.
        if stored_password(&self.id).is_none() {
            self.error = Some(
                "This credential no longer exists, or isn't a password MyXterm stores.".into(),
            );
            cx.notify();
            return;
        }
        let store = crate::credentials_view::store_name();
        self.busy = Some(format!(
            "Saving the new password of \u{201c}{}\u{201d} in the {store}\u{2026}",
            self.label
        ));
        self.error = None;
        let id = self.id.clone();
        self._task = Some(run_job(
            window,
            cx,
            move || rotate_blocking(&id, &secret),
            |v: &mut Self, cx| {
                v.busy = Some(crate::vault_io::slow_text(
                    crate::credentials_view::store_name(),
                ));
                cx.notify();
            },
            move |v, r, window, cx| {
                v.busy = None;
                match r {
                    Ok(()) => cx.emit(SheetEvent::Saved {
                        info: saved_text(&v.label, store),
                    }),
                    Err(e) => {
                        v.error = Some(not_saved_text(&e));
                        window.focus(&v.fields.secret.focus_handle(cx), cx);
                    }
                }
                cx.notify();
            },
        ));
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        match k.key.as_str() {
            "escape" => self.close(cx),
            "enter" | "space" if self.focused(window, cx) == Some(Stop::Cancel) => self.close(cx),
            "enter" => self.save(window, cx),
            "space" if self.focused(window, cx) == Some(Stop::Save) => self.save(window, cx),
            "tab" => self.step(k.modifiers.shift, window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    /// Tab / Shift+Tab: the next stop inside the sheet, never out of it.
    fn step(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        let to = next_stop(self.focused(window, cx), back);
        window.focus(&self.handle(to, cx), cx);
    }
}

impl Render for PasswordSheet {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.busy.is_some();
        let who = match myxterm_vault::remember::shared_text(self.shared) {
            Some(n) => format!(
                "Credential \u{201c}{}\u{201d} of session \u{201c}{}\u{201d}, {n}: all of them sign in with the new password.",
                self.label, self.session
            ),
            None => format!(
                "Credential \u{201c}{}\u{201d} of session \u{201c}{}\u{201d}.",
                self.label, self.session
            ),
        };
        let field = |e: &Entity<SecureInput>| div().w(px(200.0)).child(e.clone());
        let mut body = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_size(px(size::UI_SECONDARY))
                    .text_color(c(color::TEXT_SECONDARY))
                    .child(who),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(field(&self.fields.secret))
                    .child(field(&self.fields.again)),
            )
            .child(
                div()
                    .text_size(px(size::UI_SECONDARY))
                    .text_color(c(color::TEXT_TERTIARY))
                    .child(format!(
                        "Stored only in the {}, never in the sessions file.",
                        crate::credentials_view::store_name()
                    )),
            );
        if let Some(b) = &self.busy {
            body = body.child(
                div()
                    .id("pw-sheet-busy")
                    .role(gpui::Role::Status)
                    .aria_label(b.clone())
                    .text_size(px(size::UI_SECONDARY))
                    .text_color(c(color::TEXT_SECONDARY))
                    .child(b.clone()),
            );
        } else if let Some(e) = &self.error {
            body = body.child(
                div()
                    .id("pw-sheet-error")
                    .role(gpui::Role::Alert)
                    .aria_label(e.clone())
                    .text_size(px(size::UI_SECONDARY))
                    .text_color(c(color::WARN))
                    .child(e.clone()),
            );
        }
        let buttons = div()
            .flex()
            .justify_end()
            .gap_2()
            .child(
                Workspace::button("pw-sheet-cancel", "", "取消", false)
                    .track_focus(&self.cancel_focus)
                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            )
            .child(
                Workspace::button(
                    "pw-sheet-save",
                    "lock",
                    if busy {
                        "正在保存…"
                    } else {
                        "保存新密码"
                    },
                    true,
                )
                .track_focus(&self.save_focus)
                .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
            );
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
                    .id("pw-sheet")
                    .track_focus(&self.focus)
                    .role(gpui::Role::Dialog)
                    .aria_label("Change saved password")
                    .on_key_down(cx.listener(Self::on_key))
                    // Tab on a button arrives as the workspace's FocusNextControl / FocusPrevControl (Tab in the
                    // secret fields is a key event): both stay inside the sheet.
                    .on_action(
                        cx.listener(|this, _: &crate::FocusNextControl, window, cx| {
                            this.step(false, window, cx)
                        }),
                    )
                    .on_action(
                        cx.listener(|this, _: &crate::FocusPrevControl, window, cx| {
                            this.step(true, window, cx)
                        }),
                    )
                    .w(px(460.0))
                    .max_w(gpui::relative(0.92))
                    .p_4()
                    .bg(c(color::SURFACE))
                    .border_1()
                    .border_color(c(color::SEPARATOR_STRONG))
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
                            .child("Change saved password"),
                    )
                    .child(body)
                    .child(buttons)
                    .child(
                        div()
                            .text_size(px(size::CAPTION))
                            .text_color(c(color::TEXT_TERTIARY))
                            .child("\u{21a9} saves \u{b7} tab moves \u{b7} esc cancels"),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_walks_both_fields_then_the_buttons_and_wraps() {
        assert_eq!(next_stop(None, false), Stop::Secret);
        assert_eq!(next_stop(Some(Stop::Secret), false), Stop::Again);
        assert_eq!(next_stop(Some(Stop::Again), false), Stop::Save);
        assert_eq!(next_stop(Some(Stop::Save), false), Stop::Cancel);
        assert_eq!(next_stop(Some(Stop::Cancel), false), Stop::Secret);
        assert_eq!(next_stop(Some(Stop::Secret), true), Stop::Cancel);
    }

    /// Only a login password MyXterm stores is offered: not a key passphrase, not a password-manager source, not a
    /// missing id. Reading it never touches a secret.
    #[test]
    fn only_a_stored_login_password_can_be_changed_here() {
        let dir =
            std::env::temp_dir().join(format!("myxterm-pw-change-{}-offer", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = myxterm_vault::CredentialStore::load(
            dir.join("c.toml"),
            myxterm_vault::MemoryStore::new(),
        )
        .unwrap();
        let pw = s
            .add(
                myxterm_vault::Credential::new("ops@db1", myxterm_vault::Kind::Password),
                &myxterm_vault::Secret::from_slice(b"pw"),
            )
            .unwrap();
        let key = s
            .add(
                myxterm_vault::Credential::new("deploy key", myxterm_vault::Kind::KeyPassphrase),
                &myxterm_vault::Secret::from_slice(b"kp"),
            )
            .unwrap();
        assert_eq!(stored_password_in(&s, &pw).as_deref(), Some("ops@db1"));
        assert_eq!(stored_password_in(&s, &key), None);
        assert_eq!(stored_password_in(&s, "c-missing"), None);
    }

    #[test]
    fn messages_name_the_credential_and_never_a_secret() {
        let t = saved_text("ops@db1", "macOS 钥匙串");
        assert!(t.contains("ops@db1") && t.contains("macOS 钥匙串") && t.contains("Every session"));
        assert!(not_saved_text("keychain locked").contains("old password is still stored"));
    }
}

/// BUG-088 in real fields and in the real sheet: text typed the way macOS delivers dictated or injected text (every
/// key-down reports key code 0, "a"; the characters come as the OS-committed text).
#[cfg(test)]
mod ui_tests {
    use super::*;
    use gpui::{Keystroke, Modifiers, PlatformInput, TestAppContext, VisualTestContext};

    /// Types `text` into `field` as macOS does for synthetic, dictated or replaced text: a key-down for key code 0
    /// ("a", which the field must leave alone), then the character as committed text.
    fn type_injected(field: &Entity<SecureInput>, text: &str, cx: &mut VisualTestContext) {
        for ch in text.chars() {
            let handled = cx.update(|window, cx| {
                let down = KeyDownEvent {
                    keystroke: Keystroke {
                        modifiers: Modifiers::none(),
                        key: "a".into(),
                        key_char: Some("a".into()),
                    },
                    is_held: false,
                    prefer_character_input: false,
                };
                !window
                    .dispatch_event(PlatformInput::KeyDown(down), cx)
                    .propagate
            });
            assert!(!handled, "the key-down types nothing");
            let mut utf8 = [0u8; 4];
            let s: &str = ch.encode_utf8(&mut utf8);
            field.update_in(cx, |f, window, cx| {
                gpui::EntityInputHandler::replace_text_in_range(f, None, s, window, cx)
            });
        }
        cx.run_until_parked();
    }

    fn focus(field: &Entity<SecureInput>, cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            let h = field.read(cx).focus_handle(cx);
            window.focus(&h, cx);
        });
        cx.run_until_parked();
    }

    fn is_focused(field: &Entity<SecureInput>, cx: &mut VisualTestContext) -> bool {
        cx.update(|window, cx| field.read(cx).focus_handle(cx).is_focused(window))
    }

    struct Host {
        fields: PasswordFields,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .child(self.fields.secret.clone())
                .child(self.fields.again.clone())
        }
    }

    /// Same-length entries that differ are refused (the report: "qa-test-three" / "qa-test-thrXX"), an empty first
    /// entry is refused, and equal entries give exactly what was typed, not what the key codes say. Both fields are
    /// wiped every time.
    #[gpui::test]
    fn the_fields_hold_the_committed_text_and_refuse_a_mismatch(cx: &mut TestAppContext) {
        let (host, cx) = cx.add_window_view(|_, cx| Host {
            fields: PasswordFields::new(cx),
        });
        cx.run_until_parked();
        let (secret, again) =
            host.read_with(cx, |h, _| (h.fields.secret.clone(), h.fields.again.clone()));
        let take = |cx: &mut VisualTestContext| host.update(cx, |h, cx| h.fields.take(cx));
        let wiped = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| secret.read(cx).is_empty() && again.read(cx).is_empty())
        };

        focus(&secret, cx);
        type_injected(&secret, "qa-test-three", cx);
        focus(&again, cx);
        type_injected(&again, "qa-test-thrXX", cx);
        assert_eq!(take(cx).err(), Some(MISMATCH));
        assert!(wiped(cx));

        focus(&again, cx);
        type_injected(&again, "qa-test-three", cx);
        assert_eq!(take(cx).err(), Some(EMPTY));
        assert!(wiped(cx));

        focus(&secret, cx);
        type_injected(&secret, "qa-test-three", cx);
        focus(&again, cx);
        type_injected(&again, "qa-test-three", cx);
        let s = take(cx).expect("the same entries");
        assert_eq!(s.expose(), b"qa-test-three", "what was typed, not \"aaaa\"");
        assert!(wiped(cx));

        // Text committed while a field doesn't have the keyboard goes nowhere.
        focus(&secret, cx);
        again.update_in(cx, |f, window, cx| {
            gpui::EntityInputHandler::replace_text_in_range(f, None, "x", window, cx)
        });
        assert!(cx.update(|_, cx| again.read(cx).is_empty()));
    }

    /// "Change saved password…": a mismatch is refused by Enter and by the Save button, with the inline error, the
    /// keyboard back in the first field and nothing started (no store job: `busy` stays empty).
    #[gpui::test]
    fn the_sheet_refuses_a_mismatch_by_enter_and_by_save(cx: &mut TestAppContext) {
        let (sheet, cx) = cx.add_window_view(|window, cx| {
            PasswordSheet::new(
                "c-test".into(),
                "lab admin".into(),
                "fw".into(),
                2,
                window,
                cx,
            )
        });
        cx.run_until_parked();
        let (secret, again) =
            sheet.read_with(cx, |s, _| (s.fields.secret.clone(), s.fields.again.clone()));
        assert!(
            is_focused(&secret, cx),
            "the sheet opens in the first field"
        );
        for by_enter in [true, false] {
            focus(&secret, cx);
            type_injected(&secret, "qa-test-three", cx);
            focus(&again, cx);
            type_injected(&again, "qa-test-thrXX", cx);
            if by_enter {
                cx.simulate_keystrokes("enter");
            } else {
                sheet.update_in(cx, |s, window, cx| s.save(window, cx));
                cx.run_until_parked();
            }
            sheet.read_with(cx, |s, _| {
                assert_eq!(s.error.as_deref(), Some(MISMATCH), "by_enter {by_enter}");
                assert!(s.busy.is_none() && s._task.is_none(), "nothing was written");
            });
            assert!(is_focused(&secret, cx), "the keyboard stays in the form");
            assert!(cx.update(|_, cx| secret.read(cx).is_empty() && again.read(cx).is_empty()));
        }
        // Nothing typed: refused the same way.
        cx.simulate_keystrokes("enter");
        sheet.read_with(cx, |s, _| {
            assert_eq!(s.error.as_deref(), Some(EMPTY));
            assert!(s.busy.is_none());
        });
    }

    fn commit(
        field: &Entity<SecureInput>,
        range: Option<std::ops::Range<usize>>,
        text: &str,
        cx: &mut VisualTestContext,
    ) {
        field.update_in(cx, |f, window, cx| {
            gpui::EntityInputHandler::replace_text_in_range(f, range, text, window, cx)
        });
        cx.run_until_parked();
    }

    fn mark(field: &Entity<SecureInput>, text: &str, cx: &mut VisualTestContext) {
        field.update_in(cx, |f, window, cx| {
            gpui::EntityInputHandler::replace_and_mark_text_in_range(
                f, None, text, None, window, cx,
            )
        });
        cx.run_until_parked();
    }

    /// PR #174 review F1 and F2 in real fields: the macOS accent popup replacing the last character gives one "é";
    /// a replacement anywhere else is dropped and the pair refused; a composition in progress refuses the pair and
    /// shows nothing of its text; a commit ends it, and so does leaving the field.
    #[gpui::test]
    fn replacements_and_compositions_never_give_a_wrong_secret(cx: &mut TestAppContext) {
        let (host, cx) = cx.add_window_view(|_, cx| Host {
            fields: PasswordFields::new(cx),
        });
        // Focus and blur events go to an active window.
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let (secret, again) =
            host.read_with(cx, |h, _| (h.fields.secret.clone(), h.fields.again.clone()));
        let take = |cx: &mut VisualTestContext| host.update(cx, |h, cx| h.fields.take(cx));
        let fill = |field: &Entity<SecureInput>, cx: &mut VisualTestContext| {
            focus(field, cx);
            commit(field, None, "pass", cx);
            commit(field, None, "e", cx);
            commit(field, Some(4..5), "\u{e9}", cx);
        };
        fill(&secret, cx);
        fill(&again, cx);
        let s = take(cx).expect("the same entries");
        assert_eq!(
            s.expose(),
            "pass\u{e9}".as_bytes(),
            "one \u{e9}, not e\u{e9}"
        );

        // A replacement not at the end: dropped, never appended, and the pair is refused.
        focus(&secret, cx);
        commit(&secret, None, "abc", cx);
        commit(&secret, Some(0..1), "X", cx);
        focus(&again, cx);
        commit(&again, None, "abc", cx);
        assert_eq!(
            cx.update(|_, cx| secret.read(cx).input_problem()),
            Some(Again::Dropped)
        );
        assert_eq!(take(cx).err(), Some(crate::secure_input::DROPPED_TEXT));
        assert_eq!(cx.update(|_, cx| secret.read(cx).input_problem()), None);

        // Composing in the second field: refused, whatever the two fields hold.
        focus(&secret, cx);
        commit(&secret, None, "abc", cx);
        focus(&again, cx);
        commit(&again, None, "abc", cx);
        mark(&again, "\u{304b}", cx);
        assert_eq!(
            cx.update(|_, cx| again.read(cx).input_problem()),
            Some(Again::Composing)
        );
        assert_eq!(take(cx).err(), Some(crate::secure_input::COMPOSING_TEXT));
        // The commit ends it (and is typed in); an empty pre-edit ends it too.
        commit(&again, None, "x", cx);
        assert_eq!(cx.update(|_, cx| again.read(cx).input_problem()), None);
        mark(&again, "\u{304b}", cx);
        mark(&again, "", cx);
        assert_eq!(cx.update(|_, cx| again.read(cx).input_problem()), None);
        // Leaving the field drops a composition left behind.
        mark(&again, "\u{304b}", cx);
        focus(&secret, cx);
        assert_eq!(cx.update(|_, cx| again.read(cx).input_problem()), None);
    }

    /// Review F2 in the sheet: Enter while an input method composes in a field submits nothing and says why.
    #[gpui::test]
    fn the_sheet_refuses_while_an_input_method_composes(cx: &mut TestAppContext) {
        let (sheet, cx) = cx.add_window_view(|window, cx| {
            PasswordSheet::new("c-test".into(), "lab".into(), "fw".into(), 1, window, cx)
        });
        cx.run_until_parked();
        let (secret, again) =
            sheet.read_with(cx, |s, _| (s.fields.secret.clone(), s.fields.again.clone()));
        focus(&secret, cx);
        commit(&secret, None, "pw", cx);
        focus(&again, cx);
        commit(&again, None, "pw", cx);
        mark(&again, "\u{304b}", cx);
        cx.simulate_keystrokes("enter");
        sheet.read_with(cx, |s, _| {
            assert_eq!(
                s.error.as_deref(),
                Some(crate::secure_input::COMPOSING_TEXT)
            );
            assert!(s.busy.is_none() && s._task.is_none(), "nothing was written");
        });
    }
}
