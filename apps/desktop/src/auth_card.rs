//! In-pane sign-in for built-in-engine SSH tabs (SSH-013, UI_SPEC §3.6, §5): the pane side of
//! [`myxterm_sshterm::UiBroker`].
//!
//! One [`AuthPane`] per connection attempt, owned by its [`crate::terminal_view::TerminalView`] and drawn as an
//! overlay at the top of the terminal (never resizing it). It shows:
//! - a progress line (connecting · verifying host key · signing in · opening shell) until the shell is open;
//! - one card at a time for the broker's questions: host key (first use), password, key passphrase,
//!   keyboard-interactive, "send stored password?";
//! - the host-key hard stop (changed, revoked, unverifiable, unsupported) with Disconnect as the only action;
//! - non-blocking notes (stored password rejected, host key saved, password remembered or not, X11 status) are handed
//!   to the terminal view ([`AuthEvent::Note`]), which shows them in a bar above the terminal: never over its first
//!   lines;
//! - "Remember this password" (VAULT_R1 §5) on password cards and on keyboard-interactive cards with one no-echo
//!   question, when the broker offers it: a real checkbox, never ticked by default (PROD included), stored only after
//!   that hop signed in (the broker holds the answer until then), then assigned to the saved session by the app;
//! - the server's pre-login banner under a "from the server, not verified" label.
//!
//! Focus: a card never takes focus by itself. The terminal view moves focus into the card only while its own pane
//! has focus ([`AuthPane::focus_target`]); a card in a background tab waits and the tab shows a badge
//! ([`AuthPane::needs_attention`]). Secrets are typed into [`SecureInput`] and handed over as [`Secret`]s at once.
//!
//! Type-ahead (BUG-066): the card can appear while the user is still typing a command for the terminal, and focus
//! then moves into it. Keys typed for the terminal must never answer it, so every card has a [`KeyGuard`]:
//! - for [`TYPE_AHEAD_GRACE`] after it appears, it takes no key at all, and auto-repeat never acts on it;
//! - no card has a single-key shortcut, and the cards that decide trust (host key, "send stored password?") have no
//!   default button: only a click, or Enter / Space on a focused button, answers them, and the Tab that reaches the
//!   button and the Enter that presses it each need half a second without any typing before them;
//! - keys it does not take reach nothing (not the card, not the shell, never replayed later) and the card says
//!   typing was paused.

use crate::assets::icon;
use crate::secure_input::SecureInput;
use crate::text_input::TextInput;
use crate::theme::{self, c, color, size};
use crate::workspace::Workspace;
use gpui::{
    App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    KeyDownEvent, KeyboardButton, MouseButton, Role, Task, Toggled, Window, div, prelude::*, px,
};
use myxterm_ssh::{Answer, HopLabel, PromptKind, Secret, Unverified};
use myxterm_sshterm::{
    Ask, Card, Connected, Failure, HardStop, Note, RememberOffer, Reply, Request, Step,
};
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// What happens to keys typed into a built-in-engine pane before its shell is open ([`AuthPane::type_ahead`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeAheadFate {
    /// Still connecting, no card so far: kept for the shell.
    Hold,
    /// The shell is open: what was kept goes now, in order.
    Send,
    /// A card came up, or the attempt failed: nothing kept is ever sent.
    Drop,
}

/// Cards queued behind the visible one at most. The engine asks one question at a time, so this is only a bound.
const MAX_QUEUED: usize = 4;

/// How long a new card takes no key and no click, and how long typing must have paused before a key may decide a
/// trust question (BUG-066). Half a second: longer than the gap between keystrokes of someone typing, short enough
/// not to be noticed by someone who reads the card first.
pub(crate) const TYPE_AHEAD_GRACE: Duration = Duration::from_millis(500);

/// Where a key-down lands on a card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyAt {
    /// A text or password field (typing there is what the card is for).
    Field,
    /// One of the card's buttons or its checkbox.
    Control,
    /// The card itself (cards without fields).
    Card,
}

/// Keyboard protection of the visible card against type-ahead (BUG-066). Pure: the caller passes the time.
#[derive(Debug, Clone)]
struct KeyGuard {
    shown_at: Instant,
    /// The last key-down seen while this card was up: on the card, or dropped by its terminal.
    last_key: Option<Instant>,
    /// A key was held back: the card says typing was paused.
    paused: bool,
    /// The last Enter / Space key-down on a focused button or checkbox passed the guard: its click (GPUI clicks on
    /// key up) may act. Any other key-down clears it.
    armed: bool,
}

impl KeyGuard {
    fn new(now: Instant) -> KeyGuard {
        KeyGuard {
            shown_at: now,
            last_key: None,
            paused: false,
            armed: false,
        }
    }

    fn settled(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.shown_at) >= TYPE_AHEAD_GRACE
    }

    /// The card has been up long enough and nothing was typed for [`TYPE_AHEAD_GRACE`].
    fn quiet(&self, now: Instant) -> bool {
        self.settled(now)
            && self
                .last_key
                .is_none_or(|t| now.saturating_duration_since(t) >= TYPE_AHEAD_GRACE)
    }

    /// A key-down without Cmd / Ctrl on the card. `trust`: a card that decides trust (no fields, no default button).
    /// Returns whether the card's controls may see it; a key they may not see reaches nothing.
    fn key(&mut self, now: Instant, key: &str, held: bool, trust: bool, at: KeyAt) -> bool {
        let quiet = self.quiet(now);
        self.last_key = Some(now);
        let press = matches!(key, "enter" | "space");
        let pass = if !self.settled(now) {
            false
        } else if held && (press || matches!(key, "tab" | "escape")) {
            // Auto-repeat of a key that may have been pressed before the card appeared.
            false
        } else if key == "escape" {
            // Cancelling is always safe.
            true
        } else if trust {
            match key {
                "tab" => quiet,
                "enter" | "space" => quiet && at == KeyAt::Control,
                _ => false,
            }
        } else {
            true
        };
        self.armed = pass && press && at == KeyAt::Control;
        if !pass {
            self.paused = true;
        }
        pass
    }

    /// The terminal under the card dropped a key while the card was up (typing aimed at the shell).
    fn typed_elsewhere(&mut self, now: Instant) {
        self.last_key = Some(now);
        self.paused = true;
        self.armed = false;
    }

    /// Whether a click on one of the card's buttons may act: a mouse click once the card has been up for
    /// [`TYPE_AHEAD_GRACE`] (it may have appeared under a click aimed at the terminal), a keyboard click only after
    /// its key-down passed [`KeyGuard::key`].
    fn click(&mut self, now: Instant, keyboard: bool) -> bool {
        if keyboard {
            std::mem::take(&mut self.armed)
        } else {
            self.settled(now)
        }
    }
}

pub enum AuthEvent {
    /// Attention or connection state changed (tab badge, identity strip).
    Changed,
    /// Disconnect on a hard stop: close this pane.
    CloseRequested,
    /// "Remember this password" stored the hop's password as `credential` (already in the OS store): assign it to
    /// saved session `session` (one write of the sessions file).
    Remembered {
        session: String,
        credential: String,
        label: String,
    },
    /// A note for the pane's note bar (terminal_view.rs).
    Note(Note),
}

enum Field {
    Secret(Entity<SecureInput>),
    /// A keyboard-interactive answer the server asked to echo (e.g. a user name or an OTP).
    Plain(Entity<TextInput>),
}

impl Field {
    fn focus(&self, cx: &App) -> FocusHandle {
        match self {
            Field::Secret(f) => f.focus_handle(cx),
            Field::Plain(f) => f.focus_handle(cx),
        }
    }

    fn is_empty(&self, cx: &App) -> bool {
        match self {
            Field::Secret(f) => f.read(cx).is_empty(),
            Field::Plain(f) => f.read(cx).text().is_empty(),
        }
    }

    /// A secret field whose content isn't what was typed: an input method still composing, or dropped text.
    fn input_problem(&self, cx: &App) -> bool {
        match self {
            Field::Secret(f) => f.read(cx).input_problem().is_some(),
            Field::Plain(_) => false,
        }
    }

    fn take(&self, cx: &mut App) -> Secret {
        match self {
            Field::Secret(f) => f.update(cx, |f, cx| f.take_secret(cx)),
            Field::Plain(f) => Secret::new(f.update(cx, |f, cx| f.take_text(cx))),
        }
    }
}

struct Active {
    card: Card,
    fields: Vec<Field>,
    /// "Remember this password" ticked (only meaningful when the card offers it). Starts unticked, or as the user
    /// left it on this hop's previous card ([`RememberChoices`]). For "Update the saved password": starts as the
    /// broker says (ticked, except on PROD), or as the user left it.
    remember: bool,
    /// Saved sessions that use the credential an "Update" card would change (said on the card when more than one).
    shared: usize,
    /// Type-ahead protection, from the moment this card became visible.
    guard: KeyGuard,
}

/// A card that decides trust: no field to type into, no default button, no key acts on it until typing paused.
fn decides_trust(ask: &Ask) -> bool {
    match ask {
        Ask::Ssh(p) => matches!(p.kind, PromptKind::HostKey { .. }),
        Ask::ConfirmRelease { .. } | Ask::ConfirmProxyRelease { .. } => true,
        Ask::SystemPassword { .. } => false,
    }
}

/// The hop a card asks for (None: cards that never offer "Remember").
fn card_hop(card: &Card) -> Option<&HopLabel> {
    match &card.ask {
        Ask::Ssh(p) => Some(&p.hop),
        Ask::SystemPassword { hop } => Some(hop),
        Ask::ConfirmRelease { .. } | Ask::ConfirmProxyRelease { .. } => None,
    }
}

/// The user's "Remember this password" choice per hop, for one connection attempt (BUG-020). The first card of a
/// hop starts unticked (VAULT_R1 §5: never ticked by default, PROD included). When the server refuses the password
/// and the card comes again for the same hop, it starts as the user left it: in RC1 it came back unticked, so after
/// a typo the right password was never remembered although the user had ticked the box. A refused password is
/// still never stored (the broker wipes it); only the tick is carried.
#[derive(Default)]
struct RememberChoices(Vec<((String, u16, String), bool)>);

impl RememberChoices {
    fn key(hop: &HopLabel) -> (String, u16, String) {
        (hop.host.clone(), hop.port, hop.user.clone())
    }

    /// How a card for `hop` starts.
    fn start(&self, hop: Option<&HopLabel>) -> bool {
        self.recorded(hop)
            .unwrap_or(myxterm_vault::remember::DEFAULT_TICKED)
    }

    /// How an "Update the saved password" card for `hop` starts: as the user left it, else `ticked` (the broker's
    /// default: ticked, except on PROD).
    fn start_update(&self, hop: Option<&HopLabel>, ticked: bool) -> bool {
        self.recorded(hop).unwrap_or(ticked)
    }

    fn recorded(&self, hop: Option<&HopLabel>) -> Option<bool> {
        hop.and_then(|h| {
            let k = Self::key(h);
            self.0.iter().find(|(key, _)| *key == k).map(|(_, on)| *on)
        })
    }

    /// The user left a card for `hop` with the box `on`.
    fn record(&mut self, hop: Option<&HopLabel>, on: bool) {
        let Some(h) = hop else { return };
        let k = Self::key(h);
        match self.0.iter_mut().find(|(key, _)| *key == k) {
            Some(e) => e.1 = on,
            None => self.0.push((k, on)),
        }
    }
}

pub struct AuthPane {
    prod: bool,
    /// System OpenSSH (askpass): the terminal stays usable (ssh asks its other questions there); input is held only
    /// while a card is up.
    pty: bool,
    step: Option<(HopLabel, Step)>,
    banner: Option<Unverified>,
    active: Option<Active>,
    /// "Remember this password" as the user left it, per hop, for this connection attempt.
    choices: RememberChoices,
    queue: VecDeque<Card>,
    connected: Option<Connected>,
    failure: Option<Failure>,
    /// System OpenSSH: OpenSSH confirmed the sign-in ([`Request::SignedIn`]).
    signed_in: bool,
    /// A card was shown in this connection attempt (BUG-083: keys typed before the shell opened are then never sent).
    card_seen: bool,
    /// The last sign-in activity: the pane opened, a card was shown or answered (bulk connect, RC2 S12.07).
    last_activity: std::time::Instant,
    /// Card root: takes focus for cards without fields.
    focus: FocusHandle,
    /// The "Remember this password" checkbox (a Tab stop after the fields).
    remember_focus: FocusHandle,
    /// The card's buttons, in order, as Tab stops after the fields and the checkbox (RC1 S7.04: Tab never reached
    /// them). Enter or Space on a focused button presses that button and nothing else.
    button_focus: [FocusHandle; 3],
    /// Where focus goes back after a card is answered.
    terminal_focus: FocusHandle,
    _task: Task<()>,
}

impl EventEmitter<AuthEvent> for AuthPane {}

impl AuthPane {
    pub fn new(
        mut rx: mpsc::Receiver<Request>,
        prod: bool,
        pty: bool,
        terminal_focus: FocusHandle,
        cx: &mut Context<Self>,
    ) -> AuthPane {
        let task = cx.spawn(async move |this, cx| {
            while let Some(first) = rx.recv().await {
                let mut batch = vec![first];
                while let Ok(r) = rx.try_recv() {
                    batch.push(r);
                }
                if this
                    .update(cx, |p, cx| {
                        for r in batch {
                            p.handle(r, cx);
                        }
                        cx.emit(AuthEvent::Changed);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        AuthPane {
            prod,
            pty,
            step: None,
            banner: None,
            active: None,
            choices: RememberChoices::default(),
            queue: VecDeque::new(),
            connected: None,
            failure: None,
            signed_in: false,
            card_seen: false,
            last_activity: std::time::Instant::now(),
            focus: cx.focus_handle(),
            remember_focus: cx.focus_handle(),
            button_focus: [cx.focus_handle(), cx.focus_handle(), cx.focus_handle()],
            terminal_focus,
            _task: task,
        }
    }

    fn handle(&mut self, r: Request, cx: &mut Context<Self>) {
        // A card nobody waits for any more (ssh stopped waiting for its password) leaves the pane.
        if self.active.as_ref().is_some_and(|a| !a.card.is_live()) {
            if let Some(a) = self.active.take() {
                for f in &a.fields {
                    drop(f.take(cx));
                }
            }
            self.queue.retain(Card::is_live);
            if let Some(next) = self.queue.pop_front() {
                self.show(next, cx);
            }
        }
        match r {
            Request::Card(card) => {
                if self.active.is_none() {
                    self.show(card, cx);
                } else if self.queue.len() < MAX_QUEUED {
                    self.queue.push_back(card);
                } // else: dropped, which answers Cancel
            }
            Request::Progress { hop, step } => self.step = Some((hop, step)),
            Request::Banner { text, .. } => self.banner = Some(text),
            Request::Note(n) => cx.emit(AuthEvent::Note(n)),
            Request::Connected(c) => {
                self.connected = Some(c);
                self.step = None;
                self.banner = None;
            }
            Request::Failed(f) => {
                self.failure = Some(f);
                self.step = None;
            }
            Request::SignedIn => self.signed_in = true,
            Request::Remembered {
                session,
                credential,
                label,
                ..
            } => cx.emit(AuthEvent::Remembered {
                session,
                credential,
                label,
            }),
        }
    }

    fn show(&mut self, card: Card, cx: &mut Context<Self>) {
        let mut fields = Vec::new();
        match &card.ask {
            Ask::Ssh(p) => match &p.kind {
                PromptKind::Password => {
                    fields.push(Field::Secret(cx.new(|cx| SecureInput::new("密码", cx))))
                }
                PromptKind::KeyPassphrase { .. } => {
                    fields.push(Field::Secret(cx.new(|cx| SecureInput::new("密钥口令", cx))))
                }
                PromptKind::KeyboardInteractive { prompts, .. } => {
                    for q in prompts {
                        fields.push(if q.echo {
                            Field::Plain(cx.new(|cx| TextInput::new("", "", cx).mono()))
                        } else {
                            Field::Secret(cx.new(|cx| SecureInput::new("", cx)))
                        });
                    }
                }
                PromptKind::HostKey { .. } => {}
            },
            Ask::SystemPassword { .. } => {
                fields.push(Field::Secret(cx.new(|cx| SecureInput::new("密码", cx))))
            }
            Ask::ConfirmRelease { .. } | Ask::ConfirmProxyRelease { .. } => {}
        }
        let remember = self.choices.start(card_hop(&card));
        let (remember, shared) = match &card.remember {
            RememberOffer::Update {
                credential, ticked, ..
            } => (
                self.choices.start_update(card_hop(&card), *ticked),
                crate::vault_io::sessions_using(credential),
            ),
            _ => (remember, 0),
        };
        self.last_activity = std::time::Instant::now();
        self.card_seen = true;
        self.active = Some(Active {
            card,
            fields,
            remember,
            shared,
            guard: KeyGuard::new(cx.background_executor().now()),
        });
    }

    /// The terminal under this pane dropped typed input (built-in engine before the shell is open, or a card is up).
    /// While a card is up that is type-ahead: it counts as typing for the card's guard, and the card says so.
    pub fn typing_held_back(&mut self, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        if let Some(a) = self.active.as_mut() {
            let was = a.guard.paused;
            a.guard.typed_elsewhere(now);
            if !was {
                cx.notify();
            }
        }
    }

    /// Whether a click on a card button may act ([`KeyGuard::click`]). Every button handler asks first.
    fn click_allowed(&mut self, ev: &ClickEvent, cx: &mut Context<Self>) -> bool {
        let now = cx.background_executor().now();
        let keyboard = matches!(ev, ClickEvent::Keyboard(_));
        self.active
            .as_mut()
            .is_some_and(|a| a.guard.click(now, keyboard))
    }

    /// Capture phase, before any control of the card sees the key: what type-ahead may not do (BUG-066).
    fn guard_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        if k.modifiers.platform || k.modifiers.control {
            return; // app chords: no card acts on one
        }
        let now = cx.background_executor().now();
        let at = self.key_at(window, cx);
        let Some(a) = self.active.as_mut() else {
            return;
        };
        let trust = decides_trust(&a.card.ask);
        let was = a.guard.paused;
        if !a.guard.key(now, &k.key, ev.is_held, trust, at) {
            window.prevent_default();
            cx.stop_propagation();
        }
        if a.guard.paused != was {
            cx.notify();
        }
    }

    /// Where focus is on the visible card.
    fn key_at(&self, window: &Window, cx: &App) -> KeyAt {
        let Some(a) = &self.active else {
            return KeyAt::Card;
        };
        if a.fields.iter().any(|f| f.focus(cx).is_focused(window)) {
            KeyAt::Field
        } else if self.remember_focus.is_focused(window)
            || self.button_focus.iter().any(|h| h.is_focused(window))
        {
            KeyAt::Control
        } else {
            KeyAt::Card
        }
    }

    /// Whether the visible card shows the "Remember this password" (or "Update the saved password") checkbox.
    fn remember_offered(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.card.remember.has_checkbox())
    }

    fn toggle_remember(&mut self, cx: &mut Context<Self>) {
        if let Some(a) = self.active.as_mut()
            && a.card.remember.has_checkbox()
        {
            a.remember = !a.remember;
            cx.notify();
        }
    }

    /// The Tab stops of the visible card: its fields, then the checkbox, then its buttons.
    fn tab_stops(&self, cx: &App) -> Vec<FocusHandle> {
        let Some(a) = &self.active else {
            return Vec::new();
        };
        let mut v: Vec<FocusHandle> = a.fields.iter().map(|f| f.focus(cx)).collect();
        if self.remember_offered() {
            v.push(self.remember_focus.clone());
        }
        v.extend(
            self.button_focus
                .iter()
                .take(button_count(&a.card.ask))
                .cloned(),
        );
        v
    }

    /// True while a card waits for the user (tab badge).
    pub fn needs_attention(&self) -> bool {
        self.active.is_some()
    }

    /// Typing goes to the remote shell only once it is open. Before that, keys typed into the terminal wait in the
    /// terminal view and are sent once the shell is open, unless a card came up meanwhile ([`Self::type_ahead`]): a
    /// password typed too early, or anything typed around a card, never reaches the shell.
    pub fn blocks_input(&self) -> bool {
        if self.pty {
            // ssh waits for the card's answer: anything typed now would reach the remote shell later.
            return self.active.is_some();
        }
        self.connected.is_none()
    }

    pub fn connected(&self) -> Option<&Connected> {
        self.connected.as_ref()
    }

    /// What becomes of keys typed into the terminal while [`Self::blocks_input`] (BUG-083). Only the built-in
    /// engine holds them: they are sent once the shell is open, after the host key was verified and the sign-in
    /// completed, and only if no card came up in this attempt (keys typed around a card may be a password, or meant
    /// for the card). System OpenSSH reads the terminal itself (its own questions are asked there).
    pub fn type_ahead(&self) -> TypeAheadFate {
        if self.pty || self.card_seen || self.active.is_some() || self.failure.is_some() {
            TypeAheadFate::Drop
        } else if self.connected.is_some() {
            TypeAheadFate::Send
        } else {
            TypeAheadFate::Hold
        }
    }

    /// How far this pane's sign-in got, for the bulk-connect queue (RC2 S12.07).
    pub fn sign_in_facts(&self) -> crate::cold::AuthFacts {
        crate::cold::AuthFacts {
            card: self.active.is_some(),
            failed: self.failure.is_some(),
            signed_in: self.connected.is_some() || self.signed_in,
            system: self.pty,
            quiet: self.last_activity.elapsed(),
        }
    }

    /// Where focus should be while this pane's terminal has it: the card's first field, or the card itself.
    pub fn focus_target(&self, cx: &App) -> Option<FocusHandle> {
        if let Some(a) = &self.active {
            return Some(
                a.fields
                    .first()
                    .map(|f| f.focus(cx))
                    .unwrap_or_else(|| self.focus.clone()),
            );
        }
        matches!(self.failure, Some(Failure::HostKey { .. })).then(|| self.focus.clone())
    }

    fn finish(&mut self, reply: Reply, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if let Some(a) = self.active.take() {
            a.card.answer(reply);
            self.last_activity = std::time::Instant::now();
        }
        if let Some(next) = self.queue.pop_front() {
            self.show(next, cx);
        }
        if let Some(w) = window {
            w.focus(&self.terminal_focus, cx);
        }
        cx.emit(AuthEvent::Changed);
        cx.notify();
    }

    fn submit(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let remember = self.remember_offered() && self.active.as_ref().is_some_and(|a| a.remember);
        if self.remember_offered()
            && let Some(a) = &self.active
        {
            self.choices.record(card_hop(&a.card), a.remember);
        }
        let Some(a) = &self.active else { return };
        // BUG-088 (PR #174 review F2): an input method still composing in a secret field, or text the field dropped,
        // means it doesn't hold what was typed. Nothing is sent (a partial password is a failed attempt on a real
        // host); the keyboard goes to that field, whose hint says why.
        if let Some(f) = a.fields.iter().find(|f| f.input_problem(cx)) {
            if let Some(window) = window {
                window.focus(&f.focus(cx), cx);
            }
            cx.notify();
            return;
        }
        // The answer, marked "remember" only where the broker offered it (it re-checks).
        let answer = |a: Answer| {
            if remember {
                Reply::AnswerAndRemember(a)
            } else {
                Reply::Answer(a)
            }
        };
        let reply = match &a.card.ask {
            Ask::Ssh(p) => match &p.kind {
                // An encrypted key has no empty passphrase: Enter on an empty field skips the key.
                PromptKind::KeyPassphrase { .. }
                    if a.fields.first().is_some_and(|f| f.is_empty(cx)) =>
                {
                    Reply::Answer(Answer::SkipKey)
                }
                PromptKind::Password => match a.fields.first() {
                    Some(f) => answer(Answer::Secret(f.take(cx))),
                    None => return,
                },
                PromptKind::KeyPassphrase { .. } => match a.fields.first() {
                    Some(f) => Reply::Answer(Answer::Secret(f.take(cx))),
                    None => return,
                },
                PromptKind::KeyboardInteractive { .. } => {
                    let answers = a.fields.iter().map(|f| f.take(cx)).collect();
                    answer(Answer::Responses(answers))
                }
                // A first-use host key has no default button, PROD or not (UI_SPEC §5, BUG-066): only its own
                // buttons answer it.
                PromptKind::HostKey { .. } => return,
            },
            Ask::SystemPassword { .. } => match a.fields.first() {
                Some(f) => answer(Answer::Secret(f.take(cx))),
                None => return,
            },
            Ask::ConfirmRelease { .. } | Ask::ConfirmProxyRelease { .. } => Reply::Confirm(true),
        };
        self.finish(reply, window, cx);
    }

    fn cancel(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let Some(a) = &self.active else { return };
        let reply = match &a.card.ask {
            Ask::ConfirmRelease { .. } | Ask::ConfirmProxyRelease { .. } => Reply::Confirm(false),
            Ask::Ssh(_) | Ask::SystemPassword { .. } => {
                for f in &a.fields {
                    drop(f.take(cx)); // wipe whatever was typed
                }
                Reply::Answer(Answer::Cancel)
            }
        };
        self.finish(reply, window, cx);
    }

    fn key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        if k.modifiers.platform || k.modifiers.control {
            return;
        }
        if matches!(self.failure, Some(Failure::HostKey { .. })) && self.active.is_none() {
            if matches!(k.key.as_str(), "enter" | "escape") {
                cx.emit(AuthEvent::CloseRequested);
                cx.stop_propagation();
            }
            return;
        }
        let Some(a) = &self.active else { return };
        // Keys reach this only past the card's guard ([`Self::guard_key`]). No card has a single-key shortcut
        // (BUG-066: the S and O typed for the terminal trusted a host key), and a trust card has no default button.
        let trust = decides_trust(&a.card.ask);
        let on_button = self.button_focus.iter().any(|h| h.is_focused(window));
        match k.key.as_str() {
            // A focused button gets Enter and Space as its own click (on key up): nothing else may act on them.
            "enter" | "space" if on_button => return,
            "enter" if trust => {}
            "enter" => self.submit(Some(window), cx),
            "escape" => self.cancel(Some(window), cx),
            "tab" if !self.tab_stops(cx).is_empty() => {
                let stops = self.tab_stops(cx);
                let focused = stops.iter().position(|h| h.is_focused(window));
                let n = stops.len();
                let next = match (focused, k.modifiers.shift) {
                    (Some(i), false) => (i + 1) % n,
                    (Some(i), true) => (i + n - 1) % n,
                    // Into a trust card, the keyboard lands on its safe button (Cancel, "Type it instead") first.
                    (None, _) if trust => n - 1,
                    (None, _) => 0,
                };
                window.focus(&stops[next], cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Rendering.

/// "target root@db:22" / "jump 1/2 ops@bastion:22": the hop a card is for, always shown.
fn hop_plate(hop: &HopLabel) -> gpui::Div {
    let (tag, col) = if hop.is_target() {
        ("TARGET".to_string(), color::ACCENT)
    } else {
        (
            format!("跳板 {}/{}", hop.index + 1, hop.count - 1),
            color::WARN,
        )
    };
    let addr = if hop.port == 22 {
        format!("{}@{}", hop.user, hop.host)
    } else {
        format!("{}@{}:{}", hop.user, hop.host, hop.port)
    };
    div()
        .flex()
        .items_center()
        .gap_1()
        .min_w_0()
        .child(
            div()
                .px_1()
                .flex_none()
                .bg(c(col))
                .text_color(c(color::ON_FILL))
                .font_weight(FontWeight::BOLD)
                .text_size(px(size::TAG))
                .child(tag),
        )
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .font_family(theme::MONO_FONT)
                .text_color(c(color::TEXT))
                .child(addr),
        )
}

fn step_text(hop: &HopLabel, step: &Step) -> String {
    let who = if hop.is_target() {
        format!("{}@{}", hop.user, hop.host)
    } else {
        format!(
            "跳板主机 {}@{}（{}/{}）",
            hop.user,
            hop.host,
            hop.index + 1,
            hop.count - 1
        )
    };
    match step {
        Step::Connecting => format!("正在连接到 {who}…"),
        Step::KeyExchange => format!("正在验证 {who} 的主机密钥…"),
        Step::Authenticating => format!("正在登录 {who}…"),
        Step::AgentSigning { fingerprint } => {
            format!("等待 SSH 代理使用 {fingerprint} 签名，如有提示请触摸密钥或确认…")
        }
        Step::Authenticated => format!("已登录 {who}。"),
        Step::OpeningShell => "正在打开 Shell…".into(),
    }
}

/// Label + monospace value, e.g. the fingerprint rows.
fn kv(label: &'static str, value: String, col: u32) -> gpui::Div {
    div()
        .flex()
        .gap_2()
        .child(
            div()
                .w(px(92.0))
                .flex_none()
                .text_color(c(color::TEXT_TERTIARY))
                .child(label),
        )
        .child(
            div()
                .min_w_0()
                .font_family(theme::MONO_FONT)
                .text_color(c(col))
                .child(value),
        )
}

/// Server-chosen text in a framed box under a fixed label, so it can't pass for MyXterm's own words.
fn unverified_box(lines: Vec<String>) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .p_2()
        .rounded(px(size::R_SM))
        .border_1()
        .border_color(c(color::SEPARATOR_STRONG))
        .bg(c(color::SURFACE))
        .child(
            div()
                .text_size(px(size::TAG))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(c(color::TEXT_TERTIARY))
                .child("来自服务器 · 尚未验证"),
        )
        .children(lines.into_iter().filter(|l| !l.is_empty()).map(|l| {
            div()
                .font_family(theme::MONO_FONT)
                .text_color(c(color::TEXT_SECONDARY))
                .child(l)
        }))
}

fn frame(prod: bool) -> gpui::Div {
    div()
        .w_full()
        .max_w(px(540.0))
        .p_3()
        .bg(c(color::RAISED))
        .border_1()
        .border_color(c(if prod {
            color::PROD_TEXT
        } else {
            color::SEPARATOR_STRONG
        }))
        .rounded(px(6.0))
        .shadow(theme::elevation(2))
        .flex()
        .flex_col()
        .gap_2()
        .text_size(px(size::UI_TEXT))
        .text_color(c(color::TEXT))
}

fn header(icon_name: &'static str, title: String, hop: Option<&HopLabel>, prod: bool) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(icon(icon_name, 14.0, color::TEXT_SECONDARY))
        .child(
            div()
                .flex_none()
                .font_weight(FontWeight::SEMIBOLD)
                .child(title),
        )
        .child(div().flex_1())
        .when(prod, |d| d.child(crate::workspace::env_plate("prod", true)))
        .when_some(hop, |d, h| d.child(hop_plate(h)))
}

fn hint(text: String) -> gpui::Div {
    div()
        .text_size(px(size::CAPTION))
        .text_color(c(color::TEXT_TERTIARY))
        .child(text)
}

/// How many buttons a card shows (see [`AuthPane::buttons`]).
fn button_count(ask: &Ask) -> usize {
    match ask {
        Ask::Ssh(p) => match &p.kind {
            PromptKind::HostKey { .. } | PromptKind::KeyPassphrase { .. } => 3,
            _ => 2,
        },
        Ask::SystemPassword { .. }
        | Ask::ConfirmRelease { .. }
        | Ask::ConfirmProxyRelease { .. } => 2,
    }
}

impl AuthPane {
    /// A card button's click handler: acts only if [`Self::click_allowed`] (no click in the card's first moment, no
    /// keyboard click whose key-down the guard held back).
    fn press(
        cx: &mut Context<Self>,
        f: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        cx.listener(move |p, ev: &ClickEvent, w, cx| {
            if p.click_allowed(ev, cx) {
                f(p, w, cx)
            }
        })
    }

    fn buttons(&self, cx: &mut Context<Self>) -> gpui::Div {
        let row = div().flex().justify_end().gap_2().pt_1();
        let Some(a) = &self.active else { return row };
        // Each button is a Tab stop with its own focus handle, in the order drawn.
        let next = std::cell::Cell::new(0usize);
        let focus = &self.button_focus;
        let btn =
            |id: &'static str, icon_name: &'static str, label: &'static str, primary: bool| {
                let i = next.get();
                next.set(i + 1);
                Workspace::button(id, icon_name, label, primary)
                    .h(px(26.0))
                    .track_focus(&focus[i.min(focus.len() - 1)])
                    .debug_selector(move || id.to_string())
            };
        match &a.card.ask {
            Ask::Ssh(p) => match &p.kind {
                // No shortcut letters and no primary (default-looking) button: BUG-066, UI_SPEC §5.
                PromptKind::HostKey { .. } => row
                    .child(
                        btn("hk-save", "check", "信任并保存", false)
                            .on_click(Self::press(cx, |p, w, cx| {
                                p.finish(Reply::TrustAndSave, Some(w), cx)
                            })),
                    )
                    .child(
                        btn("hk-once", "check", "仅信任一次", false)
                            .on_click(Self::press(cx, |p, w, cx| {
                                p.finish(Reply::Answer(Answer::AcceptHostKey), Some(w), cx)
                            })),
                    )
                    .child(
                        btn("hk-cancel", "close", "取消", false)
                            .on_click(Self::press(cx, |p, w, cx| p.cancel(Some(w), cx))),
                    ),
                PromptKind::KeyPassphrase { .. } => row
                    .child(
                        btn("pp-ok", "key", "解锁密钥", true)
                            .on_click(Self::press(cx, |p, w, cx| p.submit(Some(w), cx))),
                    )
                    .child(
                        btn("pp-skip", "chevron-right", "跳过此密钥", false)
                            .on_click(Self::press(cx, |p, w, cx| {
                                p.finish(Reply::Answer(Answer::SkipKey), Some(w), cx)
                            })),
                    )
                    .child(
                        btn("pp-cancel", "close", "取消", false)
                            .on_click(Self::press(cx, |p, w, cx| p.cancel(Some(w), cx))),
                    ),
                _ => row
                    .child(
                        btn("pw-ok", "lock", "登录", true)
                            .on_click(Self::press(cx, |p, w, cx| p.submit(Some(w), cx))),
                    )
                    .child(
                        btn("pw-cancel", "close", "取消", false)
                            .on_click(Self::press(cx, |p, w, cx| p.cancel(Some(w), cx))),
                    ),
            },
            Ask::SystemPassword { .. } => row
                .child(
                    btn("pw-ok", "lock", "登录", true)
                        .on_click(Self::press(cx, |p, w, cx| p.submit(Some(w), cx))),
                )
                .child(
                    btn("pw-terminal", "terminal", "在终端中输入", false)
                        .on_click(Self::press(cx, |p, w, cx| p.cancel(Some(w), cx))),
                ),
            Ask::ConfirmRelease { .. } => row
                .child(
                    btn("cr-send", "key", "发送已保存的密码", true)
                        .on_click(Self::press(cx, |p, w, cx| p.submit(Some(w), cx))),
                )
                .child(
                    btn("cr-type", "close", "改为手动输入", false)
                        .on_click(Self::press(cx, |p, w, cx| p.cancel(Some(w), cx))),
                ),
            Ask::ConfirmProxyRelease { .. } => row
                .child(
                    btn("cpr-send", "key", "发送给代理", true)
                        .on_click(Self::press(cx, |p, w, cx| p.submit(Some(w), cx))),
                )
                .child(
                    btn("cpr-cancel", "close", "取消", false)
                        .on_click(Self::press(cx, |p, w, cx| p.cancel(Some(w), cx))),
                ),
        }
    }

    fn card_view(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let a = self.active.as_ref()?;
        let prod = self.prod;
        let note = a.card.note.clone();
        let mut fields = a.fields.iter();
        let field_el = |fields: &mut std::slice::Iter<'_, Field>| -> Option<gpui::AnyElement> {
            fields.next().map(|f| match f {
                Field::Secret(e) => e.clone().into_any_element(),
                Field::Plain(e) => div()
                    .h(px(28.0))
                    .px_2()
                    .flex()
                    .items_center()
                    .rounded(px(size::R_MD))
                    .border_1()
                    .border_color(c(color::CONTROL_BORDER))
                    .bg(c(color::APP))
                    .child(e.clone())
                    .into_any_element(),
            })
        };
        let body = match &a.card.ask {
            Ask::Ssh(p) => match &p.kind {
                PromptKind::HostKey {
                    algorithm,
                    fingerprint,
                } => frame(prod)
                    .child(header("server", "新的主机密钥".into(), Some(&p.hop), prod))
                    .child(div().text_color(c(color::TEXT_SECONDARY)).child(format!(
                        "First connection to {}:{} from this computer: its identity can't be checked yet. Compare the fingerprint with one from the host's owner before trusting it.",
                        p.hop.host, p.hop.port
                    )))
                    .child(kv("密钥类型", algorithm.clone(), color::TEXT))
                    .child(kv("指纹", fingerprint.clone(), color::TEXT))
                    .child(self.buttons(cx))
                    .child(hint(format!(
                        "{}No default: click a button, or Tab to one and press Enter. Trust and save adds the key to known_hosts; Trust once is for this connection only · Esc: cancel",
                        if prod { "生产环境。" } else { "" }
                    ))),
                PromptKind::Password => frame(prod)
                    .child(header("lock", "密码".into(), Some(&p.hop), prod))
                    .child(div().text_color(c(color::TEXT_SECONDARY)).child(format!(
                        "{}@{}{} 的密码。",
                        p.hop.user,
                        p.hop.host,
                        if p.hop.is_target() { "" } else { " （跳板主机，并非目标主机）" }
                    )))
                    .when_some(note, |d, n| d.child(note_line(&n)))
                    .when_some(field_el(&mut fields), |d, f| d.child(f))
                    .children(self.remember_row(cx))
                    .child(self.buttons(cx))
                    .child(hint(if self.remember_offered() {
                        "Enter：登录 · Tab：选择复选框，空格勾选 · Esc：取消此连接".into()
                    } else {
                        "Enter：登录 · Esc：取消此连接".into()
                    })),
                PromptKind::KeyPassphrase { path, fingerprint } => frame(prod)
                    .child(header("key", "私钥口令".into(), Some(&p.hop), prod))
                    .child(div().text_color(c(color::TEXT_SECONDARY)).child(format!(
                        "解锁 {}{} 以登录，私钥口令仅在本机使用。",
                        path.display(),
                        fingerprint
                            .as_ref()
                            .map(|f| format!(" ({f})"))
                            .unwrap_or_default()
                    )))
                    .when_some(note, |d, n| d.child(note_line(&n)))
                    .when_some(field_el(&mut fields), |d, f| d.child(f))
                    .child(self.buttons(cx))
                    .child(hint(
                        "Enter：解锁（输入为空时跳过此密钥）· Esc：取消".into(),
                    )),
                PromptKind::KeyboardInteractive {
                    name,
                    instructions,
                    prompts,
                } => {
                    let mut d = frame(prod)
                        .child(header("lock", "登录验证问题".into(), Some(&p.hop), prod))
                        .child(div().text_color(c(color::TEXT_SECONDARY)).child(format!(
                            "服务器提出 {} 个验证问题（交互式认证）。以下文字由服务器提供，请核对后回答。",
                            prompts.len()
                        )))
                        .when_some(note, |d, n| d.child(note_line(&n)))
                        .child(unverified_box(vec![
                            name.as_str().to_string(),
                            instructions.as_str().to_string(),
                        ]));
                    for q in prompts {
                        d = d.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .flex()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_size(px(size::TAG))
                                                .text_color(c(color::TEXT_TERTIARY))
                                                .child("SERVER:"),
                                        )
                                        .child(
                                            div()
                                                .font_family(theme::MONO_FONT)
                                                .text_color(c(color::TEXT_SECONDARY))
                                                .child(q.text.as_str().to_string()),
                                        )
                                        .when(q.echo, |d| {
                                            d.child(
                                                div()
                                                    .text_size(px(size::TAG))
                                                    .text_color(c(color::WARN))
                                                    .child("输入时显示内容（由服务器决定）"),
                                            )
                                        }),
                                )
                                .when_some(field_el(&mut fields), |d, f| d.child(f)),
                        );
                    }
                    d.children(self.remember_row(cx))
                        .child(self.buttons(cx))
                        .child(hint(
                            "Enter：发送 · Tab：下一个输入框 · Esc：取消此连接".into(),
                        ))
                }
            },
            Ask::SystemPassword { hop } => frame(prod)
                .child(header("lock", "密码".into(), Some(hop), prod))
                .child(div().text_color(c(color::TEXT_SECONDARY)).child(format!(
                    "{}@{} 的密码（由系统 OpenSSH 请求）。",
                    hop.user, hop.host
                )))
                .when_some(note, |d, n| d.child(note_line(&n)))
                .when_some(field_el(&mut fields), |d, f| d.child(f))
                .children(self.remember_row(cx))
                .child(self.buttons(cx))
                .child(hint(if self.remember_offered() {
                    "Enter：登录 · Tab：选择复选框，空格勾选 · Esc：改在终端输入".into()
                } else {
                    "Enter：登录 · Esc：改在终端输入".into()
                })),
            Ask::ConfirmRelease { hop, credential } => frame(prod)
                .child(header("key", "发送已保存的密码？".into(), Some(hop), prod))
                .child(div().text_color(c(color::TEXT_SECONDARY)).child(format!(
                    "\"{credential}\" asks for confirmation before each use. Send it to {}@{}:{}?",
                    hop.user, hop.host, hop.port
                )))
                .when_some(note, |d, n| d.child(note_line(&n)))
                .child(self.buttons(cx))
                .child(hint(
                    "没有默认操作，请点击“发送”或按 Tab 选择后按 Enter · Esc：改为输入密码"
                        .into(),
                )),
            Ask::ConfirmProxyRelease {
                proxy,
                user,
                credential,
            } => frame(prod)
                .child(header("key", "登录代理？".into(), None, prod))
                .child(div().text_color(c(color::TEXT_SECONDARY)).child(format!(
                    "\"{credential}\" asks for confirmation before each use. Send it as {user} to the {proxy} proxy?"
                )))
                .child(
                    div()
                        .text_color(c(color::WARN))
                        .child("代理登录未经加密，通往代理的网络路径上的第三方可能读取登录信息。"),
                )
                .child(self.buttons(cx))
                .child(hint(
                    "没有默认操作，请点击“发送”或按 Tab 选择后按 Enter · Esc：取消此连接"
                        .into(),
                )),
        };
        Some(body.when(a.guard.paused, |d| {
            d.child(note_line(paused_text(&a.card.ask)))
        }))
    }

    fn hard_stop_view(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let Some(Failure::HostKey { hop, stop }) = &self.failure else {
            return None;
        };
        let (title, lead, rows): (&str, String, Vec<gpui::Div>) = match stop {
            HardStop::Changed {
                expected,
                got,
                line,
            } => (
                "主机密钥已改变，拒绝连接",
                "此主机的密钥已改变，可能存在攻击，请与主机管理员核实。".into(),
                vec![
                    kv(
                        "预期密钥",
                        format!("{expected}  （known_hosts 第 {line} 行）"),
                        color::TEXT,
                    ),
                    kv("当前提供的密钥", got.clone(), color::ERROR),
                ],
            ),
            HardStop::Revoked { fingerprint } => (
                "主机密钥已撤销，拒绝连接",
                "known_hosts 将此主机提供的密钥标记为 @revoked，可能存在攻击，请与主机管理员核实。"
                    .into(),
                vec![kv("当前提供的密钥", fingerprint.clone(), color::ERROR)],
            ),
            HardStop::Unverifiable { got, line, reason } => (
                "无法检查主机密钥，拒绝连接",
                format!(
                    "known_hosts line {line} pins this host but can't be read ({reason}), so the presented key can't be compared with it. Verify with the host owner."
                ),
                vec![kv("当前提供的密钥", got.clone(), color::ERROR)],
            ),
            HardStop::Unsupported {
                fingerprint,
                reason,
            } => (
                "无法验证主机密钥，拒绝连接",
                format!(
                    "{reason}. The built-in engine can't validate this host's key yet; the system ssh may."
                ),
                vec![kv("当前提供的密钥", fingerprint.clone(), color::ERROR)],
            ),
        };
        Some(
            frame(self.prod)
                .border_color(c(color::ERROR))
                .child(header("status-error", title.into(), Some(hop), self.prod))
                .child(div().text_color(c(color::TEXT)).child(lead))
                .children(rows)
                .child(
                    div()
                        .text_color(c(color::TEXT_SECONDARY))
                        .child("未向此主机发送密码或密钥签名。"),
                )
                .child(
                    div().flex().justify_end().pt_1().child(
                        Workspace::button("hk-disconnect", "disconnected", "断开连接", true)
                            .h(px(26.0))
                            .on_click(
                                cx.listener(|_, _, _, cx| cx.emit(AuthEvent::CloseRequested)),
                            ),
                    ),
                )
                .child(hint("Enter：断开连接并关闭此标签页".into())),
        )
    }

    fn progress_view(&self) -> Option<gpui::Div> {
        if self.active.is_some() || self.connected.is_some() || self.failure.is_some() {
            return None;
        }
        let (hop, step) = self.step.as_ref()?;
        Some(
            div()
                .px_3()
                .py_1()
                .flex()
                .items_center()
                .gap_2()
                .bg(c(color::RAISED))
                .border_1()
                .border_color(c(color::BORDER))
                .rounded(px(6.0))
                .text_size(px(size::UI_SECONDARY))
                .text_color(c(color::TEXT_SECONDARY))
                .child(icon("lock", 12.0, color::TEXT_TERTIARY))
                .child(step_text(hop, step)),
        )
    }

    fn other_failure_view(&self) -> Option<gpui::Div> {
        let Some(Failure::Other { message, category }) = &self.failure else {
            return None;
        };
        if *category == "cancelled" {
            return None;
        }
        Some(
            frame(self.prod)
                .border_color(c(color::WARN))
                .child(header(
                    "status-error",
                    format!("无法连接（{category}）"),
                    None,
                    self.prod,
                ))
                .child(
                    div()
                        .font_family(theme::MONO_FONT)
                        .text_color(c(color::TEXT_SECONDARY))
                        .child(message.clone()),
                )
                .child(hint("Enter：关闭此标签页".into())),
        )
    }

    fn banner_view(&self) -> Option<gpui::Div> {
        if self.connected.is_some() {
            return None;
        }
        let b = self.banner.as_ref()?;
        Some(
            div()
                .w_full()
                .max_w(px(540.0))
                .max_h(px(180.0))
                .overflow_hidden()
                .child(unverified_box(
                    b.as_str().lines().map(str::to_string).collect(),
                )),
        )
    }
}

impl AuthPane {
    /// "Remember this password" under the field: a real checkbox (DES-007 §5.7, as in the session editor and the RDP
    /// card), unticked until the user ticks it; or the reason it isn't offered for this hop.
    fn remember_row(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let a = self.active.as_ref()?;
        let (text, after) = match &a.card.remember {
            RememberOffer::None => return None,
            RememberOffer::Unavailable(why) => return Some(hint(why.clone()).into_any_element()),
            RememberOffer::Offered { label, store } => (
                format!(
                    "Remember this password in the {store} as \u{201c}{label}\u{201d} (stored only after a successful sign-in)"
                ),
                None,
            ),
            // The same credential gets the new secret (no second one); say who else uses it.
            RememberOffer::Update { label, store, .. } => (
                format!(
                    "Update the saved password \u{201c}{label}\u{201d} in the {store} (only after a successful sign-in)"
                ),
                Some(match myxterm_vault::remember::shared_text(a.shared) {
                    Some(n) => format!(
                        "It is {n}: all of them sign in with the new password. If the sign-in fails, nothing is changed."
                    ),
                    None => "登录失败时不会进行任何更改。".to_string(),
                }),
            ),
        };
        {
            {
                let on = a.remember;
                let prod = self.prod;
                Some(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            crate::workspace::focusable(div().id("auth-remember"))
                                .track_focus(&self.remember_focus)
                                .role(Role::CheckBox)
                                .aria_label(text.clone())
                                .aria_toggled(if on { Toggled::True } else { Toggled::False })
                                .flex()
                                .items_center()
                                .gap_2()
                                .min_h(px(24.0))
                                .px_1()
                                .rounded(px(size::R_SM))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, ev: &ClickEvent, _, cx| {
                                    // Enter belongs to the card (it signs in); Space and clicks toggle.
                                    if let ClickEvent::Keyboard(k) = ev
                                        && k.button == KeyboardButton::Enter
                                    {
                                        return;
                                    }
                                    if this.click_allowed(ev, cx) {
                                        this.toggle_remember(cx);
                                    }
                                }))
                                .child(
                                    div()
                                        .size(px(16.0))
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(px(size::R_SM))
                                        .when(!on, |d| {
                                            d.bg(c(color::APP))
                                                .border_1()
                                                .border_color(c(color::CONTROL_BORDER))
                                        })
                                        .when(on, |d| {
                                            d.bg(c(color::ACCENT_FILL)).child(icon(
                                                "check",
                                                12.0,
                                                color::ON_ACCENT,
                                            ))
                                        }),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .text_size(px(size::UI_SECONDARY))
                                        .text_color(c(color::TEXT))
                                        .child(text),
                                ),
                        )
                        .when(on, |d| {
                            d.child(hint(match &after {
                                Some(t) => t.clone(),
                                None if prod => {
                                    "生产环境：密码仅为此主机保存，不会发送给其他主机。".into()
                                }
                                None => {
                                    "仅为此主机保存，不写入会话文件。登录失败时不保存任何内容。"
                                        .into()
                                }
                            }))
                        })
                        .when(!on && after.is_some(), |d| {
                            d.child(hint(
                                "不勾选时，输入的密码仅用于本次登录，已保存的密码保持原样。".into(),
                            ))
                        })
                        .into_any_element(),
                )
            }
        }
    }
}

/// The line a card shows once its guard held a key back (BUG-066).
fn paused_text(ask: &Ask) -> &'static str {
    match ask {
        Ask::Ssh(p) if matches!(p.kind, PromptKind::HostKey { .. }) => {
            "主机密钥尚未确认，输入已暂停，未发送任何键入内容。"
        }
        _ if decides_trust(ask) => "验证问题等待回答，输入已暂停，未发送任何键入内容。",
        _ => "提示卡片出现时已短暂暂停输入，未发送任何键入内容。",
    }
}

fn note_line(n: &str) -> gpui::Div {
    div()
        .flex()
        .gap_1()
        .items_start()
        .text_size(px(size::UI_SECONDARY))
        .text_color(c(color::WARN))
        .child(icon("info", 12.0, color::WARN))
        .child(n.to_string())
}

impl Render for AuthPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let card = self
            .card_view(cx)
            .or_else(|| self.hard_stop_view(cx))
            .or_else(|| self.other_failure_view());
        let progress = self.progress_view();
        let banner = if card.is_some() || progress.is_some() {
            self.banner_view()
        } else {
            None
        };
        div()
            .id("auth-pane")
            .absolute()
            .top(px(10.0))
            .left(px(12.0))
            .right(px(12.0))
            .flex()
            .flex_col()
            .items_center()
            .gap_2()
            .when_some(progress, |d, p| d.child(p))
            .when_some(card, |d, card| {
                d.child(
                    div()
                        .w_full()
                        .flex()
                        .justify_center()
                        .track_focus(&self.focus)
                        .key_context("AuthCard")
                        // Before any field or button of the card: the type-ahead guard (BUG-066).
                        .capture_key_down(cx.listener(Self::guard_key))
                        .on_key_down(cx.listener(Self::key_down))
                        // Clicks on a card never reach the terminal (no selection, no focus change underneath).
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(card),
                )
            })
            .when_some(banner, |d, b| d.child(b))
    }
}

#[cfg(test)]
mod tests {
    /// RC1 S7.04: every button of every card is a Tab stop, and Enter / Space on a focused button are left to that
    /// button (nothing else acts on them). `button_count` must match what `buttons` draws.
    #[test]
    fn every_card_button_is_a_tab_stop_and_enter_on_it_presses_only_it() {
        let src = include_str!("auth_card.rs");
        let code = src.split("#[cfg(test)]\nmod tests").next().unwrap_or(src);
        let buttons = code
            .split("fn buttons(&self")
            .nth(1)
            .and_then(|b| b.split("\n    fn ").next())
            .expect("fn buttons");
        // Host key 3, passphrase 3, password 2, system password 2, confirm release 2, proxy release 2.
        assert_eq!(buttons.matches("btn(\"").count(), 3 + 3 + 2 + 2 + 2 + 2);
        assert!(buttons.contains(".track_focus(&focus["));
        assert!(code.contains("v.extend(\n            self.button_focus"));
        assert!(code.contains("\"enter\" | \"space\" if on_button => return,"));
        // PROD host key: Enter on the card itself trusts nothing (no default button, UI_SPEC §5).
        assert!(code.contains("PromptKind::HostKey { .. } => return,"));
    }

    /// VAULT_R1 §5: the card's checkbox starts unticked (PROD included) and only a password or keyboard-interactive
    /// answer can carry "remember"; a passphrase or host key never does.
    #[test]
    fn remember_starts_unticked_and_only_password_answers_carry_it() {
        const { assert!(!myxterm_vault::remember::DEFAULT_TICKED) };
        let src = include_str!("auth_card.rs");
        let code = src.split("#[cfg(test)]").next().unwrap_or(src);
        assert!(code.contains(".unwrap_or(myxterm_vault::remember::DEFAULT_TICKED)"));
        assert!(code.contains("let remember = self.choices.start(card_hop(&card));"));
        // "Update the saved password" starts as the broker says (ticked except on PROD), or as the user left it.
        assert!(code.contains("self.choices.start_update(card_hop(&card), *ticked)"));
        assert_eq!(
            code.matches("answer(Answer::").count(),
            3,
            "password (built-in and system OpenSSH) + kbd only"
        );
        assert!(code.contains("Some(f) => answer(Answer::Secret(f.take(cx))),"));
        assert!(code.contains("answer(Answer::Responses(answers))"));
        // The checkbox is real: a Tab stop exposed as a checkbox with its state.
        assert!(code.contains(".role(Role::CheckBox)") && code.contains(".aria_toggled("));
    }

    fn hop(host: &str) -> myxterm_ssh::HopLabel {
        myxterm_ssh::HopLabel {
            index: 0,
            count: 1,
            host: host.into(),
            port: 22,
            user: "ops".into(),
        }
    }

    /// BUG-020 (RC1 S6.03): tick Remember, mistype, the card comes again for the same hop: it is still ticked, so
    /// the right password is remembered. A first card, another hop and "no hop" start unticked.
    #[test]
    fn a_card_that_comes_again_after_a_refused_password_keeps_the_tick() {
        let mut c = super::RememberChoices::default();
        let db = hop("db1.lab.example");
        assert!(!c.start(Some(&db)), "never ticked by default");
        c.record(Some(&db), true);
        assert!(c.start(Some(&db)), "the retry card keeps the user's tick");
        assert!(
            !c.start(Some(&hop("jump.lab.example"))),
            "another hop starts unticked"
        );
        assert!(!c.start(None));
        c.record(Some(&db), false);
        assert!(!c.start(Some(&db)), "unticking is kept too");
    }

    use super::{KeyAt, KeyGuard, TYPE_AHEAD_GRACE};
    use std::time::{Duration, Instant};

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// BUG-066: in the card's first half second no key passes, Esc included, on any card.
    #[test]
    fn no_key_passes_in_a_cards_first_half_second() {
        let t0 = Instant::now();
        for trust in [true, false] {
            let mut g = KeyGuard::new(t0);
            for (i, key) in ["s", "o", "enter", "tab", "space", "escape", "a"]
                .into_iter()
                .enumerate()
            {
                let at = t0 + ms(10 * i as u64);
                assert!(!g.key(at, key, false, trust, KeyAt::Control), "{key}");
            }
            assert!(g.paused, "the card says typing was paused");
            assert!(!g.click(t0 + ms(100), true));
            assert!(
                !g.click(t0 + ms(100), false),
                "no click in the first moment"
            );
            assert!(g.click(t0 + TYPE_AHEAD_GRACE, false));
        }
    }

    /// BUG-066: on a trust card no printable key ever passes, however long after it appeared, and Enter on the card
    /// itself (no button focused) is no default either.
    #[test]
    fn a_trust_card_takes_no_letter_and_has_no_default() {
        let t0 = Instant::now();
        let mut g = KeyGuard::new(t0);
        let mut t = t0 + ms(5_000);
        for key in ["s", "o", "y", "1", "enter", "space"] {
            assert!(!g.key(t, key, false, true, KeyAt::Card), "{key}");
            t += ms(2_000);
        }
        assert!(g.key(t, "escape", false, true, KeyAt::Card), "Esc cancels");
    }

    /// BUG-066: the Tab that reaches a trust card's button and the Enter that presses it each need half a second
    /// without typing before them; auto-repeat never presses it; a keyboard click acts once per passed key-down.
    #[test]
    fn a_trust_decision_key_needs_a_pause_in_typing() {
        let t0 = Instant::now();
        let mut g = KeyGuard::new(t0);
        // "ls<Tab><Enter>" typed on, the card up for a while already.
        let t = t0 + ms(3_000);
        assert!(!g.key(t, "l", false, true, KeyAt::Card));
        assert!(!g.key(t + ms(80), "s", false, true, KeyAt::Card));
        assert!(!g.key(t + ms(160), "tab", false, true, KeyAt::Card));
        assert!(!g.key(t + ms(240), "enter", false, true, KeyAt::Control));
        assert!(!g.click(t + ms(300), true));
        // A pause, then Tab: it passes. Enter at once after it does not (typing again), Enter after a pause does.
        let t = t + ms(900);
        assert!(g.key(t, "tab", false, true, KeyAt::Card));
        assert!(!g.key(t + ms(100), "enter", false, true, KeyAt::Control));
        assert!(!g.click(t + ms(150), true));
        let t = t + ms(700);
        assert!(g.key(t, "enter", false, true, KeyAt::Control));
        assert!(g.click(t + ms(50), true), "its click acts");
        assert!(!g.click(t + ms(60), true), "once");
        // Held down: the repeats never press it.
        let t = t + ms(2_000);
        assert!(!g.key(t, "enter", true, true, KeyAt::Control));
        assert!(!g.click(t, true));
    }

    /// BUG-066: keys the terminal dropped under the card count as typing.
    #[test]
    fn typing_dropped_by_the_terminal_counts_for_the_card() {
        let t0 = Instant::now();
        let mut g = KeyGuard::new(t0);
        let t = t0 + ms(2_000);
        g.typed_elsewhere(t);
        assert!(g.paused);
        assert!(!g.key(t + ms(100), "tab", false, true, KeyAt::Card));
    }

    /// A field card is for typing: after its first half second every key reaches its field or buttons as before
    /// (only auto-repeated Enter / Tab / Space / Esc are held back).
    #[test]
    fn a_field_card_types_normally_after_its_first_moment() {
        let t0 = Instant::now();
        let mut g = KeyGuard::new(t0);
        let t = t0 + TYPE_AHEAD_GRACE;
        for (i, key) in ["p", "w", "space", "tab", "enter"].into_iter().enumerate() {
            assert!(
                g.key(t + ms(i as u64), key, false, false, KeyAt::Field),
                "{key}"
            );
        }
        assert!(
            g.key(t + ms(10), "a", true, false, KeyAt::Field),
            "held letter"
        );
        assert!(!g.key(t + ms(20), "enter", true, false, KeyAt::Field));
        assert!(g.key(t + ms(30), "enter", false, false, KeyAt::Control));
        assert!(g.click(t + ms(40), true));
    }

    /// No card has a single-letter shortcut any more (BUG-066: "s" / "o" answered the host-key card).
    #[test]
    fn no_card_has_a_letter_shortcut() {
        let src = include_str!("auth_card.rs");
        let code = src.split("#[cfg(test)]").next().unwrap_or(src);
        let key_down = code
            .split("fn key_down(&mut self")
            .nth(1)
            .and_then(|b| b.split("\n    }\n").next())
            .expect("fn key_down");
        for c in 'a'..='z' {
            assert!(!key_down.contains(&format!("\"{c}\"")), "{c}");
        }
        assert!(!code.contains("Trust and save  S") && !code.contains("Trust once  O"));
    }
}

/// Behavioural tests on GPUI's test platform: a real window, the card as the terminal view shows it, focus moved
/// into it at once (the worst case for type-ahead), simulated keys and clicks, a fake clock (BUG-066).
#[cfg(test)]
mod ui_tests {
    use super::*;
    use gpui::{KeyUpEvent, Keystroke, Modifiers, TestAppContext, VisualTestContext};
    use myxterm_ssh::{HostKey, Prompt};
    use tokio::sync::oneshot;

    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIM8/1OxuVJfoJwfOegTJmVYKog1p11Ojnp0PmCJDhdF";

    /// The terminal view's part: holds the card pane over a focusable terminal.
    struct Term {
        pane: Entity<AuthPane>,
        focus: FocusHandle,
    }

    impl Render for Term {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .relative()
                .size_full()
                .track_focus(&self.focus)
                .child(self.pane.clone())
        }
    }

    fn hop() -> HopLabel {
        HopLabel {
            index: 0,
            count: 1,
            host: "db1.lab.example".into(),
            port: 22,
            user: "ops".into(),
        }
    }

    fn host_key() -> Ask {
        let key = HostKey::from_openssh(KEY).expect("test key");
        Ask::Ssh(Box::new(Prompt {
            hop: hop(),
            kind: PromptKind::HostKey {
                algorithm: key.algorithm(),
                fingerprint: key.fingerprint(),
            },
            attempt: 1,
            host_key: key,
            host_key_status: None,
            host_key_first_use: true,
            after_partial_success: false,
        }))
    }

    fn password() -> Ask {
        let Ask::Ssh(mut p) = host_key() else {
            unreachable!()
        };
        p.kind = PromptKind::Password;
        Ask::Ssh(p)
    }

    /// Opens a window with a pane showing `ask`, focus moved into the card as the terminal view does.
    fn open(
        cx: &mut TestAppContext,
        prod: bool,
        ask: Ask,
    ) -> (
        Entity<AuthPane>,
        oneshot::Receiver<Reply>,
        &mut VisualTestContext,
    ) {
        let (tx, rx) = mpsc::channel(8);
        let (term, cx) = cx.add_window_view(|window, cx| {
            let focus = cx.focus_handle();
            let pane = cx.new(|cx| AuthPane::new(rx, prod, false, focus.clone(), cx));
            window.focus(&focus, cx);
            Term { pane, focus }
        });
        let (card, reply) = Card::for_test(ask, None, RememberOffer::None);
        tx.try_send(Request::Card(card)).expect("queue");
        cx.run_until_parked();
        let pane = term.read_with(cx, |t, _| t.pane.clone());
        cx.update(|window, cx| {
            let target = pane.read(cx).focus_target(cx).expect("a card is up");
            window.focus(&target, cx);
        });
        cx.run_until_parked();
        (pane, reply, cx)
    }

    fn wait(cx: &mut VisualTestContext, ms: u64) {
        cx.executor().advance_clock(Duration::from_millis(ms));
        cx.run_until_parked();
    }

    /// Enter or Space pressed and released (GPUI clicks a focused button on key up).
    fn press(cx: &mut VisualTestContext, key: &'static str) {
        cx.simulate_keystrokes(key);
        cx.simulate_event(KeyUpEvent {
            keystroke: Keystroke::parse(key).expect("key"),
        });
        cx.run_until_parked();
    }

    fn click(cx: &mut VisualTestContext, id: &'static str) {
        // Any input draws a dirty window first: then the button's bounds are known.
        cx.simulate_mouse_move(gpui::point(px(1.0), px(1.0)), None, Modifiers::none());
        let b = cx.debug_bounds(id).expect("button drawn");
        cx.simulate_click(b.center(), Modifiers::none());
        cx.run_until_parked();
    }

    fn unanswered(
        pane: &Entity<AuthPane>,
        reply: &mut oneshot::Receiver<Reply>,
        cx: &mut VisualTestContext,
    ) {
        assert!(
            matches!(reply.try_recv(), Err(oneshot::error::TryRecvError::Empty)),
            "the card was answered"
        );
        assert!(
            pane.read_with(cx, |p, _| p.active.is_some()),
            "card still up"
        );
    }

    fn paused(pane: &Entity<AuthPane>, cx: &mut VisualTestContext) -> bool {
        pane.read_with(cx, |p, _| p.active.as_ref().is_some_and(|a| a.guard.paused))
    }

    fn button_focused(pane: &Entity<AuthPane>, i: usize, cx: &mut VisualTestContext) -> bool {
        let h = pane.read_with(cx, |p, _| p.button_focus[i].clone());
        cx.update(|window, _| h.is_focused(window))
    }

    /// The exact BUG-066 case: a command containing "s" and "o" typed on while the host-key card appears (and long
    /// after it) trusts nothing, on PROD and elsewhere, and the card says typing was paused.
    #[gpui::test]
    fn s_and_o_typed_into_a_new_host_key_card_trust_nothing(cx: &mut TestAppContext) {
        for prod in [false, true] {
            let (pane, mut reply, cx) = open(cx, prod, host_key());
            cx.simulate_keystrokes("s o");
            unanswered(&pane, &mut reply, cx);
            wait(cx, 50);
            cx.simulate_keystrokes("l s space o p t enter");
            unanswered(&pane, &mut reply, cx);
            wait(cx, 2_000);
            cx.simulate_keystrokes("s");
            wait(cx, 2_000);
            cx.simulate_keystrokes("o");
            wait(cx, 2_000);
            press(cx, "enter");
            unanswered(&pane, &mut reply, cx);
            assert!(paused(&pane, cx));
        }
    }

    /// Type-ahead with completion: "ls us<Tab><Tab><Enter>" never reaches a button and presses nothing.
    #[gpui::test]
    fn tab_and_enter_typed_on_press_no_button(cx: &mut TestAppContext) {
        let (pane, mut reply, cx) = open(cx, false, host_key());
        wait(cx, 1_000);
        cx.simulate_keystrokes("l s space u s tab tab");
        press(cx, "enter");
        unanswered(&pane, &mut reply, cx);
        for i in 0..3 {
            assert!(!button_focused(&pane, i, cx), "button {i}");
        }
    }

    /// A click on "Trust and save" trusts and saves, once the card has been up for a moment; a click in its first
    /// moment (it may have appeared under a click aimed at the terminal) does nothing.
    #[gpui::test]
    fn a_click_trusts_but_not_in_the_cards_first_moment(cx: &mut TestAppContext) {
        let (pane, mut reply, cx) = open(cx, false, host_key());
        click(cx, "hk-save");
        unanswered(&pane, &mut reply, cx);
        wait(cx, 600);
        click(cx, "hk-save");
        assert!(matches!(reply.try_recv(), Ok(Reply::TrustAndSave)));
        assert!(pane.read_with(cx, |p, _| p.active.is_none()));
    }

    /// PROD: "Trust once" by click.
    #[gpui::test]
    fn a_click_trusts_once_on_prod(cx: &mut TestAppContext) {
        let (_, mut reply, cx) = open(cx, true, host_key());
        wait(cx, 600);
        click(cx, "hk-once");
        assert!(matches!(
            reply.try_recv(),
            Ok(Reply::Answer(Answer::AcceptHostKey))
        ));
    }

    /// Keyboard users: Tab lands on Cancel first; after a pause, Tab reaches "Trust and save" and Enter after
    /// another pause presses it. Enter at once after the Tab, or held down, does not.
    #[gpui::test]
    fn the_keyboard_can_trust_after_pauses(cx: &mut TestAppContext) {
        let (pane, mut reply, cx) = open(cx, false, host_key());
        wait(cx, 600);
        cx.simulate_keystrokes("tab");
        assert!(button_focused(&pane, 2, cx), "Cancel first");
        wait(cx, 600);
        cx.simulate_keystrokes("tab");
        assert!(button_focused(&pane, 0, cx), "then Trust and save");
        press(cx, "enter");
        unanswered(&pane, &mut reply, cx);
        wait(cx, 600);
        cx.simulate_event(KeyDownEvent {
            keystroke: Keystroke::parse("enter").expect("key"),
            is_held: true,
            prefer_character_input: false,
        });
        cx.simulate_event(KeyUpEvent {
            keystroke: Keystroke::parse("enter").expect("key"),
        });
        cx.run_until_parked();
        unanswered(&pane, &mut reply, cx);
        wait(cx, 600);
        press(cx, "enter");
        assert!(matches!(reply.try_recv(), Ok(Reply::TrustAndSave)));
    }

    /// Typing the terminal dropped under the card counts: right after it, Tab does not reach a button.
    #[gpui::test]
    fn typing_dropped_by_the_terminal_pauses_the_card(cx: &mut TestAppContext) {
        let (pane, mut reply, cx) = open(cx, false, host_key());
        wait(cx, 1_000);
        pane.update(cx, |p, cx| p.typing_held_back(cx));
        assert!(paused(&pane, cx));
        cx.simulate_keystrokes("tab");
        assert!(!button_focused(&pane, 2, cx));
        unanswered(&pane, &mut reply, cx);
    }

    /// "Send stored password?" has no default either: Enter on the card sends nothing; a click sends.
    #[gpui::test]
    fn send_stored_password_needs_its_button(cx: &mut TestAppContext) {
        let ask = Ask::ConfirmRelease {
            hop: hop(),
            credential: "lab ops".into(),
        };
        let (pane, mut reply, cx) = open(cx, false, ask);
        wait(cx, 2_000);
        press(cx, "enter");
        unanswered(&pane, &mut reply, cx);
        wait(cx, 600);
        click(cx, "cr-send");
        assert!(matches!(reply.try_recv(), Ok(Reply::Confirm(true))));
    }

    /// A password card: keys in its first moment reach neither the field nor the shell; after it, typing and Enter
    /// work as before.
    #[gpui::test]
    fn a_password_card_ignores_type_ahead_then_types(cx: &mut TestAppContext) {
        let (pane, mut reply, cx) = open(cx, false, password());
        cx.simulate_keystrokes("l s enter");
        unanswered(&pane, &mut reply, cx);
        let empty = |pane: &Entity<AuthPane>, cx: &mut VisualTestContext| {
            pane.read_with(cx, |p, cx| {
                p.active.as_ref().expect("card").fields[0].is_empty(cx)
            })
        };
        assert!(empty(&pane, cx), "nothing typed into the field");
        assert!(paused(&pane, cx));
        wait(cx, 600);
        cx.simulate_keystrokes("p w enter");
        match reply.try_recv() {
            Ok(Reply::Answer(Answer::Secret(s))) => assert_eq!(s.expose(), "pw"),
            other => panic!("{other:?}"),
        }
    }
}

/// For the terminal view's type-ahead tests (BUG-083). Kept after the test modules: their source checks read the code
/// before the first `#[cfg(test)]`.
#[cfg(test)]
impl AuthPane {
    /// Whether anything was typed into the visible card's fields (`None`: no card).
    pub(crate) fn card_has_text(&self, cx: &App) -> Option<bool> {
        self.active
            .as_ref()
            .map(|a| a.fields.iter().any(|f| !f.is_empty(cx)))
    }
}
