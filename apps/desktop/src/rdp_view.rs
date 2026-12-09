//! RDP in a tab (PROTO-003): the built-in RDP client, the default wherever the RDP engine is installed (Settings >
//! RDP client).
//!
//! The protocol runs in a `myxterm-rdp-engine` helper process per tab (RDP_EMBED_R1 B1); this view supervises it
//! through `myxterm_rdp::Client`, draws its framebuffer and forwards input.
//!
//! - **Cards before pixels** (Q3.10): sign-in, certificate trust, changed certificate, connecting and ended states
//!   are drawn by MyXterm in place of the remote image, never over a live one. Credentials are asked only in the
//!   pre-connect card: typed into a [`SecureInput`] or released from the vault, moved into the helper's request and
//!   wiped here. Nothing is written anywhere else.
//! - **Identity strip** above the desktop, outside the remote's pixels (UI_SPEC §5): environment plate, host,
//!   security (NLA / TLS only), keyboard state, and the band. PROD: Connect needs a second press; closing asks.
//! - **Keyboard** (Q4): *released* until a click in the desktop or Enter; *captured* then: every key goes to the
//!   remote (an app-level keystroke interceptor runs before the keymap) except the release chord
//!   ([`RELEASE_CHORD`]) and the OS's own (⌘Q, ⌘Tab, ⌘H, ⌘M on macOS). Focus loss releases every key. Text keys
//!   are left to the OS text-input system and what it commits is sent as Unicode (the pane is an
//!   [`EntityInputHandler`]), so synthetic typing, IME, dead keys, dictation and the character viewer type the
//!   right characters; key-ups recover a named key's press the platform dropped (`myxterm_rdp::input`).
//! - **Drawing**: the framebuffer is cut into 256 px tiles; only damaged tiles are re-uploaded, at most once per
//!   rendered frame, nothing while the tab is hidden (the helper is told to stop sending and the server to suppress
//!   output). Unpatched GPUI has no sub-rect texture update (B3), so each damaged tile is a new image: allocation and
//!   upload per damaged tile, not zero (P-7 is not met yet).
//! - **Resize**: a settled pane size (debounced) asks the server over Display Control; servers without it are scaled
//!   to fit, aspect kept.

use crate::rdp_files::{Download, Next, Offer, OfferedFile, Sending};
use crate::secure_input::SecureInput;
use crate::text_input::TextInput;
use crate::theme::{self, c, color, size};
use gpui::{
    App, Bounds, ClickEvent, Context, Corners, ElementInputHandler, EntityInputHandler,
    EventEmitter, FocusHandle, Focusable, FontWeight, KeyDownEvent, KeyUpEvent, KeyboardButton,
    Keystroke, ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, RenderImage, Role, ScrollDelta, ScrollEvent, Subscription, Task, Toggled,
    UTF16Selection, Window, canvas, div, point, prelude::*, px, size as gsize,
};
use myxterm_rdp::client::{Flush, Outbox};
use myxterm_rdp::host_security::{HostSecurity, TlsGate};
use myxterm_rdp::input::{Fit, Keyboard, Mods, Wheel, is_text_key};
use myxterm_rdp::proto::{
    ClipboardMode, Command, ConnectRequest, Event, NlaPolicy, RemoteFile, SecretText, Stage,
    clipboard_text_fits,
};
use myxterm_rdp::{Client, Rect, Update};
use myxterm_sessions::{Entry, RDP_PORT};
use myxterm_tlstrust::{CertInfo, CertPin, fingerprint_hex};
use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// Releases a captured keyboard (shown in the strip). Not Ctrl+Alt+key (AltGr, UI_SPEC §6).
pub const RELEASE_CHORD: &str = crate::platform::key("⌘;", "Ctrl+Shift+Space");

const TILE: u16 = 256;
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(300);
/// Desktop size before the pane has been measured.
const DEFAULT_SIZE: (u16, u16) = (1280, 800);

/// Settings > Remote desktop > "Clipboard in RDP tabs" (RDP_CLIPBOARD.md §6). Off: the channel isn't even registered.
static CLIPBOARD_ALLOWED: AtomicBool = AtomicBool::new(true);

/// Applies the clipboard setting to RDP tabs connected from now on.
pub fn set_clipboard_allowed(on: bool) {
    CLIPBOARD_ALLOWED.store(on, Ordering::Relaxed);
}

/// Remote text reaches the local clipboard only this soon after the user's last input in that pane
/// (RDP_CLIPBOARD_R1 Q1): a remote that copies on its own can't swap the clipboard behind the user's back.
const REMOTE_COPY_WINDOW: Duration = Duration::from_secs(3);

/// A second paste press confirming a multi-line paste into a PROD host must come this soon (RDP_CLIPBOARD_R1 B7).
const PROD_CONFIRM_WINDOW: Duration = Duration::from_secs(5);

/// What remote text may do on arrival.
#[derive(Debug, PartialEq, Eq)]
enum RemoteCopy {
    /// Straight to the OS clipboard.
    Write,
    /// Kept in the pane; "Copy remote text" in the strip puts it on the clipboard.
    Hold,
}

fn remote_copy(captured: bool, since_input: Option<Duration>) -> RemoteCopy {
    match since_input {
        Some(d) if captured && d <= REMOTE_COPY_WINDOW => RemoteCopy::Write,
        _ => RemoteCopy::Hold,
    }
}

/// File paths on the OS clipboard (files copied in Finder or Explorer), if any. Copies that came from a remote
/// (the staging folder) don't count: they are never offered back (RDP_CLIPBOARD_R1 B6, for files).
fn clipboard_paths(cx: &mut gpui::App) -> Option<Vec<PathBuf>> {
    cx.read_from_clipboard()?
        .entries()
        .iter()
        .find_map(|e| match e {
            gpui::ClipboardEntry::ExternalPaths(p) => {
                let own: Vec<PathBuf> = p
                    .paths()
                    .iter()
                    .filter(|p| !crate::rdp_files::is_staged(p))
                    .cloned()
                    .collect();
                (!own.is_empty()).then_some(own)
            }
            _ => None,
        })
}

/// How soon after a copy gesture the remote's file list must arrive to come to the clipboard by itself.
const COPY_GESTURE_WINDOW: Duration = Duration::from_secs(2);

/// Copy or cut in the remote (after [`clipboard_chord`]): Ctrl+C, Ctrl+X, Ctrl+Insert.
fn is_copy(key: &str, m: Mods) -> bool {
    m.control && !m.alt && !m.platform && matches!(key, "c" | "x" | "insert")
}

/// A fingerprint of the OS clipboard (text and file paths), to tell whether it changed.
fn clip_fingerprint(cx: &mut gpui::App) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    if let Some(item) = cx.read_from_clipboard() {
        for e in item.entries() {
            match e {
                gpui::ClipboardEntry::String(t) => t.text().hash(&mut h),
                gpui::ClipboardEntry::ExternalPaths(p) => p.paths().hash(&mut h),
                gpui::ClipboardEntry::Image(i) => i.bytes().hash(&mut h),
            }
        }
    }
    h.finish()
}

/// "3.2 GB", "740 MB" for notices.
fn human_size(bytes: u64) -> String {
    const GB: u64 = 1 << 30;
    const MB: u64 = 1 << 20;
    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else {
        format!("{} MB", bytes.div_ceil(MB))
    }
}

/// "Skipped: a (why), b (why)…" for the strip notice.
fn skipped_text(skipped: &[(String, &'static str)]) -> String {
    if skipped.is_empty() {
        return String::new();
    }
    let shown: Vec<String> = skipped
        .iter()
        .take(3)
        .map(|(n, why)| format!("{n} ({why})"))
        .collect();
    let more = skipped.len().saturating_sub(3);
    format!(
        "Skipped: {}{}.",
        shown.join(", "),
        if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        }
    )
}

fn text_hash(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// macOS: ⌘C, ⌘X and ⌘V mean copy, cut and paste in the remote session too, so they go as Ctrl+key (as Microsoft's
/// Mac client does), not as Win+key (Win+V is Windows' clipboard history). Other ⌘ chords are unchanged.
fn clipboard_chord(key: &str, m: Mods, mac: bool) -> Mods {
    if mac && m.platform && !m.control && !m.alt && matches!(key, "c" | "x" | "v") {
        Mods {
            control: true,
            platform: false,
            ..m
        }
    } else {
        m
    }
}

/// Paste in the remote: Ctrl+V (after [`clipboard_chord`]) or Shift+Insert.
fn is_paste(key: &str, m: Mods) -> bool {
    (key == "v" && m.control && !m.alt && !m.platform)
        || (key == "insert" && m.shift && !m.control && !m.alt && !m.platform)
}

fn is_release_chord(k: &Keystroke) -> bool {
    let m = &k.modifiers;
    if cfg!(target_os = "macos") {
        k.key == ";" && m.platform && !m.control && !m.alt
    } else {
        k.key == "space" && m.control && m.shift && !m.alt && !m.platform
    }
}

/// On the sign-in card when an NLA server asked for a password and none was typed (BUG-054).
pub(crate) const NLA_NEEDS_CREDENTIALS: &str = "This server signs in with Network Level Authentication (NLA): type \
     the user name and password, then press Connect. Nothing was sent.";

/// The sign-in card's Tab stops, in screen order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CardStop {
    User,
    /// "Use the saved credential …" (sessions with a credential).
    UseCredential,
    Password,
    /// "Remember this password …".
    Remember,
    Connect,
    SystemClient,
}

/// What the sign-in card shows, as far as Tab is concerned.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CardShape {
    /// The session has a saved credential (its checkbox shows).
    pub credential: bool,
    /// The password field shows (not the saved-credential hint in its place).
    pub password: bool,
    /// "Remember this password" shows.
    pub remember: bool,
    /// Connect shows (never for a tunnelled session).
    pub connect: bool,
}

/// Every control of the card, top to bottom then left to right (BUG-053, BUG-082).
pub(crate) fn card_stops(s: CardShape) -> Vec<CardStop> {
    let mut v = vec![CardStop::User];
    if s.credential {
        v.push(CardStop::UseCredential);
    }
    if s.password {
        v.push(CardStop::Password);
    }
    if s.remember {
        v.push(CardStop::Remember);
    }
    if s.connect {
        v.push(CardStop::Connect);
    }
    v.push(CardStop::SystemClient);
    v
}

/// Tab or Shift+Tab with no other modifier (Ctrl+Tab and Cmd+Tab belong to the app and the OS).
fn plain_tab(m: &gpui::Modifiers) -> bool {
    !m.control && !m.alt && !m.platform
}

/// Where Tab (`back` false) or Shift+Tab goes on the sign-in card from `from` (the focused stop, if any): the next or
/// previous stop, wrapping inside the card. From outside the stops (the pane itself) Tab starts at the first stop and
/// Shift+Tab at the last.
pub(crate) fn card_tab(stops: &[CardStop], from: Option<CardStop>, back: bool) -> Option<CardStop> {
    let at = from.and_then(|f| stops.iter().position(|s| *s == f));
    crate::session_editor::step(stops.len(), at, !back).map(|i| stops[i])
}

/// Chords the OS or the app keeps even while the keyboard is captured.
fn os_reserved(k: &Keystroke) -> bool {
    cfg!(target_os = "macos")
        && k.modifiers.platform
        && matches!(k.key.as_str(), "q" | "tab" | "h" | "m" | "`")
}

fn mods(m: &gpui::Modifiers) -> Mods {
    Mods {
        control: m.control,
        alt: m.alt,
        shift: m.shift,
        platform: m.platform,
    }
}

fn button_index(b: MouseButton) -> Option<u8> {
    Some(match b {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        MouseButton::Navigate(gpui::NavigationDirection::Back) => 3,
        MouseButton::Navigate(gpui::NavigationDirection::Forward) => 4,
    })
}

/// `DOMAIN\user` → (`DOMAIN`, `user`); anything else (`user`, `user@domain`) is the user name as typed.
pub fn split_domain(user: &str) -> (String, String) {
    match user.split_once('\\') {
        Some((d, u)) if !d.is_empty() && !u.is_empty() => (d.to_string(), u.to_string()),
        _ => (String::new(), user.to_string()),
    }
}

/// Whether a session can open in a tab now. A session set to go through an SSH tunnel can't: dialling its host
/// directly could reach a different machine than the one behind the bastion (RDP_EMBED_R1 Q3.12).
pub(crate) fn tab_supported(entry: &Entry) -> Result<(), String> {
    if entry.desktop.tunnel_via.is_some() {
        return Err(format!(
            "“{}”通过 SSH 隧道连接，标签页内的 RDP 暂不支持；已改用系统客户端打开。",
            entry.name
        ));
    }
    Ok(())
}

/// How long a PROD first press stays armed.
pub(crate) const PROD_ARM: std::time::Duration = std::time::Duration::from_secs(10);

/// A PROD connect needs a second press within [`PROD_ARM`] of the first.
pub(crate) fn prod_confirmed(armed: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    armed.is_some_and(|t| now.saturating_duration_since(t) < PROD_ARM)
}

/// Where RDP certificate pins live: next to the sessions file. Not secrets.
fn pins_path() -> Option<std::path::PathBuf> {
    if std::env::var_os("MYXTERM_DEMO").is_some() {
        return None;
    }
    myxterm_sessions::data_dir().map(|d| d.join("cert_pins.txt"))
}

/// The per-host record of NLA / accepted TLS, next to the pins (RDP_TLS_GFX_R1 A-1). None in demo mode.
fn host_security_path() -> Option<std::path::PathBuf> {
    if std::env::var_os("MYXTERM_DEMO").is_some() {
        return None;
    }
    myxterm_sessions::data_dir().map(|d| d.join("rdp_security.txt"))
}

fn host_security() -> Option<HostSecurity> {
    HostSecurity::open(&host_security_path()?).ok()
}

/// The session's "Require NLA" setting as the engine's policy.
pub(crate) fn nla_policy(e: &Entry) -> NlaPolicy {
    match e.desktop.nla {
        myxterm_sessions::RdpNla::Require => NlaPolicy::Require,
        myxterm_sessions::RdpNla::Prefer => NlaPolicy::Prefer,
    }
}

/// The certificate pinned for `host:port` in the pin file at `path`: `Ok(None)` only when the file says nothing is
/// pinned (or doesn't exist yet: first use). A file that can't be read, or a line that may have been this host's pin
/// and can't be read, is an error with the card's text, never "no pin" (BUG-068: that turned every pinned host into
/// "whatever the system trusts" and a changed certificate into a first-use prompt).
pub(crate) fn pin_in(
    path: &std::path::Path,
    host: &str,
    port: u16,
) -> Result<Option<[u8; 32]>, String> {
    use myxterm_tlstrust::pins::{Lookup, PinStore};
    let file = path.display();
    let store = PinStore::open(path).map_err(|e| {
        format!(
            "MyXterm can't read its list of trusted certificates ({file}): {e}. Without it the certificate of \
             {host}:{port} can't be checked, so nothing was sent. Repair the file, or remove it to start over \
             (every server will ask to be trusted again), then press Connect."
        )
    })?;
    match store.lookup(myxterm_rdp::PIN_SCOPE, host, port) {
        Lookup::Pinned(p) => Ok(Some(p.0)),
        Lookup::Unpinned => Ok(None),
        Lookup::Damaged { line } => Err(format!(
            "Line {line} of MyXterm's list of trusted certificates ({file}) can't be read, so MyXterm can't tell \
             which certificate you trusted for {host}:{port}. Nothing was sent. Correct or remove that line, then \
             press Connect."
        )),
    }
}

/// See [`pin_in`]. Demo mode and a machine without a data folder have no pin file: the system's trust only.
fn stored_pin(host: &str, port: u16) -> Result<Option<[u8; 32]>, String> {
    match pins_path() {
        Some(p) => pin_in(&p, host, port),
        None => Ok(None),
    }
}

/// How a user's Disconnect ends the helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hangup {
    /// No helper is running.
    Nothing,
    /// Still connecting: kill the helper and show the ended card now.
    Abandon,
    /// Input was still waiting behind a full queue (a paste being typed): the helper is behind by more than the
    /// app can take back, so it is killed at once instead of being asked.
    Kill,
    /// Ask the helper to say goodbye to the server ([`Client::disconnect`]: the queue is wiped, nothing more is
    /// typed, and the helper is killed if it doesn't take the request or doesn't go).
    Clean,
}

/// BUG-070: Disconnect must never wait behind input. `waiting`: frames in the pane's outbox when the user asked.
pub(crate) fn hangup_for(connected: bool, has_client: bool, waiting: usize) -> Hangup {
    match (has_client, connected) {
        (false, _) => Hangup::Nothing,
        (true, false) => Hangup::Abandon,
        (true, true) if waiting > 0 => Hangup::Kill,
        (true, true) => Hangup::Clean,
    }
}

pub enum RdpEvent {
    /// The user asked for the system client instead (fallback, RDP_EMBED_R1 Q6).
    OpenInSystemClient(Box<Entry>),
    /// "Remember this password" after a successful NLA sign-in: the credential is already in the OS keychain;
    /// the workspace assigns it to the saved session (one write of the sessions file, which never holds a secret).
    AssignCredential {
        session: String,
        credential: String,
        label: String,
    },
}

/// What "Remember this password" does with the typed password it holds, for one update from the helper.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RememberStep {
    /// NLA sign-in succeeded (certificate verified, CredSSP accepted, connection finalized): store it now.
    Store,
    /// The outcome is known and it isn't a successful NLA sign-in: wipe it, store nothing.
    Discard,
    /// Still connecting.
    Wait,
}

pub(crate) fn remember_step(u: &Update) -> RememberStep {
    match u {
        Update::Event(Event::Connected { nla: true, .. }) => RememberStep::Store,
        Update::Event(Event::Connected { nla: false, .. })
        | Update::Event(Event::Failed { .. })
        | Update::Event(Event::Closed { .. })
        | Update::Event(Event::CertUntrusted(_))
        | Update::Event(Event::CertChanged { .. })
        | Update::Exited(_) => RememberStep::Discard,
        Update::Event(_) => RememberStep::Wait,
    }
}

/// The label of a remembered RDP password: "RDP <session>", without doubling a name that already starts with "RDP"
/// (BUG-055, owner, RC5: an unnamed session "RDP 203.0.113.5" saved "RDP RDP 203.0.113.5").
pub(crate) fn credential_label(session_name: &str) -> String {
    let name = session_name.trim();
    let named_rdp = name.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("rdp"))
        && name[3..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());
    if named_rdp {
        name.to_string()
    } else {
        format!("RDP {name}")
    }
}

/// Creates the named credential for a remembered RDP password: label "RDP <session>", the typed user name, the
/// secret in the store's keychain only, scoped to exactly the session's host. Returns (id, label).
pub(crate) fn save_rdp_credential<S: myxterm_vault::SecretStore>(
    store: &mut myxterm_vault::CredentialStore<S>,
    session_name: &str,
    host: &str,
    username: &str,
    password: &str,
) -> Result<(String, String), String> {
    let label: String = credential_label(session_name)
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect();
    let mut cred = myxterm_vault::Credential::new(&label, myxterm_vault::Kind::Password);
    cred.username = (!username.is_empty()).then(|| username.to_string());
    cred.hosts = vec![host.to_string()];
    let secret = myxterm_vault::Secret::from_slice(password.as_bytes());
    let id = store.add(cred, &secret).map_err(|e| e.to_string())?;
    Ok((id, label))
}

/// The pane message after a "Remember this password" write: (text, is an error). Shown in the pane, never a dialog.
pub(crate) fn remember_notice(
    saved: &Result<(String, String), String>,
    connected: bool,
) -> (String, bool) {
    match saved {
        Ok((_, label)) => (
            format!("Saved as credential \u{201c}{label}\u{201d}"),
            false,
        ),
        Err(e) => {
            let reason = e.trim().trim_end_matches('.');
            let reason = if reason.is_empty() {
                "unknown error"
            } else {
                reason
            };
            let tail = if connected {
                "; you're connected anyway"
            } else {
                ""
            };
            (format!("Couldn't save the password: {reason}{tail}"), true)
        }
    }
}

/// A real checkbox (DES-007 §5.7, as in the session editor): a Tab stop with the focus ring, a 16 px box (on =
/// accent fill + check, off = inset + 3:1 border), Space or a click toggles, exposed as a checkbox with its state.
/// Enter is left to the card (it connects).
/// Shown in place of the password field while the saved credential is ticked (owner review 2026-11-30).
pub(crate) const SAVED_PASSWORD_HINT: &str =
    "Saved credential in use \u{2014} click to type a password instead";

fn checkbox(
    id: &'static str,
    focus: &FocusHandle,
    on: bool,
    text: String,
    toggle: impl Fn(&mut RdpView, &mut Context<RdpView>) + 'static,
    cx: &mut Context<RdpView>,
) -> gpui::AnyElement {
    crate::workspace::focusable(div().id(id))
        .track_focus(focus)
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
        .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
            if let ClickEvent::Keyboard(k) = ev
                && k.button == KeyboardButton::Enter
            {
                return;
            }
            toggle(this, cx);
            cx.notify();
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
                    d.bg(c(color::ACCENT_FILL)).child(crate::assets::icon(
                        "check",
                        12.0,
                        color::ON_ACCENT,
                    ))
                }),
        )
        .child(
            // Wraps inside the card (a flex item is as wide as its text unless it may shrink: Segoe UI is wider).
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(size::UI_SECONDARY))
                .text_color(c(color::TEXT))
                .child(text),
        )
        .into_any_element()
}

/// Points saved session `session` at credential `credential`: one update of the sessions file (an id, no secret).
pub(crate) fn assign_credential(
    store: &mut myxterm_sessions::Store,
    session: &str,
    credential: &str,
) -> Result<(), String> {
    let mut e = store
        .get(session)
        .cloned()
        .ok_or_else(|| "此会话已不存在".to_string())?;
    e.credential = Some(credential.to_string());
    store.update(e).map(|_| ()).map_err(|e| e.to_string())
}

/// Where a connection's password comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    /// The card's password field (read only when the helper asks).
    Typed,
    /// The session's named credential, released from the keychain (only when the helper asks, off the UI thread).
    Credential,
}

/// Decides when a connection's password may be read (security review finding on the first slice): only when the
/// helper reports a verified certificate (`Event::NeedPassword`), at most once per connection, and never again
/// after the server rejected the credentials (no automatic retry with the same secret: the user is asked).
///
/// Every gate has its own generation (one per connection attempt) and remembers the helper's nonce, so a slow
/// keychain read that finishes after a cancel or a reconnect is recognised as stale and dropped
/// ([`PasswordGate::is_current`]).
pub(crate) struct PasswordGate {
    source: Source,
    supplied: bool,
    rejected: bool,
    generation: u64,
    nonce: Option<u64>,
}

impl PasswordGate {
    pub(crate) fn new(source: Source) -> PasswordGate {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        PasswordGate {
            source,
            supplied: false,
            rejected: false,
            generation: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            nonce: None,
        }
    }

    pub(crate) fn source(&self) -> Source {
        self.source
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Whether a password read for (`generation`, `nonce`) may still be sent: same connection attempt, the helper's
    /// current request, no rejection since.
    pub(crate) fn is_current(&self, generation: u64, nonce: u64) -> bool {
        self.generation == generation && self.nonce == Some(nonce) && !self.rejected
    }

    /// One helper update: `Some((source, nonce, nla))` exactly when the password may be read now (for NLA, or, after
    /// the TLS consent, for the Client Info PDU).
    pub(crate) fn on(&mut self, u: &Update) -> Option<(Source, u64, bool)> {
        match u {
            Update::Event(Event::NeedPassword { nonce, nla })
                if !self.supplied && !self.rejected =>
            {
                self.supplied = true;
                self.nonce = Some(*nonce);
                Some((self.source, *nonce, *nla))
            }
            Update::Event(Event::Failed {
                kind: myxterm_rdp::FailKind::Authentication,
                ..
            }) => {
                self.rejected = true;
                None
            }
            _ => None,
        }
    }

    /// The server refused this connection's credentials.
    pub(crate) fn rejected(&self) -> bool {
        self.rejected
    }
}

/// The typed password held for "Remember this password" until the sign-in outcome is known (zeroized on drop).
pub(crate) struct PendingRemember {
    pub(crate) username: String,
    pub(crate) password: Zeroizing<String>,
    /// "Update the saved password": the session's own credential (id, label) whose refused secret this replaces in
    /// place. `None`: "Remember" (a new credential).
    pub(crate) update: Option<(String, String)>,
}

/// Stores a held password after a successful NLA sign-in: "Update the saved password" replaces the secret of the same
/// credential (same id, so every session using it gets it; nothing new is created), "Remember" creates the named
/// credential. Returns (id, label).
pub(crate) fn save_held<S: myxterm_vault::SecretStore>(
    store: &mut myxterm_vault::CredentialStore<S>,
    session_name: &str,
    host: &str,
    p: &PendingRemember,
) -> Result<(String, String), String> {
    match &p.update {
        Some((id, _)) => {
            let secret = myxterm_vault::Secret::from_slice(p.password.as_bytes());
            myxterm_vault::remember::replace_password(store, id, &secret)
                .map(|label| (id.clone(), label))
                .map_err(|e| e.to_string())
        }
        None => save_rdp_credential(store, session_name, host, &p.username, &p.password),
    }
}

/// Applies one helper update to a held password: on success `save` gets it (exactly once); on any other outcome it
/// is wiped and nothing is saved; while connecting it stays held.
pub(crate) fn settle<R>(
    pending: &mut Option<PendingRemember>,
    u: &Update,
    save: impl FnOnce(PendingRemember) -> R,
) -> Option<R> {
    match remember_step(u) {
        RememberStep::Wait => None,
        RememberStep::Discard => {
            *pending = None;
            None
        }
        RememberStep::Store => pending.take().map(save),
    }
}

enum Phase {
    /// Before connecting: credentials, Connect, Open in system client.
    Card,
    /// The server selected TLS without NLA and this host isn't accepted for that yet (RDP_TLS_GFX_R1 A-1/A-2): the
    /// helper waits with the verified certificate; nothing secret has been read.
    TlsConsent {
        source: Source,
        nonce: u64,
        /// This host signed in with NLA before (or has a remembered credential): stronger words.
        downgrade: bool,
    },
    Connecting(Stage),
    /// First use: the certificate isn't trusted by the OS. No default button.
    Trust(Box<CertInfo>),
    /// The pinned certificate changed: hard stop.
    Changed {
        pinned: [u8; 32],
        presented: Box<CertInfo>,
    },
    Connected,
    Ended {
        text: String,
        error: bool,
        /// A plain-language line shown above `text` (then collapsed under "Details"), e.g. wrong credentials.
        summary: Option<String>,
    },
}

struct Tile {
    rect: Rect,
    image: Arc<RenderImage>,
}

/// Focus handles of the sign-in card's checkboxes and buttons.
struct CardFocus {
    use_credential: FocusHandle,
    remember: FocusHandle,
    connect: FocusHandle,
    system: FocusHandle,
}

pub struct RdpView {
    entry: Entry,
    /// The endpoint this tab was opened for (the session as it was then).
    endpoint: Endpoint,
    host: String,
    port: u16,
    prod: bool,
    /// PROD: when the first Connect press armed; a second within [`PROD_ARM`] connects (UI_SPEC §5).
    armed: Option<std::time::Instant>,
    /// The session's "Require NLA" setting.
    policy: NlaPolicy,
    /// The session's "legacy bitmap graphics" setting, and a one-time "Reconnect with legacy graphics".
    legacy_graphics: bool,
    legacy_once: bool,
    /// The ended card offers "Reconnect with legacy graphics".
    ended_legacy_offer: bool,
    user: gpui::Entity<TextInput>,
    password: gpui::Entity<SecureInput>,
    /// The session's saved credential (label, its user name), used instead of the typed password when ticked.
    credential: Option<(String, String, Option<String>)>,
    use_credential: bool,
    /// The session is in the sessions file (an imported, unsaved one can't keep a credential).
    saved: bool,
    /// "Remember this password in the keychain" (off by default; typed passwords on NLA sessions only).
    remember: bool,
    /// "Update the saved password": shown instead of Remember while the saved credential is marked refused (the
    /// password was changed on the server). Ticked by default, except on PROD.
    update_saved: bool,
    /// Saved sessions that use the session's credential (said on the card when more than one).
    credential_users: usize,
    pending_remember: Option<PendingRemember>,
    /// When this connection's password may be read (see [`PasswordGate`]).
    gate: PasswordGate,
    /// The user name this connection signs in with (for a remembered credential).
    connect_user: String,
    /// A keychain read running off the UI thread (dropped, so cancelled, with its connection attempt).
    vault_task: Option<Task<()>>,
    /// A "Remember" keychain write (outlives the connection that triggered it).
    save_task: Option<Task<()>>,
    /// The order check for the current connection's helper events (M5).
    sequence: Option<myxterm_rdp::Sequence>,
    phase: Phase,
    card_error: Option<String>,
    /// The sign-in card came back (an NLA server and nothing typed, or Reconnect): the next frame puts the cursor in
    /// the field to type next (the event that brings the card back has no window to focus with).
    focus_field: bool,
    client: Option<Client>,
    nla: bool,
    /// Server handovers followed on this connection (GNOME remote login).
    handovers: u8,
    focus: FocusHandle,
    /// The sign-in card's controls that aren't text fields, as Tab stops (see [`card_stops`]).
    card_focus: CardFocus,
    captured: bool,
    keyboard: Keyboard,
    /// The helper's clipboard channel is up.
    clip_ready: bool,
    /// The local text last advertised (hash): not re-advertised on every focus.
    clip_offered: Option<u64>,
    /// The text this pane last put on the OS clipboard from the remote (hash): never offered back (R1 B6).
    remote_echo: Option<u64>,
    /// When input last went to the remote from this pane.
    last_input: Option<Instant>,
    /// Remote text held because it arrived without recent input (see [`RemoteCopy::Hold`]).
    remote_held: Option<Zeroizing<String>>,
    /// A multi-line paste into a PROD host waiting for its confirming second press: (text hash, asked at).
    prod_paste: Option<(u64, Instant)>,
    /// The session may move files (Text and files): never for PROD hosts (RDP_CLIPBOARD_R1 B7).
    clip_files: bool,
    /// Files the remote copied, not saved: (list id, entries). Nothing downloads until "Save".
    remote_files: Option<(u32, Vec<RemoteFile>)>,
    /// The save in progress, between pieces (it is with a background task while a piece is written).
    download: Option<Download>,
    /// A save is running: (bytes done, bytes total) for the strip.
    saving: Option<(u64, u64)>,
    /// Length of the piece asked for.
    dl_asked: u32,
    /// Cancel asked while a piece was being written.
    dl_cancel: bool,
    /// The save in progress is a copy for the local clipboard (into the staging folder), not a Save into a folder.
    dl_clipboard: bool,
    /// The clipboard as it was when that copy started (fingerprint): the staged files go on it only if it is
    /// unchanged by then (RDP_CLIPBOARD_R2 B3).
    dl_clip_snapshot: Option<u64>,
    /// Files staged for the clipboard but held because the clipboard changed meanwhile.
    staged_ready: Option<Vec<PathBuf>>,
    /// When a copy gesture (Ctrl/⌘+C or X, Ctrl+Insert, a click) last went to the remote: files the remote copies
    /// reach the clipboard only right after one (RDP_CLIPBOARD_R2 B1).
    copy_gesture: Option<Instant>,
    /// Local files on the remote clipboard.
    offer: Option<Offer>,
    offers: u32,
    /// The strip notice is the "files on the remote clipboard" note (cleared when the offer ends).
    offer_notice: Option<String>,
    /// Server file requests being read now.
    serving: usize,
    /// Focus left the pane while the remote was reading the offer: it is withdrawn once that copy ends (finished,
    /// failed or stalled), not in the middle of it (RC1: a large copy cut off by leaving the pane, silently).
    withdraw_after_copy: bool,
    /// Says so when a started copy to the remote gets no request for [`crate::rdp_files::SEND_STALL`]; replaced on
    /// every piece, dropped when the copy ends (only armed while a copy is under way: no idle timer).
    send_watch: Option<Task<()>>,
    /// An input-method composition in progress (pre-edit text; nothing of it is sent until committed).
    marked: Option<String>,
    /// A message for this pane outside the remote's pixels ("Remember" saved / failed), until dismissed or the
    /// next Connect: (text, is an error).
    notice: Option<(String, bool)>,
    /// Input waiting for room in the helper's queue (see [`Self::send`]).
    outbox: Outbox,
    drain: futures::channel::mpsc::UnboundedSender<()>,
    /// The ended card's raw error is expanded ("Details").
    details_open: bool,
    /// The ended card leads with "Open in system client" (the server needs something the tab can't do).
    ended_system_first: bool,
    wheel: Wheel,
    buttons: u8,
    remote: (u16, u16),
    generation: u64,
    tiles: Vec<Tile>,
    retired: Vec<Arc<RenderImage>>,
    bounds: Rc<Cell<Bounds<Pixels>>>,
    requested: (u16, u16),
    resize_task: Option<Task<()>>,
    resize_unavailable: bool,
    visible: bool,
    wake: futures::channel::mpsc::UnboundedSender<()>,
    _wake_task: Task<()>,
    _drain_task: Task<()>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<RdpEvent> for RdpView {}

impl Focusable for RdpView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// What an RDP tab connects to: host (case and IPv6 brackets ignored), port and user name (case ignored). Two
/// saved sessions on one host differ here, so a tab is found again only for its own endpoint, never by host alone
/// (RC1: two sessions on one host with different ports).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
    pub user: String,
}

impl Endpoint {
    pub fn of(entry: &Entry) -> Endpoint {
        Endpoint {
            host: entry
                .host
                .trim()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_ascii_lowercase(),
            port: entry.port.unwrap_or(RDP_PORT),
            user: entry.user.as_deref().unwrap_or("").trim().to_lowercase(),
        }
    }
}

/// The open RDP tab that already shows saved session `id` at `want`, given each tab's (session id, endpoint): the
/// session id and the whole endpoint must match. A tab of another session on the same host, or of this session
/// opened before its host, port or user was edited, is never it.
pub fn find_tab<'a>(
    tabs: impl IntoIterator<Item = (Option<&'a str>, &'a Endpoint)>,
    id: &str,
    want: &Endpoint,
) -> Option<usize> {
    if id.is_empty() {
        return None;
    }
    tabs.into_iter()
        .position(|(session, at)| session == Some(id) && at == want)
}

/// An RDP tab's title: the session name, with `:port` added while another open RDP tab is on the same host at a
/// different port, so the two can be told apart in the tab strip.
pub fn tab_title<'a>(
    name: &str,
    me: &Endpoint,
    others: impl IntoIterator<Item = &'a Endpoint>,
) -> String {
    if others
        .into_iter()
        .any(|o| o.host == me.host && o.port != me.port)
    {
        format!("{name} :{}", me.port)
    } else {
        name.to_string()
    }
}

impl RdpView {
    pub fn new(entry: &Entry, saved: bool, window: &mut Window, cx: &mut Context<Self>) -> RdpView {
        let host = entry.host.trim().to_string();
        let port = entry.port.unwrap_or(RDP_PORT);
        let prod = entry
            .environment
            .as_deref()
            .is_some_and(myxterm_sessions::is_prod_env);
        let credential = crate::ssh_tab::credential_label(entry);
        // Refused earlier in this run (the password was changed on the server): the card asks for the new one.
        let refused = credential
            .as_ref()
            .is_some_and(|c| crate::ssh_tab::is_rejected(&c.0));
        let credential_users = credential
            .as_ref()
            .map_or(0, |c| crate::vault_io::sessions_using(&c.0));
        let user_value = entry
            .user
            .clone()
            .or_else(|| credential.as_ref().and_then(|c| c.2.clone()))
            .unwrap_or_default();
        let user =
            cx.new(|cx| TextInput::new("User name (DOMAIN\\user or user@domain)", &user_value, cx));
        let password = cx.new(|cx| SecureInput::new("密码", cx));
        let focus = cx.focus_handle();
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<()>();
        let wake_task = cx.spawn(async move |this, cx| {
            use futures::StreamExt;
            while rx.next().await.is_some() {
                if this.update(cx, |v, cx| v.pump(cx)).is_err() {
                    break;
                }
            }
        });
        // Drains the input outbox while the helper's queue is full; waits on the channel otherwise (no polling).
        let (drain_tx, mut drain_rx) = futures::channel::mpsc::unbounded::<()>();
        let drain_task = cx.spawn(async move |this, cx| {
            use futures::StreamExt;
            while drain_rx.next().await.is_some() {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(4))
                        .await;
                    match this.update(cx, |v, _| v.flush_outbox()) {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(_) => return,
                    }
                }
                while drain_rx.try_recv().is_ok() {}
            }
        });
        let weak = cx.weak_entity();
        let intercept = cx.intercept_keystrokes(move |ev, window, cx| {
            let took = weak
                .update(cx, |v, cx| v.intercept(&ev.keystroke, window, cx))
                .unwrap_or(false);
            if took {
                cx.stop_propagation();
            }
        });
        let blur = cx.on_blur(&focus, window, |this, _, cx| this.release_keyboard(cx));
        // Opening the tab, switching to it or clicking the pane focuses the view itself; while the sign-in card is
        // up, hand that focus to the field the user types next, so typing never goes nowhere (lab finding).
        let to_field = cx.on_focus(&focus, window, |this, window, cx| {
            this.focus_card_field(window, cx)
        });
        RdpView {
            endpoint: Endpoint::of(entry),
            entry: entry.clone(),
            host,
            port,
            prod,
            armed: None,
            policy: nla_policy(entry),
            legacy_graphics: entry.desktop.legacy_graphics,
            legacy_once: false,
            ended_legacy_offer: false,
            user,
            password,
            use_credential: credential.is_some() && !refused,
            saved,
            remember: false,
            update_saved: refused && myxterm_vault::remember::update_ticked(prod),
            credential_users,
            pending_remember: None,
            gate: PasswordGate::new(Source::Typed),
            connect_user: String::new(),
            vault_task: None,
            save_task: None,
            sequence: None,
            credential,
            phase: Phase::Card,
            card_error: None,
            focus_field: false,
            client: None,
            nla: false,
            handovers: 0,
            focus,
            card_focus: CardFocus {
                use_credential: cx.focus_handle().tab_stop(true),
                remember: cx.focus_handle().tab_stop(true),
                connect: cx.focus_handle().tab_stop(true),
                system: cx.focus_handle().tab_stop(true),
            },
            captured: false,
            keyboard: Keyboard::new(),
            clip_ready: false,
            clip_offered: None,
            remote_echo: None,
            last_input: None,
            remote_held: None,
            prod_paste: None,
            clip_files: false,
            remote_files: None,
            download: None,
            saving: None,
            dl_asked: 0,
            dl_cancel: false,
            dl_clipboard: false,
            dl_clip_snapshot: None,
            staged_ready: None,
            copy_gesture: None,
            offer: None,
            offers: 0,
            offer_notice: None,
            serving: 0,
            withdraw_after_copy: false,
            send_watch: None,
            marked: None,
            notice: None,
            outbox: Outbox::default(),
            drain: drain_tx,
            details_open: false,
            ended_system_first: false,
            wheel: Wheel::default(),
            buttons: 0,
            remote: (0, 0),
            generation: 0,
            tiles: Vec::new(),
            retired: Vec::new(),
            bounds: Rc::new(Cell::new(Bounds::default())),
            requested: (0, 0),
            resize_task: None,
            resize_unavailable: false,
            visible: true,
            wake: tx,
            _wake_task: wake_task,
            _drain_task: drain_task,
            _subs: vec![intercept, blur, to_field],
        }
    }

    pub fn title(&self) -> String {
        self.entry.name.clone()
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// The host this tab connects to (tab menu "Copy host address").
    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn environment(&self) -> Option<String> {
        self.entry.environment.clone()
    }

    pub fn is_prod(&self) -> bool {
        self.prod
    }

    /// The saved session's environment as it is now (BUG-072): the strip, the Connect second press and the PROD
    /// clipboard rules follow a session edited, or a label changed, while the tab is open. An armed Connect is
    /// dropped when the rule changes.
    pub fn set_environment(&mut self, environment: Option<String>, cx: &mut Context<Self>) {
        let prod = myxterm_sessions::is_prod_tag(environment.as_deref());
        if self.prod == prod && self.entry.environment == environment {
            return;
        }
        if self.prod != prod {
            self.armed = None;
        }
        self.prod = prod;
        self.entry.environment = environment;
        cx.notify();
    }

    /// `host:port (RDP)`, for the close sheet.
    pub fn close_label(&self) -> String {
        format!("{} (RDP)", self.address())
    }

    /// A connection is up or being set up (the close guard asks first).
    pub fn is_live(&self) -> bool {
        matches!(self.phase, Phase::Connected | Phase::Connecting(_))
    }

    fn address(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// The tab became visible or hidden. Hidden: the helper stops sending frames (and asks the server to suppress
    /// output), the GPU tiles are released, the keyboard is let go.
    pub fn set_visible(&mut self, v: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.visible == v {
            return;
        }
        self.visible = v;
        if let Some(cl) = &self.client {
            cl.send(&Command::Visible(v));
            if v {
                cl.with_framebuffer(|fb| fb.damage_all());
            }
        }
        if !v {
            self.release_keyboard(cx);
            for t in self.tiles.drain(..) {
                let _ = window.drop_image(t.image);
            }
            for img in self.retired.drain(..) {
                let _ = window.drop_image(img);
            }
        }
        cx.notify();
    }

    /// Input to the helper, in order, never dropped while the helper's queue is full: the rest waits in the
    /// outbox and the drain task retries until it is empty (it runs only while there is a backlog).
    fn send(&mut self, cmds: &[Command]) {
        if cmds.is_empty() {
            return;
        }
        if self.client.is_none() {
            return;
        }
        if !self
            .outbox
            .push_batch(cmds.iter().map(Command::encode).collect())
        {
            self.notice = Some((
                "Input faster than the connection accepts: some keys were not sent.".to_string(),
                true,
            ));
        }
        if self.flush_outbox() {
            let _ = self.drain.unbounded_send(());
        }
    }

    /// Offers the backlog to the helper. True while some of it still waits.
    fn flush_outbox(&mut self) -> bool {
        let Some(cl) = &self.client else {
            self.outbox.clear();
            return false;
        };
        match self.outbox.flush(|f| cl.try_send_frame(f)) {
            Flush::Blocked => true,
            Flush::Empty | Flush::Gone => false,
        }
    }

    fn release_keyboard(&mut self, cx: &mut Context<Self>) {
        // Focus left the pane: a PROD first press doesn't stay armed (UI_SPEC §5).
        self.armed = None;
        // Files offered to the remote don't stay there once you leave the tab, unless it is reading them (R1 B5):
        // then they go when that copy ends.
        let copying =
            self.serving > 0 || self.offer.as_ref().is_some_and(|o| o.sending.in_progress());
        if copying {
            self.withdraw_after_copy = true;
        } else {
            self.withdraw_offer();
        }
        // A composition in progress is abandoned with the keyboard.
        self.marked = None;
        let out = self.keyboard.release_all();
        if matches!(self.phase, Phase::Connected) {
            self.send(&out);
        }
        if self.buttons != 0 {
            self.buttons = 0;
        }
        if self.captured {
            self.captured = false;
            cx.notify();
        }
    }

    /// The keystroke interceptor: returns true when the keystroke went to the remote (the keymap never sees it).
    fn intercept(&mut self, k: &Keystroke, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.captured
            || !matches!(self.phase, Phase::Connected)
            || !self.focus.is_focused(window)
        {
            return false;
        }
        if self.marked.is_some() {
            return false; // An IME composition is in progress: every key belongs to the input method.
        }
        self.keyboard.note_down(&k.key);
        if is_release_chord(k) {
            self.release_keyboard(cx);
            return true;
        }
        if os_reserved(k) {
            return false;
        }
        // Text goes through the OS text-input system: it knows the real characters, GPUI's keystroke may not
        // (macOS reads a synthetic key event's key code 0 as "a"). The committed text arrives in
        // `replace_text_in_range`. No keymap binding matches an unmodified printable key in this pane.
        if is_text_key(&k.key, k.key_char.as_deref(), mods(&k.modifiers)) {
            return false;
        }
        let m = clipboard_chord(&k.key, mods(&k.modifiers), cfg!(target_os = "macos"));
        if is_paste(&k.key, m) && !self.before_paste(cx) {
            return true; // a PROD multi-line paste waits for its confirming second press
        }
        if is_copy(&k.key, m) {
            self.copy_gesture = Some(Instant::now());
        }
        let out = self.keyboard.key_down(&k.key, k.key_char.as_deref(), m);
        self.last_input = Some(Instant::now());
        self.send(&out);
        true
    }

    /// Advertises the local text clipboard to the remote (content only on request: [`Event::NeedText`]).
    /// `explicit`: the user pressed paste in this pane. Never for text this pane copied from the remote (R1 B6), never
    /// implicitly for a PROD host (R1 B7).
    fn offer_clipboard(&mut self, explicit: bool, cx: &mut Context<Self>) {
        if !self.clip_ready || (self.prod && !explicit) {
            return;
        }
        let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) else {
            return;
        };
        let h = text_hash(&text);
        if Some(h) == self.remote_echo || (!explicit && Some(h) == self.clip_offered) {
            return;
        }
        if !clipboard_text_fits(&text) {
            if explicit {
                self.notice = Some((
                    "The clipboard holds more than 1 MB of text: it wasn't offered to the remote."
                        .into(),
                    true,
                ));
            }
            return;
        }
        self.clip_offered = Some(h);
        self.send(&[Command::ClipboardAvailable]);
    }

    /// Runs before a paste chord goes to the remote. False: hold it back (PROD multi-line paste, first press).
    fn before_paste(&mut self, cx: &mut Context<Self>) -> bool {
        // Files copied in Finder / Explorer: pasting them is the explicit act that offers them (R1 B5).
        if self.clip_files
            && self.clip_ready
            && let Some(paths) = clipboard_paths(cx)
        {
            self.offer_paths(paths, cx);
            return true;
        }
        if self.prod && self.clip_ready {
            let text = cx.read_from_clipboard().and_then(|i| i.text());
            if let Some(t) = text.filter(|t| t.trim_end().contains('\n')) {
                let h = text_hash(&t);
                let confirmed = self
                    .prod_paste
                    .is_some_and(|(ph, at)| ph == h && at.elapsed() <= PROD_CONFIRM_WINDOW);
                if !confirmed {
                    let lines = t.trim_end().lines().count();
                    self.prod_paste = Some((h, Instant::now()));
                    self.notice = Some((
                        format!(
                            "PROD host: press paste again within 5 s to paste {lines} lines into {}.",
                            self.host
                        ),
                        true,
                    ));
                    cx.notify();
                    return false;
                }
                self.prod_paste = None;
                self.notice = None;
            }
        }
        self.offer_clipboard(true, cx);
        true
    }

    /// The server asks for the advertised text: sent only while this pane still has the keyboard.
    fn answer_need_text(&mut self, id: u32, cx: &mut Context<Self>) {
        let text = if self.captured {
            cx.read_from_clipboard()
                .and_then(|i| i.text())
                .filter(|t| clipboard_text_fits(t) && Some(text_hash(t)) != self.remote_echo)
        } else {
            None
        };
        self.send(&[Command::ClipboardText { id, text }]);
    }

    fn remote_text(&mut self, text: String, cx: &mut Context<Self>) {
        let since = self.last_input.map(|t| t.elapsed());
        match remote_copy(self.captured, since) {
            RemoteCopy::Write => self.copy_remote(text, cx),
            RemoteCopy::Hold => {
                self.remote_held = Some(Zeroizing::new(text));
            }
        }
    }

    /// Asks for a folder, then saves the remote's copied files there.
    fn save_remote_files(&mut self, cx: &mut Context<Self>) {
        let Some((list, files)) = self.remote_files.clone() else {
            return;
        };
        if self.saving.is_some() {
            return;
        }
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("保存到此处".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(mut paths))) = rx.await else {
                return;
            };
            let Some(dir) = paths.pop() else {
                return;
            };
            let _ = this.update(cx, |v, cx| v.start_download(list, &files, dir, cx));
        })
        .detach();
    }

    /// Downloads the remote's copied files into a private staging folder and puts them on the local clipboard, so
    /// ⌘V / Ctrl+V in Finder or Explorer pastes them. Bounded by [`crate::rdp_files::AUTO_COPY_MAX_BYTES`].
    fn copy_remote_files(
        &mut self,
        list: u32,
        files: &[RemoteFile],
        clicked: bool,
        cx: &mut Context<Self>,
    ) {
        if self.saving.is_some() {
            return;
        }
        let plan = crate::rdp_files::plan(files);
        // The true total (the sizes are the remote's words; a wrapped sum passed every limit, BUG-069).
        let total = crate::rdp_files::total_size(&plan.files);
        if plan.files.is_empty() {
            if clicked {
                self.notice = Some((
                    format!("Nothing to copy. {}", skipped_text(&plan.skipped)),
                    true,
                ));
                cx.notify();
            }
            return;
        }
        let gate = crate::rdp_files::clipboard_copy(&plan.files, clicked);
        if gate == crate::rdp_files::ClipboardCopy::NeedsClick {
            self.notice = Some((
                format!(
                    "The remote copied {} files ({}): click \u{201c}Copy to clipboard\u{201d} or \u{201c}Save remote files\u{2026}\u{201d}.",
                    plan.files.len(),
                    human_size(total)
                ),
                false,
            ));
            cx.notify();
            return;
        }
        if gate == crate::rdp_files::ClipboardCopy::TooLarge {
            self.notice = Some((
                format!(
                    "{} is too much for the clipboard: use \u{201c}Save remote files\u{2026}\u{201d}.",
                    human_size(total)
                ),
                true,
            ));
            cx.notify();
            return;
        }
        self.saving = Some((0, total));
        self.dl_clipboard = true;
        self.dl_clip_snapshot = Some(clip_fingerprint(cx));
        self.dl_cancel = false;
        let task = cx.background_spawn(async move { crate::rdp_files::new_staging_dir() });
        cx.spawn(async move |this, cx| {
            let dir = task.await;
            let _ = this.update(cx, |v, cx| match dir {
                Ok(dir) if v.remote_files.as_ref().map(|r| r.0) == Some(list) && !v.dl_cancel => {
                    // The gate held the named sizes to the limit; the download holds the bytes that arrive to it.
                    let d = Download::new(list, dir, plan)
                        .limited(crate::rdp_files::CLICK_COPY_MAX_BYTES);
                    v.download_advance(d, None, cx);
                }
                Ok(_) => {
                    v.saving = None;
                    v.dl_clipboard = false;
                    cx.notify();
                }
                Err(e) => {
                    v.saving = None;
                    v.dl_clipboard = false;
                    v.notice = Some((format!("Couldn't copy the files: {e}."), true));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn start_download(
        &mut self,
        list: u32,
        files: &[RemoteFile],
        dir: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if self.remote_files.as_ref().map(|r| r.0) != Some(list) || self.saving.is_some() {
            self.notice = Some((
                "The remote's clipboard changed: copy the files there again.".into(),
                true,
            ));
            cx.notify();
            return;
        }
        let plan = crate::rdp_files::plan(files);
        if plan.files.is_empty() {
            self.notice = Some((
                format!("Nothing to save. {}", skipped_text(&plan.skipped)),
                true,
            ));
            cx.notify();
            return;
        }
        let d = Download::new(list, dir, plan);
        self.saving = Some((0, d.total));
        self.dl_clipboard = false;
        self.dl_cancel = false;
        self.download_advance(d, None, cx);
    }

    /// One write (or failure) and the next piece, on a background task; then the next piece is asked for.
    fn download_advance(
        &mut self,
        mut d: Download,
        input: Option<Option<Vec<u8>>>,
        cx: &mut Context<Self>,
    ) {
        let asked = self.dl_asked;
        let task = cx.background_spawn(async move {
            match input {
                Some(Some(data)) => d.write(&data, asked),
                Some(None) => d.chunk_failed(),
                None => {}
            }
            let next = d.next();
            (d, next)
        });
        cx.spawn(async move |this, cx| {
            let (d, next) = task.await;
            let _ = this.update(cx, |v, cx| v.download_continue(d, next, cx));
        })
        .detach();
    }

    /// A piece arrived (or failed) for the save in progress; anything else is ignored.
    fn download_step(&mut self, data: Option<Vec<u8>>, cx: &mut Context<Self>) {
        if let Some(d) = self.download.take() {
            self.download_advance(d, Some(data), cx);
        }
    }

    fn download_continue(&mut self, mut d: Download, next: Next, cx: &mut Context<Self>) {
        if self.dl_cancel || self.client.is_none() {
            d.cancel();
            return self.finish_download(d, true, cx);
        }
        self.saving = Some((d.done, d.total));
        match next {
            Next::Fetch(index, offset, len) => {
                self.dl_asked = len;
                let list = d.list;
                self.download = Some(d);
                self.send(&[Command::FetchChunk {
                    list,
                    index,
                    offset,
                    len,
                }]);
            }
            Next::Finished => self.finish_download(d, false, cx),
        }
        cx.notify();
    }

    /// Puts files held by [`Self::finish_download`] (clipboard changed meanwhile) on the clipboard, on your click.
    fn put_staged(&mut self, cx: &mut Context<Self>) {
        let Some(paths) = self.staged_ready.take() else {
            return;
        };
        let task =
            cx.background_spawn(async move { crate::rdp_files::put_files_on_clipboard(&paths) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |v, cx| {
                v.notice = Some(match result {
                    Ok(()) => ("Files on your clipboard.".into(), false),
                    Err(e) => (
                        format!("Couldn't put the files on the clipboard: {e}."),
                        true,
                    ),
                });
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn cancel_download(&mut self, cx: &mut Context<Self>) {
        match self.download.take() {
            Some(mut d) => {
                d.cancel();
                self.finish_download(d, true, cx);
            }
            None if self.saving.is_some() => self.dl_cancel = true,
            None => {}
        }
    }

    fn finish_download(&mut self, d: Download, stopped: bool, cx: &mut Context<Self>) {
        self.saving = None;
        self.download = None;
        let for_clipboard = std::mem::take(&mut self.dl_clipboard);
        let snapshot = self.dl_clip_snapshot.take();
        if for_clipboard && (stopped || !d.failed.is_empty() || d.saved.is_empty()) {
            // Nothing half-copied stays behind (R2 B5).
            let dir = d.dir.clone();
            let failed: Vec<String> = d
                .failed
                .iter()
                .take(3)
                .map(|(f, why)| format!("{f} ({why})"))
                .collect();
            drop(d);
            cx.background_spawn(async move { crate::rdp_files::remove_staged(&dir) })
                .detach();
            self.notice = Some((
                if stopped {
                    "Copy stopped.".to_string()
                } else {
                    format!("Couldn't copy the files: {}.", failed.join(", "))
                },
                !stopped,
            ));
            cx.notify();
            return;
        }
        if for_clipboard && snapshot != Some(clip_fingerprint(cx)) {
            // You copied something else meanwhile: that stays on your clipboard (R2 B3).
            let n = d.saved.len();
            self.staged_ready = Some(d.saved.clone());
            self.notice = Some((
                format!(
                    "{n} file{} from the remote are ready, but your clipboard changed meanwhile, so it was left alone.",
                    if n == 1 { "" } else { "s" }
                ),
                false,
            ));
            cx.notify();
            return;
        }
        if for_clipboard {
            let paths = d.saved.clone();
            let n = paths.len();
            let skipped = skipped_text(&d.skipped);
            let task = cx
                .background_spawn(async move { crate::rdp_files::put_files_on_clipboard(&paths) });
            cx.spawn(async move |this, cx| {
                let result = task.await;
                let _ = this.update(cx, |v, cx| {
                    v.notice = Some(match result {
                        Ok(()) => (
                            format!(
                                "{n} file{} on your clipboard: paste {} in {} ({}). {skipped}",
                                if n == 1 { "" } else { "s" },
                                if n == 1 { "it" } else { "them" },
                                if cfg!(target_os = "macos") { "Finder" } else { "a folder" },
                                if cfg!(target_os = "macos") { "\u{2318}V" } else { "Ctrl+V" },
                            )
                            .trim_end()
                            .to_string(),
                            !skipped.is_empty(),
                        ),
                        Err(e) => (
                            format!("Couldn't put the files on the clipboard: {e}. Use \u{201c}Save remote files\u{2026}\u{201d}."),
                            true,
                        ),
                    });
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        let n = d.saved.len();
        let mut text = format!(
            "{}Saved {n} file{} to {}.",
            if stopped { "Stopped. " } else { "" },
            if n == 1 { "" } else { "s" },
            d.dir.display()
        );
        if !d.failed.is_empty() {
            let list: Vec<String> = d
                .failed
                .iter()
                .take(3)
                .map(|(f, why)| format!("{f} ({why})"))
                .collect();
            text.push_str(&format!(" Not saved: {}.", list.join(", ")));
        }
        if !d.skipped.is_empty() {
            text.push(' ');
            text.push_str(&skipped_text(&d.skipped));
        }
        let problem = stopped || !d.failed.is_empty() || !d.skipped.is_empty();
        self.notice = Some((text, problem));
        cx.notify();
    }

    fn send_files_dialog(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Copy to remote".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let _ = this.update(cx, |v, cx| v.offer_paths(paths, cx));
        })
        .detach();
    }

    /// Puts local files on the remote clipboard (an explicit act: Send files, drop, or paste with files copied).
    fn offer_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if !self.clip_files || !self.clip_ready || !matches!(self.phase, Phase::Connected) {
            self.notice = Some((
                if self.prod {
                    "Files aren't copied to PROD hosts.".into()
                } else {
                    "This session can't take files (the clipboard is off or the server doesn't support it).".into()
                },
                true,
            ));
            cx.notify();
            return;
        }
        let (files, skipped) = crate::rdp_files::open_for_offer(&paths);
        self.place_offer(files, skipped, cx);
    }

    fn place_offer(
        &mut self,
        files: Vec<OfferedFile>,
        skipped: Vec<(String, &'static str)>,
        cx: &mut Context<Self>,
    ) {
        if files.is_empty() {
            self.notice = Some((format!("Nothing to copy. {}", skipped_text(&skipped)), true));
            cx.notify();
            return;
        }
        self.offers = self.offers.wrapping_add(1);
        self.withdraw_after_copy = false;
        self.send_watch = None;
        let sending = Sending::new(&files);
        let offer = Offer {
            generation: self.offers,
            files,
            since: Instant::now(),
            sending,
        };
        self.send(&[Command::OfferFiles {
            generation: offer.generation,
            files: offer.listing(),
        }]);
        let n = offer.files.len();
        self.offer = Some(offer);
        let mut text = format!(
            "{n} file{} on the remote clipboard: paste {} into a remote folder (Ctrl+V).",
            if n == 1 { "" } else { "s" },
            if n == 1 { "it" } else { "them" }
        );
        if !skipped.is_empty() {
            text.push(' ');
            text.push_str(&skipped_text(&skipped));
        }
        self.offer_notice = Some(text.clone());
        self.notice = Some((text, !skipped.is_empty()));
        cx.notify();
    }

    /// Takes the files off the remote clipboard.
    fn withdraw_offer(&mut self) {
        self.withdraw_after_copy = false;
        self.send_watch = None;
        if self.offer.take().is_some() {
            self.send(&[Command::WithdrawFiles]);
        }
        self.clear_offer_notice();
    }

    /// The remote copied something: it owns the clipboard now, so our offer is gone (the helper dropped it too).
    fn remote_took_clipboard(&mut self) {
        self.offer = None;
        self.clear_offer_notice();
    }

    fn clear_offer_notice(&mut self) {
        if let Some(text) = self.offer_notice.take()
            && self.notice.as_ref().is_some_and(|(t, _)| *t == text)
        {
            self.notice = None;
        }
    }

    /// The server reads an offered file: checked against the offer, read on a background task (R1 B11). Each piece
    /// sent moves the progress notice; a piece that can't be read is a specific error, never silence.
    fn serve_chunk(
        &mut self,
        generation: u32,
        stream: u32,
        index: u32,
        offset: u64,
        len: u32,
        cx: &mut Context<Self>,
    ) {
        let expired = self
            .offer
            .as_ref()
            .is_some_and(|o| o.since.elapsed() > crate::rdp_files::OFFER_LIFETIME);
        let name = self
            .offer
            .as_ref()
            .filter(|o| o.generation == generation)
            .map(|o| o.sending.name(index).to_string());
        if expired {
            self.withdraw_offer();
        }
        let reader = self
            .offer
            .as_ref()
            .and_then(|o| o.reader(generation, index, offset, len));
        let Some(r) = reader else {
            self.send(&[Command::FileChunk { stream, data: None }]);
            if let Some(name) = name {
                self.send_failed(crate::rdp_files::read_failed_text(&name, expired), cx);
            }
            return;
        };
        self.serving += 1;
        let task = cx.background_spawn(async move { r.read() });
        cx.spawn(async move |this, cx| {
            let data = task.await;
            let _ = this.update(cx, |v, cx| {
                v.serving = v.serving.saturating_sub(1);
                let ok = data.is_some();
                v.send(&[Command::FileChunk { stream, data }]);
                if ok {
                    v.sent_piece(generation, index, offset, len, cx);
                } else if let Some(name) = name {
                    v.send_failed(crate::rdp_files::read_failed_text(&name, false), cx);
                }
            });
        })
        .detach();
    }

    /// A piece of offered file `index` went to the remote: progress, the stall watch, and a deferred withdrawal
    /// once the copy is done.
    fn sent_piece(
        &mut self,
        generation: u32,
        index: u32,
        offset: u64,
        len: u32,
        cx: &mut Context<Self>,
    ) {
        let Some(o) = self.offer.as_mut().filter(|o| o.generation == generation) else {
            return;
        };
        o.sending.served(index, offset, len);
        let copying = o.sending.in_progress();
        if let Some(text) = o.sending.text() {
            self.offer_notice = Some(text.clone());
            self.notice = Some((text, false));
        }
        if copying {
            let at = o.sending.totals();
            self.send_watch = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(crate::rdp_files::SEND_STALL)
                    .await;
                let _ = this.update(cx, |v, cx| {
                    let stalled = v.offer.as_ref().filter(|o| {
                        o.generation == generation
                            && o.sending.in_progress()
                            && o.sending.totals() == at
                    });
                    if let Some(o) = stalled {
                        let text = o.sending.stalled_text();
                        v.send_failed(text, cx);
                    }
                });
            }));
        } else {
            self.send_watch = None;
            if self.withdraw_after_copy && self.serving == 0 {
                // Withdrawing clears the offer's own notice; the "Copied" line stays as a plain notice.
                let done = self.notice.clone();
                self.withdraw_offer();
                self.notice = done;
            }
        }
        cx.notify();
    }

    /// A copy to the remote failed: says why (an error notice that outlives the offer), stops the stall watch, and
    /// carries out a withdrawal that waited for the copy.
    fn send_failed(&mut self, text: String, cx: &mut Context<Self>) {
        self.send_watch = None;
        if self.withdraw_after_copy {
            self.withdraw_offer();
        }
        self.offer_notice = None;
        self.notice = Some((text, true));
        cx.notify();
    }

    /// The helper refused the server a piece of an offered file (see [`Event::ServeRefused`]).
    fn serve_refused(
        &mut self,
        generation: u32,
        index: u32,
        why: myxterm_rdp::proto::ServeRefusal,
        cx: &mut Context<Self>,
    ) {
        let name = self
            .offer
            .as_ref()
            .filter(|o| o.generation == generation)
            .map(|o| o.sending.name(index).to_string());
        self.send_failed(crate::rdp_files::refusal_text(why, name.as_deref()), cx);
    }

    fn copy_remote(&mut self, text: String, cx: &mut Context<Self>) {
        self.remote_echo = Some(text_hash(&text));
        self.clip_offered = None;
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
    }

    fn capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        if matches!(self.phase, Phase::Connected) && !self.captured {
            self.captured = true;
            self.withdraw_after_copy = false;
            self.keyboard.begin_capture();
            self.offer_clipboard(false, cx);
            cx.notify();
        }
    }

    fn pane_size(&self) -> (u16, u16) {
        let b = self.bounds.get();
        let (w, h) = (f32::from(b.size.width), f32::from(b.size.height));
        if w < 50.0 || h < 50.0 {
            return DEFAULT_SIZE;
        }
        (w.floor() as u16, h.floor() as u16)
    }

    /// Connect pressed (or Reconnect).
    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.card_error = None;
        self.notice = None;
        self.ended_system_first = false;
        self.pending_remember = None;
        self.vault_task = None;
        if let Err(e) = tab_supported(&self.entry) {
            self.card_error = Some(e);
            cx.notify();
            return;
        }
        // Before anything is started or dialled: a pin file that can't be read stops here (BUG-068).
        let pin = match stored_pin(&self.host, self.port) {
            Ok(pin) => pin,
            Err(e) => {
                self.armed = None;
                self.card_error = Some(e);
                cx.notify();
                return;
            }
        };
        if self.prod && !prod_confirmed(self.armed, std::time::Instant::now()) {
            self.armed = Some(std::time::Instant::now());
            self.card_error = Some(format!(
                "PROD: press Connect again within {} s to connect to {}.",
                PROD_ARM.as_secs(),
                self.address()
            ));
            cx.notify();
            return;
        }
        self.armed = None;
        let Some(engine) = myxterm_rdp::engine_path() else {
            self.phase = Phase::Ended {
                text: format!(
                    "The RDP engine ({}) isn't installed next to MyXterm. Use Open in system client.",
                    myxterm_rdp::ENGINE_NAME
                ),
                error: true,
                summary: None,
            };
            cx.notify();
            return;
        };
        let typed_user = self.user.read(cx).text().trim().to_string();
        let policy = self.policy;
        // Nothing secret is read here: the typed password stays in its field and the keychain is not touched
        // until the helper reports a verified certificate (`Event::NeedPassword`, see `password_requested`).
        // A credential refused by a server in this run (maybe in another tab) is never released: type the new one.
        if self.use_credential && self.refused_credential().is_some() {
            self.use_credential = false;
            self.update_saved = myxterm_vault::remember::update_ticked(self.prod);
            // The card now says it was refused and shows the password field.
            self.focus_field = true;
            cx.notify();
            return;
        }
        let use_credential = self.use_credential && self.credential.is_some();
        // An input method still composing, or typed text the field dropped: what it holds isn't what was typed, so
        // nothing is sent (BUG-088, PR #174 review F2).
        if !use_credential && let Some(why) = self.password.read(cx).input_problem() {
            self.card_error = Some(crate::secure_input::problem_text(why).into());
            cx.notify();
            return;
        }
        let user = match (&self.credential, use_credential) {
            (Some((_, _, Some(cred_user))), true) if typed_user.is_empty() => cred_user.clone(),
            _ => typed_user,
        };
        // NLA required: credentials are needed up front. Otherwise the server may pick TLS and show its own
        // sign-in screen, so an empty card is fine (an NLA server is answered with a card, see
        // `password_requested`).
        if policy == NlaPolicy::Require {
            let have_secret = if use_credential {
                self.credential.is_some()
            } else {
                !self.password.read(cx).is_empty()
            };
            if user.is_empty() || !have_secret {
                self.card_error = Some("Type the user name and password.".into());
                cx.notify();
                return;
            }
        }
        self.gate = PasswordGate::new(if use_credential {
            Source::Credential
        } else {
            Source::Typed
        });
        self.connect_user = user.clone();
        let (domain, username) = split_domain(&user);
        let (width, height) = self.pane_size();
        self.requested = (width, height);
        self.sequence = Some(myxterm_rdp::Sequence::new(policy, pin));
        let legacy_graphics = self.legacy_graphics || std::mem::take(&mut self.legacy_once);
        let request = ConnectRequest {
            address_host: self.host.clone(),
            address_port: self.port,
            server_name: self.host.clone(),
            width,
            height,
            scale: 100,
            policy,
            pin,
            username,
            domain,
            legacy_graphics,
            clipboard: if !CLIPBOARD_ALLOWED.load(Ordering::Relaxed) {
                ClipboardMode::Off
            } else if self.prod {
                ClipboardMode::Text
            } else {
                ClipboardMode::TextAndFiles
            },
        };
        self.clip_files = request.clipboard == ClipboardMode::TextAndFiles;
        self.remote_files = None;
        self.offer = None;
        self.clip_ready = false;
        self.clip_offered = None;
        self.remote_held = None;
        let wake = self.wake.clone();
        match Client::spawn(
            &engine,
            request,
            Box::new(move || {
                let _ = wake.unbounded_send(());
            }),
        ) {
            Ok(cl) => {
                self.client = Some(cl);
                self.phase = Phase::Connecting(Stage::Connecting);
                self.resize_unavailable = false;
                self.remote = (0, 0);
                window.focus(&self.focus, cx);
            }
            Err(e) => {
                self.phase = Phase::Ended {
                    text: format!("Couldn't start the RDP engine: {e}"),
                    error: true,
                    summary: None,
                };
            }
        }
        cx.notify();
    }

    /// Whether the card offers "Remember this password": a saved session, NLA, typed password.
    /// While the card is shown: the password field when a user name is filled in and a typed password is needed,
    /// else the user name field. With a saved credential ticked nothing needs typing, so focus stays on the
    /// view and Enter connects.
    fn focus_card_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.phase, Phase::Card) {
            return;
        }
        let saved = self.use_credential && self.credential.is_some();
        if self.user.read(cx).text().trim().is_empty() {
            let h = self.user.read(cx).focus_handle(cx);
            window.focus(&h, cx);
        } else if !saved {
            let h = self.password.read(cx).focus_handle(cx);
            window.focus(&h, cx);
        }
    }

    /// What the sign-in card shows, as far as Tab is concerned.
    fn card_shape(&self) -> CardShape {
        CardShape {
            credential: self.credential.is_some(),
            // With the saved credential ticked the password's place is the hint, not a field.
            password: !(self.use_credential && self.credential.is_some()),
            remember: self.refused_credential().is_some() || self.can_remember(),
            connect: tab_supported(&self.entry).is_ok(),
        }
    }

    fn card_handle(&self, stop: CardStop, cx: &App) -> FocusHandle {
        match stop {
            CardStop::User => self.user.read(cx).focus_handle(cx),
            CardStop::UseCredential => self.card_focus.use_credential.clone(),
            CardStop::Password => self.password.read(cx).focus_handle(cx),
            CardStop::Remember => self.card_focus.remember.clone(),
            CardStop::Connect => self.card_focus.connect.clone(),
            CardStop::SystemClient => self.card_focus.system.clone(),
        }
    }

    /// The card's stop that has the keyboard, if any.
    fn focused_card_stop(&self, window: &Window, cx: &App) -> Option<CardStop> {
        card_stops(self.card_shape())
            .into_iter()
            .find(|s| self.card_handle(*s, cx).is_focused(window))
    }

    /// Tab / Shift+Tab on the sign-in card: the next or previous control, wrapping inside the card (see
    /// [`card_tab`]). Wherever the keyboard is on the card (a field, a checkbox, a button or the pane), Tab stays on it.
    fn tab_card(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        let stops = card_stops(self.card_shape());
        let from = self.focused_card_stop(window, cx);
        if let Some(to) = card_tab(&stops, from, back) {
            let h = self.card_handle(to, cx);
            window.focus(&h, cx);
        }
        cx.notify();
    }

    /// The workspace's Tab action (FocusNextControl / FocusPrevControl, bound wherever the keyboard is not in a text
    /// field): on the sign-in card it moves within the card; elsewhere it goes on to the workspace.
    fn tab_action(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.phase, Phase::Card) {
            self.tab_card(back, window, cx);
        } else {
            cx.propagate();
        }
    }

    /// Tab in the card's text fields (where the workspace's Tab action is not bound), seen before the field: nothing
    /// inside the card can keep it.
    fn card_key_capture(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        if matches!(self.phase, Phase::Card) && k.key == "tab" && plain_tab(&k.modifiers) {
            self.tab_card(k.modifiers.shift, window, cx);
            cx.stop_propagation();
        }
    }

    #[cfg(test)]
    pub(crate) fn card_focus_for_test(&self, window: &Window, cx: &App) -> Option<CardStop> {
        self.focused_card_stop(window, cx)
    }

    /// "Remember this password" is stored only after an NLA success; on the TLS path it is dropped with a notice.
    /// Never while the saved credential is refused: then the card offers to update that one (no second credential).
    fn can_remember(&self) -> bool {
        self.saved
            && !(self.use_credential && self.credential.is_some())
            && self.refused_credential().is_none()
    }

    /// The session's saved credential while a server refused it in this run (id, label, its user name).
    fn refused_credential(&self) -> Option<&(String, String, Option<String>)> {
        self.credential
            .as_ref()
            .filter(|c| crate::ssh_tab::is_rejected(&c.0))
    }

    /// "Update the saved password" is ticked for the refused saved credential: (id, label).
    fn updating(&self) -> Option<(String, String)> {
        self.refused_credential()
            .filter(|_| self.update_saved)
            .map(|(id, label, _)| (id.clone(), label.clone()))
    }

    /// The helper verified the certificate and asks for the password (`nla`: for CredSSP, else for the Client Info
    /// PDU). NLA: read it now and send it. TLS without NLA: only for a host the user accepted that for; otherwise
    /// ask first (consent or downgrade card), nothing read until then.
    fn password_requested(
        &mut self,
        source: Source,
        nonce: u64,
        nla: bool,
        cx: &mut Context<Self>,
    ) {
        if source == Source::Typed
            && let Some(why) = self.password.read(cx).input_problem()
        {
            return self.back_to_card(Some(crate::secure_input::problem_text(why).into()), cx);
        }
        if nla {
            let nothing_typed = source == Source::Typed && self.password.read(cx).is_empty();
            if nothing_typed || self.connect_user.is_empty() {
                // BUG-054 (owner, RC5): this ended the attempt on a card with no fields, so the password couldn't be
                // typed until Reconnect. Stay on the sign-in card with the fields, say why, and focus the field.
                return self.back_to_card(Some(NLA_NEEDS_CREDENTIALS.into()), cx);
            }
            return self.supply_password(source, nonce, true, cx);
        }
        // The Sequence refused `nla: false` already if the session requires NLA.
        let seen = host_security()
            .map(|h| h.get(&self.host, self.port))
            .unwrap_or(myxterm_rdp::host_security::Seen::None);
        match myxterm_rdp::host_security::tls_gate(seen, self.credential.is_some()) {
            TlsGate::Proceed => self.supply_tls(source, nonce, cx),
            gate => {
                self.phase = Phase::TlsConsent {
                    source,
                    nonce,
                    downgrade: gate == TlsGate::Downgrade,
                };
                cx.notify();
            }
        }
    }

    /// TLS without NLA, accepted for this host: the password (typed or saved) or, with none, an empty answer (the
    /// server's own sign-in screen).
    fn supply_tls(&mut self, source: Source, nonce: u64, cx: &mut Context<Self>) {
        if self.remember && self.can_remember() {
            self.notice = Some((
                "Not remembered: without NLA MyXterm can't tell whether the password was right."
                    .into(),
                false,
            ));
        } else if source == Source::Typed && self.updating().is_some() {
            self.notice = Some((
                "The saved password wasn't updated: without NLA MyXterm can't tell whether the new one was right."
                    .into(),
                false,
            ));
        }
        if source == Source::Typed && self.password.read(cx).is_empty() {
            return self.send_password(nonce, Zeroizing::new(String::new()), cx);
        }
        self.supply_password(source, nonce, false, cx);
    }

    /// The consent / downgrade card's answer. `send`: sign in with the password (else the server's screen).
    fn accept_tls(&mut self, send: bool, cx: &mut Context<Self>) {
        let Phase::TlsConsent { source, nonce, .. } = self.phase else {
            return;
        };
        // The record means "this host may get the password over TLS" (RDP_LAND_R1 L-1): only signing in with the
        // password writes it. The server's own sign-in screen is for this connection only, and the card shows again
        // next time (on a downgrade card the host stays `nla`).
        if send && let Some(path) = host_security_path() {
            let saved =
                HostSecurity::open(&path).and_then(|mut h| h.accept_tls(&self.host, self.port));
            if let Err(e) = saved {
                self.notice = Some((format!("Couldn't save the choice for this host: {e}"), true));
            }
        }
        self.phase = Phase::Connecting(Stage::Negotiating);
        if send {
            self.supply_tls(source, nonce, cx);
        } else {
            self.send_password(nonce, Zeroizing::new(String::new()), cx);
        }
        cx.notify();
    }

    /// The helper verified the certificate and asks for the password: read it now (and only now) and send it.
    /// `remember`: a typed password may be held for "Remember this password" (NLA only).
    fn supply_password(
        &mut self,
        source: Source,
        nonce: u64,
        remember: bool,
        cx: &mut Context<Self>,
    ) {
        match source {
            Source::Typed => {
                let secret = self.password.update(cx, |p, cx| p.take_secret(cx));
                let password = Zeroizing::new(secret.expose().to_string());
                drop(secret);
                if password.len() > myxterm_rdp::proto::MAX_PASSWORD {
                    return self.vault_failed(
                        format!(
                            "The password is longer than {} bytes, which MyXterm doesn't send (it would be cut). \
                             Nothing was sent.",
                            myxterm_rdp::proto::MAX_PASSWORD
                        ),
                        cx,
                    );
                }
                let update = self.updating();
                if remember
                    && !password.is_empty()
                    && (update.is_some() || (self.can_remember() && self.remember))
                {
                    // Kept only until the outcome is known; stored after a successful NLA sign-in, wiped otherwise.
                    self.pending_remember = Some(PendingRemember {
                        username: self.connect_user.clone(),
                        password: password.clone(),
                        update,
                    });
                }
                self.send_password(nonce, password, cx);
            }
            Source::Credential => {
                let Some((id, _, _)) = self.credential.clone() else {
                    return self.vault_failed("the saved credential is gone".into(), cx);
                };
                let host = self.host.clone();
                let prod = self.prod;
                let generation = self.gate.generation();
                // The keychain may block (or ask the user): never on the UI thread. NLA is encrypted; a PROD session
                // never gets an any-host credential.
                let read = cx.background_executor().spawn(async move {
                    crate::ssh_tab::release_to(
                        &id,
                        &myxterm_vault::Destination {
                            host: &host,
                            encrypted: true,
                            prod,
                            exact_scope: false,
                        },
                    )
                    .map_err(|e| e.to_string())
                    .and_then(|rel| {
                        String::from_utf8(rel.secret.expose().to_vec())
                            .map(Zeroizing::new)
                            .map_err(|_| "the saved password isn't valid text".to_string())
                    })
                });
                self.vault_task = Some(cx.spawn(async move |this, cx| {
                    let result = read.await;
                    let _ = this.update(cx, |v, cx| {
                        // A read for an earlier attempt (cancelled, reconnected) is wiped, never sent.
                        if !v.gate.is_current(generation, nonce) {
                            return;
                        }
                        match result {
                            Ok(password) if password.len() > myxterm_rdp::proto::MAX_PASSWORD => v
                                .vault_failed(
                                    "The saved password is too long to send. Nothing was sent."
                                        .into(),
                                    cx,
                                ),
                            Ok(password) => v.send_password(nonce, password, cx),
                            Err(e) => v.vault_failed(
                                format!("The saved credential can't be used: {e}"),
                                cx,
                            ),
                        }
                    });
                }));
            }
        }
    }

    /// Hands the password to the helper. A full or closed queue is an error, not a silent 120 s wait.
    fn send_password(&mut self, nonce: u64, password: Zeroizing<String>, cx: &mut Context<Self>) {
        let sent = self.client.as_ref().is_some_and(|cl| {
            cl.send(&Command::Password {
                nonce,
                secret: SecretText(password),
            })
        });
        if !sent {
            self.vault_failed("Couldn't hand the password to the RDP engine.".into(), cx);
        }
    }

    /// Ends the attempt: the helper is killed, a pending keychain read dropped, the gate replaced (stale reads lose).
    fn vault_failed(&mut self, text: String, cx: &mut Context<Self>) {
        self.end_attempt();
        self.phase = Phase::Ended {
            text,
            error: true,
            summary: None,
        };
        cx.notify();
    }

    /// Ends the attempt and shows the sign-in card again (fields kept, nothing sent), with `error` on it, and puts
    /// the cursor in the field to type next.
    fn back_to_card(&mut self, error: Option<String>, cx: &mut Context<Self>) {
        self.end_attempt();
        self.phase = Phase::Card;
        self.card_error = error;
        self.focus_field = true;
        cx.notify();
    }

    fn end_attempt(&mut self) {
        if let Some(cl) = self.client.take() {
            cl.kill();
        }
        self.outbox.clear();
        self.vault_task = None;
        self.sequence = None;
        self.gate = PasswordGate::new(self.gate.source());
    }

    /// The sign-in outcome for a held password: store it (success) or wipe it (anything else).
    fn settle_remember(&mut self, u: &Update, cx: &mut Context<Self>) {
        if self.pending_remember.is_none() {
            return;
        }
        let Some(p) = settle(&mut self.pending_remember, u, |p| p) else {
            return;
        };
        let (name, host) = (self.entry.name.clone(), self.host.clone());
        let updating = p.update.is_some();
        let write = cx.background_executor().spawn(async move {
            // Off the UI thread, serialized with every other credential write (BUG-019).
            let _one_at_a_time = crate::vault_io::write_lock();
            let saved = crate::credentials_view::open_store()
                .and_then(|mut store| save_held(&mut store, &name, &host, &p));
            if updating && let Ok((id, _)) = &saved {
                // The new secret may be released again (every session using it).
                crate::ssh_tab::clear_rejected(id);
            }
            (saved, p.username.clone())
        });
        self.save_task = Some(cx.spawn(async move |this, cx| {
            let (saved, username) = write.await;
            let _ = this.update(cx, |v, cx| {
                if updating {
                    v.notice = Some(myxterm_vault::remember::update_notice(
                        &saved,
                        crate::credentials_view::store_name(),
                    ));
                    if saved.is_ok() {
                        // Same credential, now usable again: the next connect releases it.
                        v.use_credential = true;
                        v.update_saved = false;
                    }
                    cx.notify();
                    return;
                }
                let connected = matches!(v.phase, Phase::Connected);
                v.notice = Some(remember_notice(&saved, connected));
                // Never retried by itself: a failure is shown and the password is already wiped.
                if let Ok((id, label)) = saved {
                    v.credential = Some((id.clone(), label.clone(), Some(username)));
                    v.use_credential = true;
                    v.remember = false;
                    cx.emit(RdpEvent::AssignCredential {
                        session: v.entry.id.clone(),
                        credential: id,
                        label,
                    });
                }
                cx.notify();
            });
        }));
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        self.pending_remember = None;
        self.end_attempt();
        self.phase = Phase::Card;
        cx.notify();
    }

    /// Ends the connection (strip button, tab menu Disconnect); the ended card offers Reconnect.
    ///
    /// Disconnect wins over anything still waiting to be typed (BUG-070): the outbox is dropped before anything
    /// else, and the helper is told in a way that can't queue behind a paste (see [`hangup_for`]).
    pub(crate) fn disconnect(&mut self, cx: &mut Context<Self>) {
        let waiting = self.outbox.len();
        self.outbox.clear();
        self.release_keyboard(cx);
        match hangup_for(
            matches!(self.phase, Phase::Connected),
            self.client.is_some(),
            waiting,
        ) {
            Hangup::Nothing => {}
            Hangup::Abandon => {
                // Still connecting (TCP, TLS, CredSSP, capabilities, a handover, or a card waiting for an answer):
                // the helper reads commands only at a few points of the connection sequence, so a Disconnect would
                // be heard after the sign-in finished. Stop now, as the card's Cancel does (RDP_LAND_R1 L-2).
                self.pending_remember = None;
                self.end_attempt();
                self.phase = Phase::Ended {
                    text: "连接已断开。".into(),
                    error: false,
                    summary: None,
                };
                cx.notify();
            }
            Hangup::Kill => {
                // The helper reports its exit as a clean one after this ("Disconnected.").
                if let Some(cl) = &self.client {
                    cl.kill();
                }
            }
            Hangup::Clean => {
                if let Some(cl) = &self.client {
                    cl.disconnect();
                }
            }
        }
        // Nothing queued while letting go of the keyboard stays behind for a later connection.
        self.outbox.clear();
    }

    fn trust(&mut self, cx: &mut Context<Self>) {
        let Phase::Trust(info) = &self.phase else {
            return;
        };
        let pin = CertPin(info.sha256);
        // First-use trust only: an existing pin is never replaced from this card (a changed certificate stays a
        // hard stop, see the changed-certificate card).
        let saved = pins_path()
            .ok_or_else(|| "no data folder".to_string())
            .and_then(|p| {
                myxterm_tlstrust::pins::PinStore::open(&p)
                    .and_then(|mut s| {
                        s.insert_new(myxterm_rdp::PIN_SCOPE, &self.host, self.port, pin)
                    })
                    .map_err(|e| e.to_string())
            });
        self.phase = Phase::Card;
        match saved {
            Ok(false) => {
                self.card_error = Some(format!(
                    "A certificate is already trusted for {}. MyXterm doesn't replace it from here: connect \
                     again, and if the certificate changed, follow the changed-certificate card.",
                    self.address()
                ));
            }
            Ok(true) => {
                // Connecting again is the user's next, explicit step. No password was read or sent: the typed one
                // is still in its field, a saved credential was not touched.
                self.card_error =
                    Some("Certificate trusted for this host and port. Press Connect.".into());
            }
            Err(e) => self.card_error = Some(format!("Couldn't save the trusted certificate: {e}")),
        }
        cx.notify();
    }

    /// Everything the helper sent since the last wake-up.
    fn pump(&mut self, cx: &mut Context<Self>) {
        let Some(cl) = &self.client else { return };
        let mut updates = Vec::new();
        cl.poll(&mut updates);
        for u in updates {
            // The helper is untrusted: an event out of order ends the connection (M5).
            if let (Update::Event(ev), Some(seq)) = (&u, self.sequence.as_mut())
                && let Err(e) = seq.check(ev)
            {
                self.pending_remember = None;
                self.vault_failed(format!("{e}. The connection was closed."), cx);
                return;
            }
            if let Some((source, nonce, nla)) = self.gate.on(&u) {
                self.password_requested(source, nonce, nla, cx);
            }
            self.settle_remember(&u, cx);
            match u {
                Update::Event(Event::Stage(Stage::Redirecting)) => {
                    // The server hands the session over: nothing typed for the old desktop goes anywhere, the picture
                    // is cleared, and the keyboard is let go until the new desktop is up.
                    self.release_keyboard(cx);
                    self.outbox.clear();
                    if let Some(cl) = &self.client {
                        cl.with_framebuffer(|fb| fb.damage_all());
                    }
                    // The new desktop gets a fresh clipboard channel: nothing the old one announced or was offered
                    // carries over, and a download from it stops (RDP_LAND_R1 C-3). ClipboardReady offers again.
                    self.forget_clipboard();
                    self.phase = Phase::Connecting(Stage::Redirecting);
                }
                Update::Event(Event::Stage(s)) => self.phase = Phase::Connecting(s),
                Update::Event(Event::Redirected { width, height }) => {
                    self.handovers += 1;
                    self.phase = Phase::Connected;
                    self.remote = (width, height);
                    self.resize_unavailable = false;
                    if !self.visible {
                        self.send(&[Command::Visible(false)]);
                    }
                    self.schedule_resize(cx);
                }
                Update::Event(Event::Connected { width, height, nla }) => {
                    // An NLA sign-in completed: a later fall to TLS on this host is a downgrade (A-1).
                    if nla
                        && let Some(path) = host_security_path()
                        && let Err(e) = HostSecurity::open(&path)
                            .and_then(|mut h| h.record_nla(&self.host, self.port))
                    {
                        self.notice = Some((
                            format!("Couldn't record that this host uses NLA: {e}"),
                            true,
                        ));
                    }
                    self.phase = Phase::Connected;
                    self.remote = (width, height);
                    self.nla = nla;
                    self.handovers = 0;
                    if !self.visible {
                        self.send(&[Command::Visible(false)]);
                    }
                    // The pane may have changed size while signing in.
                    self.schedule_resize(cx);
                }
                Update::Event(Event::DesktopSize { width, height }) => {
                    self.remote = (width, height)
                }
                Update::Event(Event::CertUntrusted(info)) => self.phase = Phase::Trust(info),
                Update::Event(Event::CertChanged { pinned, presented }) => {
                    self.phase = Phase::Changed { pinned, presented }
                }
                Update::Event(Event::Failed {
                    kind,
                    phase,
                    message,
                }) => {
                    let card = myxterm_rdp::failure_card(
                        kind,
                        phase,
                        &message,
                        myxterm_rdp::CardContext {
                            policy: self.policy,
                            legacy_graphics: self.legacy_graphics,
                        },
                    );
                    let mut text = card.details;
                    let mut summary = Some(card.summary);
                    // A rejected stored secret is never sent again by itself: it is marked rejected (the vault
                    // refuses to release it until it is updated in Credentials) and the card asks for a password.
                    if self.gate.rejected()
                        && self.gate.source() == Source::Credential
                        && let Some((id, label, _)) = &self.credential
                    {
                        crate::ssh_tab::mark_rejected(id);
                        self.use_credential = false;
                        self.update_saved = myxterm_vault::remember::update_ticked(self.prod);
                        let note = format!(
                            " The server rejected the saved credential \u{201c}{label}\u{201d}: it won't be \
                             used again until it is updated. Reconnect and type the new password: the card offers \
                             to update the saved one."
                        );
                        // Guidance stays visible: with the plain line, outside the collapsed details.
                        match &mut summary {
                            Some(s) => s.push_str(&note),
                            None => text.push_str(&note),
                        }
                    }
                    self.details_open = false;
                    self.ended_system_first = card.system_client_first;
                    self.ended_legacy_offer = card.offer_legacy_graphics;
                    self.phase = Phase::Ended {
                        text,
                        error: true,
                        summary,
                    }
                }
                Update::Event(Event::Closed { reason }) => {
                    self.phase = Phase::Ended {
                        text: if reason.is_empty() {
                            "连接已断开。".into()
                        } else {
                            format!("Disconnected: {reason}.")
                        },
                        error: false,
                        summary: None,
                    }
                }
                Update::Event(Event::ResizeUnavailable) => self.resize_unavailable = true,
                Update::Event(Event::ClipboardReady) => {
                    self.clip_ready = true;
                    if self.captured {
                        self.offer_clipboard(false, cx);
                    }
                }
                Update::Event(Event::NeedText { id }) => self.answer_need_text(id, cx),
                Update::Event(Event::RemoteText(t)) => {
                    self.remote_took_clipboard();
                    self.remote_text(t, cx)
                }
                Update::Event(Event::RemoteFiles { list, files }) => {
                    self.remote_took_clipboard();
                    if self.clip_files {
                        // Right after your own copy gesture in this tab (one list per gesture), small copies come to
                        // your clipboard; otherwise they wait for "Copy to clipboard" / "Save remote files…".
                        let yours = self.captured
                            && self
                                .copy_gesture
                                .take()
                                .is_some_and(|t| t.elapsed() <= COPY_GESTURE_WINDOW);
                        self.remote_files = Some((list, files.clone()));
                        self.staged_ready = None;
                        if yours {
                            self.copy_remote_files(list, &files, false, cx);
                        }
                    }
                }
                Update::Event(Event::RemoteFilesRefused { count }) => {
                    self.notice = Some((
                        format!(
                            "The remote copied {count} files, more than MyXterm takes at once (4000): nothing was transferred."
                        ),
                        true,
                    ));
                }
                Update::Event(Event::RemoteChunk { data }) => self.download_step(Some(data), cx),
                Update::Event(Event::ChunkFailed) => self.download_step(None, cx),
                Update::Event(Event::NeedChunk {
                    generation,
                    stream,
                    index,
                    offset,
                    len,
                }) => self.serve_chunk(generation, stream, index, offset, len, cx),
                Update::Event(Event::ServeRefused {
                    generation,
                    index,
                    why,
                }) => self.serve_refused(generation, index, why, cx),
                Update::Event(Event::RemoteTextTooLarge) => {
                    self.notice = Some((
                        "The remote copied more than 1 MB of text: it wasn't transferred.".into(),
                        true,
                    ));
                }
                Update::Event(_) => {}
                Update::Exited(why) => {
                    if self.is_live() {
                        self.phase = Phase::Ended {
                            text: why.clone().unwrap_or_else(|| "连接已断开。".into()),
                            error: why.is_some(),
                            summary: None,
                        };
                    }
                    self.client = None;
                    self.captured = false;
                    self.prod_paste = None;
                    self.forget_clipboard();
                    self.saving = None;
                    // A keychain read still running belongs to this finished attempt: drop it.
                    self.vault_task = None;
                    self.sequence = None;
                    self.gate = PasswordGate::new(self.gate.source());
                }
            }
        }
        cx.notify();
    }

    /// Clipboard state that belongs to one remote desktop's clipboard channel (the helper ended, or handed over).
    fn forget_clipboard(&mut self) {
        self.clip_ready = false;
        self.copy_gesture = None;
        self.clip_offered = None;
        self.remote_held = None;
        self.remote_files = None;
        self.offer = None;
        self.staged_ready = None;
        if let Some(mut d) = self.download.take() {
            d.cancel();
        }
    }

    fn pane_resized(&mut self, cx: &mut Context<Self>) {
        self.schedule_resize(cx);
    }

    /// Debounced: overlays and transient layout changes never resize the remote, only a settled pane size.
    fn schedule_resize(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.phase, Phase::Connected) || self.resize_unavailable {
            return;
        }
        self.resize_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RESIZE_DEBOUNCE).await;
            let _ = this.update(cx, |v, _| {
                let want = v.pane_size();
                if v.requested != want && matches!(v.phase, Phase::Connected) {
                    v.requested = want;
                    v.send(&[Command::Resize {
                        width: want.0,
                        height: want.1,
                        scale: 100,
                    }]);
                }
            });
        }));
    }

    /// Re-uploads the damaged tiles (all of them after a size change). Called from render, so at most once per
    /// rendered frame however many updates arrived.
    fn upload(&mut self) {
        let Some(cl) = &self.client else { return };
        let tiles = &mut self.tiles;
        let retired = &mut self.retired;
        let generation = &mut self.generation;
        cl.with_framebuffer(|fb| {
            let (w, h) = (fb.width(), fb.height());
            if w == 0 || h == 0 {
                return;
            }
            let damage = fb.take_damage();
            if fb.generation() != *generation || tiles.is_empty() {
                *generation = fb.generation();
                retired.extend(tiles.drain(..).map(|t| t.image));
                let mut y = 0;
                while y < h {
                    let th = TILE.min(h - y);
                    let mut x = 0;
                    while x < w {
                        let tw = TILE.min(w - x);
                        let rect = Rect { x, y, w: tw, h: th };
                        if let Some(image) = tile_image(fb, rect) {
                            tiles.push(Tile { rect, image });
                        }
                        x += tw;
                    }
                    y += th;
                }
                return;
            }
            if damage.is_empty() {
                return;
            }
            for t in tiles.iter_mut() {
                if (damage.is_full() || damage.rects().iter().any(|r| r.intersects(&t.rect)))
                    && let Some(image) = tile_image(fb, t.rect)
                {
                    retired.push(std::mem::replace(&mut t.image, image));
                }
            }
        });
    }

    fn remote_point(&self, pos: gpui::Point<Pixels>) -> Option<(u16, u16)> {
        if !matches!(self.phase, Phase::Connected) || self.remote.0 == 0 {
            return None;
        }
        let b = self.bounds.get();
        let fit = Fit::new(
            f32::from(b.size.width),
            f32::from(b.size.height),
            self.remote.0,
            self.remote.1,
        );
        Some(fit.to_remote(f32::from(pos.x - b.origin.x), f32::from(pos.y - b.origin.y)))
    }

    fn mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Over a card, a click on its background must not take the keyboard from the card's field (owner review
        // 2026-11-30: clicking a sign-in field seemed to do nothing). The desktop itself takes it on any click.
        if matches!(self.phase, Phase::Connected) || !self.focus.contains_focused(window, cx) {
            window.focus(&self.focus, cx);
        }
        let Some((x, y)) = self.remote_point(ev.position) else {
            return;
        };
        if !self.captured {
            // The first click takes the keyboard; it is also delivered (as in every remote desktop client).
            self.capture(window, cx);
        }
        self.last_input = Some(Instant::now());
        // A click can be a context-menu Copy.
        self.copy_gesture = Some(Instant::now());
        if let Some(b) = button_index(ev.button) {
            self.buttons |= 1 << b;
            self.send(&[
                Command::MouseMove { x, y },
                Command::MouseButton {
                    button: b,
                    down: true,
                },
            ]);
        }
        cx.stop_propagation();
    }

    fn mouse_up(&mut self, ev: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(b) = button_index(ev.button) else {
            return;
        };
        if self.buttons & (1 << b) == 0 {
            return;
        }
        self.buttons &= !(1 << b);
        let mut cmds = Vec::with_capacity(2);
        if let Some((x, y)) = self.remote_point(ev.position) {
            cmds.push(Command::MouseMove { x, y });
        }
        cmds.push(Command::MouseButton {
            button: b,
            down: false,
        });
        self.send(&cmds);
        cx.stop_propagation();
    }

    fn mouse_move(&mut self, ev: &MouseMoveEvent, _: &mut Window, _: &mut Context<Self>) {
        let Some((x, y)) = self.remote_point(ev.position) else {
            return;
        };
        // A release we never saw (it happened outside the pane): let go on the remote too.
        if self.buttons != 0 && ev.pressed_button.is_none() {
            let held = self.buttons;
            self.buttons = 0;
            for b in 0..5u8 {
                if held & (1 << b) != 0 {
                    self.send(&[Command::MouseButton {
                        button: b,
                        down: false,
                    }]);
                }
            }
        }
        self.send(&[Command::MouseMove { x, y }]);
    }

    fn scroll(&mut self, ev: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.remote_point(ev.position).is_none() {
            return;
        }
        let out = match ev.delta {
            ScrollDelta::Pixels(p) => self.wheel.scroll(f32::from(p.x), f32::from(p.y), false),
            ScrollDelta::Lines(p) => self.wheel.scroll(p.x, p.y, true),
        };
        self.send(&out);
        cx.stop_propagation();
    }

    fn key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = ev.keystroke.key.as_str();
        match &self.phase {
            Phase::Connected if !self.captured && key == "enter" => {
                self.capture(window, cx);
                cx.stop_propagation();
            }
            // Enter connects from the fields and checkboxes; a focused button presses itself on Enter (one press:
            // on a PROD host Connect needs two, never one Enter seen twice).
            Phase::Card
                if key == "enter"
                    && !matches!(
                        self.focused_card_stop(window, cx),
                        Some(CardStop::Connect | CardStop::SystemClient)
                    ) =>
            {
                self.connect(window, cx);
                cx.stop_propagation();
            }
            Phase::Connecting(_) if key == "escape" => {
                self.cancel(cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn key_up(&mut self, ev: &KeyUpEvent, window: &mut Window, _: &mut Context<Self>) {
        if !self.captured
            || self.marked.is_some()
            || !matches!(self.phase, Phase::Connected)
            || !self.focus.is_focused(window)
        {
            return;
        }
        let out = self
            .keyboard
            .key_up(&ev.keystroke.key, mods(&ev.keystroke.modifiers));
        self.send(&out);
    }

    /// Whether committed text goes to the remote now.
    fn takes_text(&self) -> bool {
        self.captured && matches!(self.phase, Phase::Connected)
    }

    fn modifiers_changed(
        &mut self,
        ev: &ModifiersChangedEvent,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        if self.captured && matches!(self.phase, Phase::Connected) {
            let out = self.keyboard.modifiers_changed(mods(&ev.modifiers));
            self.send(&out);
        }
    }
}

/// One tile as an image. The helper's alpha byte is forced opaque (remote pixels are never transparent).
fn tile_image(fb: &myxterm_rdp::Framebuffer, r: Rect) -> Option<Arc<RenderImage>> {
    let mut buf = vec![0u8; usize::from(r.w) * usize::from(r.h) * 4];
    fb.copy_rect(r, &mut buf).ok()?;
    for px in buf.as_chunks_mut::<4>().0 {
        px[3] = 0xFF;
    }
    let img = image::RgbaImage::from_raw(u32::from(r.w), u32::from(r.h), buf)?;
    Some(Arc::new(RenderImage::new([image::Frame::new(img)])))
}

fn stage_text(s: Stage) -> &'static str {
    match s {
        Stage::Connecting => "正在连接…",
        Stage::Tls => "Checking the server's certificate…",
        Stage::Authenticating => "Signing in (Network Level Authentication)…",
        Stage::Negotiating => "Setting up the desktop…",
        Stage::Redirecting => {
            "The server is handing the session over (same computer, one-time sign-in)…"
        }
    }
}

fn when(ts: Option<i64>) -> String {
    match ts.and_then(|t| jiff::Timestamp::from_second(t).ok()) {
        Some(t) => t.strftime("%Y-%m-%d").to_string(),
        None => "?".into(),
    }
}

impl RdpView {
    fn strip(&self, focused: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let spec = crate::terminal_view::strip_spec_remote(self.entry.environment.as_deref());
        let user = self.user.read(cx).text();
        let label = if user.trim().is_empty() {
            self.address()
        } else {
            format!("{}@{}", user.trim(), self.address())
        };
        // Connected: what the connection did (cross-checked by the Sequence), for the whole life of the tab.
        let (sec_text, sec_col, sec_warn) = match (&self.phase, self.policy) {
            (Phase::Connected, _) if self.nla && self.handovers > 0 => {
                ("NLA · handed over", color::OK, false)
            }
            (Phase::Connected, _) if self.nla => ("NLA", color::OK, false),
            (Phase::Connected, _) => ("TLS · no NLA", color::WARN, true),
            (_, NlaPolicy::Require) => ("NLA required", color::TEXT_TERTIARY, false),
            (_, NlaPolicy::Prefer) => ("NLA preferred", color::TEXT_TERTIARY, false),
        };
        let connected = matches!(self.phase, Phase::Connected);
        let kb = if !connected {
            None
        } else if self.captured {
            Some(format!("keyboard captured · {RELEASE_CHORD} releases"))
        } else {
            Some("click or press Enter to control".to_string())
        };
        div()
            .flex()
            .flex_col()
            .flex_none()
            .child(
                div()
                    .h(px(size::IDENTITY_STRIP))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .bg(c(if focused { color::RAISED } else { color::APP }))
                    .text_size(px(size::UI_SECONDARY))
                    .text_color(c(color::TEXT_SECONDARY))
                    .when_some(spec.0.clone(), |d, env| {
                        d.child(crate::workspace::env_plate(&env, true))
                    })
                    .child(
                        div()
                            .font_family(theme::MONO_FONT)
                            .text_color(c(if focused {
                                color::TEXT
                            } else {
                                color::TEXT_TERTIARY
                            }))
                            .child(label),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(c(color::TEXT_TERTIARY))
                            .child("RDP · built-in"),
                    )
                    .child(crate::workspace::plate(sec_text.into(), sec_col, sec_warn))
                    .when(self.resize_unavailable && connected, |d| {
                        d.child(
                            div()
                                .text_color(c(color::TEXT_TERTIARY))
                                .child(format!("{}×{} scaled", self.remote.0, self.remote.1)),
                        )
                    })
                    .child(div().flex_1())
                    .when_some(kb, |d, t| {
                        d.child(
                            div()
                                .text_color(c(if self.captured {
                                    color::ACCENT
                                } else {
                                    color::TEXT_TERTIARY
                                }))
                                .child(t),
                        )
                    })
                                        .when(connected && self.clip_files && self.clip_ready, |d| {
                        d.child(
                            strip_button("rdp-send-files", "Send files…")
                                .tooltip(crate::files_panel::tip(
                                    "Puts files on the remote clipboard; then paste them into a remote folder with \
                                     Ctrl+V. You can also drop files on the desktop, or copy them in Finder and \
                                     paste here. They are taken off again when you leave this tab.",
                                    &[],
                                ))
                                .on_click(cx.listener(|this, _, _, cx| this.send_files_dialog(cx))),
                        )
                    })
                    .when_some(self.saving, |d, (done, total)| {
                        let pct = (done * 100).checked_div(total).unwrap_or(100).min(100);
                        let verb = if self.dl_clipboard { "Copying" } else { "Saving" };
                        d.child(
                            strip_button("rdp-cancel-save", format!("{verb} {pct} % · Cancel"))
                                .on_click(cx.listener(|this, _, _, cx| this.cancel_download(cx))),
                        )
                    })
                    .when_some(
                        self.staged_ready
                            .as_ref()
                            .filter(|_| connected && self.saving.is_none())
                            .map(|p| p.len()),
                        |d, n| {
                            d.child(
                                strip_button(
                                    "rdp-put-staged",
                                    format!("Put {n} file{} on clipboard", if n == 1 { "" } else { "s" }),
                                )
                                .on_click(cx.listener(|this, _, _, cx| this.put_staged(cx))),
                            )
                        },
                    )
                    .when(
                        connected
                            && self.saving.is_none()
                            && self.staged_ready.is_none()
                            && self.remote_files.is_some(),
                        |d| {
                            d.child(
                                strip_button("rdp-copy-files", "Copy to clipboard")
                                    .tooltip(crate::files_panel::tip(
                                        "Copies the remote's files to your clipboard (up to 2 GB), ready to paste \
                                         in Finder or Explorer.",
                                        &[],
                                    ))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some((list, files)) = this.remote_files.clone() {
                                            this.copy_remote_files(list, &files, true, cx);
                                        }
                                    })),
                            )
                        },
                    )
                    .when_some(
                        self.remote_files
                            .as_ref()
                            .filter(|_| connected && self.saving.is_none())
                            .map(|(_, f)| f.len()),
                        |d, n| {
                            d.child(
                                strip_button(
                                    "rdp-save-files",
                                    format!("Save {n} remote file{}…", if n == 1 { "" } else { "s" }),
                                )
                                .tooltip(crate::files_panel::tip(
                                    "The remote copied files. Choose a folder to save them; nothing is downloaded \
                                     until you do. Existing files are never replaced.",
                                    &[],
                                ))
                                .on_click(cx.listener(|this, _, _, cx| this.save_remote_files(cx))),
                            )
                        },
                    )
                    .when(connected && self.remote_held.is_some(), |d| {
                        d.child(
                            strip_button("rdp-copy-remote", "Copy remote text")
                                .tooltip(crate::files_panel::tip(
                                    "The remote copied text while you weren't working in this pane, so it \
                                     wasn't put on your clipboard. Click to copy it.",
                                    &[],
                                ))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(t) = this.remote_held.take() {
                                        this.copy_remote(t.to_string(), cx);
                                        cx.notify();
                                    }
                                })),
                        )
                    })
                    .when(connected, |d| {
                        d.child(
                            strip_button("rdp-cad", "Ctrl+Alt+Del")
                                .tooltip(crate::files_panel::tip(
                                    "Sends Ctrl+Alt+Del to the remote computer. Clicking also releases the \
                                     keyboard: click the desktop or press Enter to control it again.",
                                    &[],
                                ))
                                .on_click(cx.listener(
                                |this, _, window, cx| {
                                    let out = this.keyboard.ctrl_alt_del();
                                    this.send(&out);
                                    window.focus(&this.focus, cx);
                                },
                            )),
                        )
                        .child(
                            strip_button("rdp-disconnect", "断开连接")
                                .on_click(cx.listener(|this, _, _, cx| this.disconnect(cx))),
                        )
                    }),
            )
            .child(match spec.1 {
                Some(col) => div()
                    .h(px(size::BAND))
                    .flex_none()
                    .bg(c(col))
                    .into_any_element(),
                None => crate::workspace::band(self.entry.environment.as_deref(), false)
                    .unwrap_or_else(|| div().h(px(size::BAND)).into_any_element()),
            })
            .when_some(self.notice.clone(), |d, (text, error)| {
                d.child(self.notice_row(text, error, cx))
            })
    }

    /// The pane's message line, under the strip and outside the remote's pixels (never a dialog, never moves
    /// focus). Announced as an alert (error) or a status.
    fn notice_row(&self, text: String, error: bool, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .id("rdp-notice")
            .role(if error { Role::Alert } else { Role::Status })
            .aria_label(text.clone())
            .flex_none()
            .min_h(px(24.0))
            .px_2()
            .py_1()
            .flex()
            .items_center()
            .gap_2()
            .bg(c(color::APP))
            .border_b_1()
            .border_color(c(color::BORDER))
            .text_size(px(size::UI_SECONDARY))
            .child(crate::assets::icon(
                if error { "warning" } else { "check" },
                12.0,
                if error { color::ERROR } else { color::OK },
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_color(c(if error { color::ERROR } else { color::TEXT }))
                    .child(text),
            )
            .child(
                strip_button("rdp-notice-dismiss", "关闭提示").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.notice = None;
                        cx.notify();
                    },
                )),
            )
            .into_any_element()
    }

    fn card_frame(&self, title: String, body: gpui::Div) -> gpui::Div {
        div()
            .w(px(460.0))
            .max_w_full()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .rounded(px(size::R_LG))
            .bg(c(color::SURFACE))
            .border_1()
            .border_color(c(if self.prod {
                color::PROD
            } else {
                color::BORDER
            }))
            .shadow(theme::elevation(2))
            .text_size(px(size::UI_TEXT))
            .text_color(c(color::TEXT))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(self.prod, |d| {
                        d.child(crate::workspace::plate("PROD".into(), color::PROD, true))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(14.0))
                            .child(title),
                    ),
            )
            .child(body)
    }

    fn note(text: impl Into<gpui::SharedString>, col: u32) -> gpui::Div {
        div()
            .text_size(px(size::UI_SECONDARY))
            .text_color(c(col))
            .child(text.into())
    }

    fn sign_in_card(&self, cx: &mut Context<Self>) -> gpui::Div {
        let mut body = div().flex().flex_col().gap_2();
        {
            body = body.child(self.user.clone());
            let refused = self.refused_credential().cloned();
            if let Some((_, _, cred_user)) = &refused {
                // The password was changed on the server: say so plainly, ask for the new one.
                let typed = self.user.read(cx).text();
                let who = cred_user.clone().unwrap_or(typed);
                body = body.child(Self::note(
                    myxterm_vault::remember::refused_text(&who),
                    color::WARN,
                ));
            }
            match self.credential.as_ref().filter(|_| refused.is_none()) {
                Some((_, label, _)) => {
                    let on = self.use_credential;
                    body = body.child(checkbox(
                        "rdp-use-cred",
                        &self.card_focus.use_credential,
                        on,
                        format!("Use the saved credential \u{201c}{label}\u{201d}"),
                        |this, _| this.use_credential = !this.use_credential,
                        cx,
                    ));
                    if on {
                        // Owner review 2026-11-30: a greyed field with no hint read as broken. Say how to type a
                        // password instead, and make the field itself the way there: a click unticks and focuses it.
                        body = body.child(
                            div()
                                .id("rdp-password-saved")
                                .h(px(30.0))
                                .px(px(10.0))
                                .flex()
                                .items_center()
                                .rounded(px(size::R_MD))
                                .border_1()
                                .border_color(c(color::CONTROL_BORDER))
                                .bg(c(color::APP))
                                .cursor_pointer()
                                .text_size(px(size::UI_SECONDARY))
                                .text_color(c(color::TEXT_TERTIARY))
                                .hover(|s| s.border_color(c(color::TEXT_TERTIARY)))
                                .child(SAVED_PASSWORD_HINT)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, window, cx| {
                                        this.use_credential = false;
                                        let h = this.password.read(cx).focus_handle(cx);
                                        window.focus(&h, cx);
                                        cx.stop_propagation();
                                        cx.notify();
                                    }),
                                ),
                        );
                    } else {
                        body = body.child(self.password.clone());
                    }
                }
                None => body = body.child(self.password.clone()),
            }
            if let Some((_, label, _)) = &refused {
                body = body.child(checkbox(
                    "rdp-update-saved",
                    // Shown in Remember's place, so it takes Remember's Tab stop.
                    &self.card_focus.remember,
                    self.update_saved,
                    format!(
                        "Update the saved password \u{201c}{label}\u{201d} in the {} (after a successful sign-in)",
                        crate::credentials_view::store_name()
                    ),
                    |this, _| this.update_saved = !this.update_saved,
                    cx,
                ));
                if let Some(n) = myxterm_vault::remember::shared_text(self.credential_users) {
                    body = body.child(Self::note(
                        format!("It is {n}: all of them sign in with the new password."),
                        color::TEXT_SECONDARY,
                    ));
                }
            } else if self.can_remember() {
                let on = self.remember;
                body = body.child(checkbox(
                    "rdp-remember",
                    &self.card_focus.remember,
                    on,
                    format!(
                        "Remember this password in the {} (after a successful sign-in)",
                        crate::credentials_view::store_name()
                    ),
                    |this, _| this.remember = !this.remember,
                    cx,
                ));
            }
            let stored = if self.use_credential && self.credential.is_some() {
                "The saved credential's password is released from the keychain for this connection only."
            } else if refused.is_some() && self.update_saved {
                "It replaces the saved password only if the sign-in succeeds (with NLA), never in the sessions file."
            } else if self.remember && self.can_remember() {
                "It is stored in the keychain only if the sign-in succeeds, never in the sessions file."
            } else {
                "It is not stored."
            };
            let how = match self.policy {
                NlaPolicy::Require => {
                    "The password goes only to this computer, inside Network Level Authentication, after its \
                     certificate is verified."
                }
                NlaPolicy::Prefer => {
                    "The password goes only to this computer after its certificate is verified, inside Network \
                     Level Authentication when the server offers it; a server without NLA gets it only after you \
                     agree for this host. Leave it empty to sign in on the server's own screen (servers without \
                     NLA)."
                }
            };
            if self.legacy_once {
                body = body.child(Self::note(
                    "The next connection uses legacy bitmap graphics (this time only).",
                    color::TEXT_SECONDARY,
                ));
            }
            body = body.child(Self::note(format!("{how} {stored}"), color::TEXT_TERTIARY));
            if self.prod {
                body = body.child(Self::note(
                    format!(
                        "PROD: the password is sent to the production host {}.",
                        self.address()
                    ),
                    color::PROD_TEXT,
                ));
            }
        }
        let tunnel = tab_supported(&self.entry).err();
        if let Some(t) = &tunnel {
            body = body.child(Self::note(t.clone(), color::WARN));
        }
        if let Some(e) = &self.card_error {
            body = body.child(Self::note(
                e.clone(),
                if self.armed.is_some() {
                    color::PROD_TEXT
                } else {
                    color::WARN
                },
            ));
        }
        // A tunnelled session never gets a Connect button here: it would dial the host directly (M4).
        body = body.child(
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .when(tunnel.is_none(), |d| {
                    d.child(
                        crate::workspace::Workspace::button("rdp-connect", "plug", "连接", true)
                            .track_focus(&self.card_focus.connect)
                            .on_click(cx.listener(|this, _, window, cx| this.connect(window, cx))),
                    )
                })
                .child(
                    self.system_client_button(cx)
                        .track_focus(&self.card_focus.system),
                ),
        );
        self.card_frame(format!("Remote Desktop · {}", self.address()), body)
    }

    fn system_client_button(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        self.system_client_button_styled(false, cx)
    }

    fn system_client_button_styled(
        &self,
        primary: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        crate::workspace::Workspace::button("rdp-system", "", "Open in system client", primary)
            .on_click(cx.listener(|this, _, _, cx| {
                cx.emit(RdpEvent::OpenInSystemClient(Box::new(this.entry.clone())))
            }))
    }

    fn cert_lines(info: &CertInfo) -> gpui::Div {
        let row = |k: &'static str, v: String| {
            div()
                .flex()
                .gap_2()
                .child(
                    div()
                        .w(px(84.0))
                        .flex_none()
                        .text_color(c(color::TEXT_TERTIARY))
                        .child(k),
                )
                .child(div().flex_1().min_w_0().child(v))
        };
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .text_size(px(size::UI_SECONDARY))
            .child(row("Subject", info.subject.clone()))
            .child(row("Issuer", info.issuer.clone()))
            .child(row(
                "Names",
                if info.sans.is_empty() {
                    "(none)".into()
                } else {
                    info.sans.join(", ")
                },
            ))
            .child(row(
                "Valid",
                format!("{} to {}", when(info.not_before), when(info.not_after)),
            ))
            .child(row("Why", info.error.clone()))
            .child(row("SHA-256", fingerprint_hex(&info.sha256)).font_family(theme::MONO_FONT))
    }

    fn trust_card(&self, info: &CertInfo, cx: &mut Context<Self>) -> gpui::Div {
        let body = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(Self::note(
                format!(
                    "This computer doesn't trust the certificate {} presented. Nothing was sent.",
                    self.address()
                ),
                color::TEXT_SECONDARY,
            ))
            .child(Self::cert_lines(info))
            .child(Self::note(
                "If you trust it, your password will be sent to this computer. Compare the fingerprint with \
                 the one its administrator sees (Remote Desktop certificate).",
                color::WARN,
            ))
            // No default button: Enter does nothing here (UI_SPEC §5).
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        crate::workspace::Workspace::button(
                            "rdp-trust",
                            "",
                            "Trust for this host and port",
                            false,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.trust(cx))),
                    )
                    .child(
                        crate::workspace::Workspace::button("rdp-trust-cancel", "", "取消", false)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.phase = Phase::Card;
                                cx.notify();
                            })),
                    ),
            );
        self.card_frame("Untrusted certificate".into(), body)
    }

    /// TLS without NLA, first time for this host or after NLA was seen (RDP_TLS_GFX_R1 A-1/A-2). No default button.
    fn tls_consent_card(
        &self,
        source: Source,
        downgrade: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let has_secret = source == Source::Credential || !self.password.read(cx).is_empty();
        let mut body = div().flex().flex_col().gap_2();
        if downgrade {
            body = body
                .child(Self::note(
                    format!(
                        "{} signed in with Network Level Authentication (NLA) before, and now asks for a sign-in \
                         without it (it selected TLS only). Nothing was sent.",
                        self.address()
                    ),
                    color::ERROR,
                ))
                .child(Self::note(
                    "If nothing was changed on that server on purpose, something on the network may be \
                     interfering: cancel. Continue only if you know the server was reconfigured.",
                    color::WARN,
                ));
        } else {
            body = body
                .child(Self::note(
                    format!(
                        "{} signs in without Network Level Authentication (NLA): it selected TLS only (xrdp, for \
                         example, works this way). Its certificate was verified. Nothing was sent.",
                        self.address()
                    ),
                    color::TEXT_SECONDARY,
                ))
                .child(Self::note(
                    "Without NLA the password is protected only by that certificate: whoever holds it receives \
                     the password. MyXterm asks once for this host and port.",
                    color::WARN,
                ));
        }
        if self.prod {
            body = body.child(Self::note(
                format!("PROD: {} is a production host.", self.address()),
                color::PROD_TEXT,
            ));
        }
        let go = if downgrade {
            "Continue without NLA anyway"
        } else {
            "Continue without NLA"
        };
        let mut buttons = div().flex().flex_wrap().gap_2();
        if has_secret {
            buttons = buttons
                .child(
                    crate::workspace::Workspace::button(
                        "rdp-tls-send",
                        "",
                        if downgrade {
                            "Continue anyway: sign in with the password"
                        } else {
                            "Sign in without NLA with the password"
                        },
                        false,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.accept_tls(true, cx))),
                )
                .child(
                    crate::workspace::Workspace::button(
                        "rdp-tls-screen",
                        "",
                        "Use the server's sign-in screen",
                        false,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.accept_tls(false, cx))),
                );
        } else {
            buttons = buttons.child(
                crate::workspace::Workspace::button("rdp-tls-screen", "", go, false)
                    .on_click(cx.listener(|this, _, _, cx| this.accept_tls(false, cx))),
            );
        }
        buttons = buttons.child(
            crate::workspace::Workspace::button("rdp-tls-cancel", "", "取消", false)
                .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
        );
        let title = if downgrade {
            "This server used NLA before"
        } else {
            "No Network Level Authentication"
        };
        self.card_frame(title.into(), body.child(buttons))
    }

    fn changed_card(
        &self,
        pinned: &[u8; 32],
        presented: &CertInfo,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let file = pins_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "cert_pins.txt".into());
        let body = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(Self::note(
                format!(
                    "The certificate of {} is not the one you trusted. MyXterm stopped before sending anything.",
                    self.address()
                ),
                color::ERROR,
            ))
            .child(
                Self::note(format!("Trusted:   {}", fingerprint_hex(pinned)), color::TEXT_SECONDARY)
                    .font_family(theme::MONO_FONT),
            )
            .child(Self::cert_lines(presented))
            .child(Self::note(
                format!(
                    "If the server's certificate was replaced on purpose, remove the line \u{201c}rdp {}\u{201d} \
                     from {file} and connect again.",
                    self.address().to_ascii_lowercase()
                ),
                color::TEXT_TERTIARY,
            ))
            .child(
                crate::workspace::Workspace::button("rdp-changed-back", "", "返回", false).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.phase = Phase::Card;
                        cx.notify();
                    }),
                ),
            );
        self.card_frame("Certificate changed".into(), body)
    }

    fn connecting_card(&self, s: Stage, cx: &mut Context<Self>) -> gpui::Div {
        let body = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(Self::note(stage_text(s), color::TEXT_SECONDARY))
            .child(
                crate::workspace::Workspace::button("rdp-cancel", "", "取消", false)
                    .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
            );
        self.card_frame(format!("Remote Desktop · {}", self.address()), body)
    }

    fn ended_card(
        &self,
        text: &str,
        error: bool,
        summary: Option<&str>,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let col = if error {
            color::ERROR
        } else {
            color::TEXT_SECONDARY
        };
        let mut body = div().flex().flex_col().gap_2();
        body = match summary {
            None => body.child(Self::note(text.to_string(), col)),
            Some(s) => {
                let open = self.details_open;
                body.child(Self::note(s.to_string(), col))
                    .child(
                        crate::workspace::focusable(div().id("rdp-details"))
                            .role(Role::Button)
                            .aria_label(if open { "Hide details" } else { "详情" })
                            .aria_expanded(open)
                            .flex()
                            .items_center()
                            .gap_1()
                            .w_full()
                            .rounded(px(size::R_SM))
                            .cursor_pointer()
                            .text_size(px(size::UI_SECONDARY))
                            .text_color(c(color::TEXT_SECONDARY))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.details_open = !this.details_open;
                                cx.notify();
                            }))
                            .child(if open {
                                "\u{25be} Details"
                            } else {
                                "\u{25b8} Details"
                            }),
                    )
                    .when(open, |d| {
                        d.child(Self::note(text.to_string(), color::TEXT_TERTIARY))
                    })
            }
        };
        // A server that needs what the tab can't do (the graphics pipeline): the system client is the way forward.
        let system_first = self.ended_system_first;
        let reconnect = crate::workspace::Workspace::button(
            "rdp-reconnect",
            "refresh",
            "重新连接",
            !system_first,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            // Back to the card: credentials are asked again (none were kept).
            this.phase = Phase::Card;
            this.card_error = None;
            this.focus_field = true;
            cx.notify();
        }));
        let system = self.system_client_button_styled(system_first, cx);
        let legacy = self.ended_legacy_offer.then(|| {
            crate::workspace::Workspace::button(
                "rdp-reconnect-legacy",
                "refresh",
                "Reconnect with legacy graphics",
                false,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                // An explicit, one-time choice; the session setting stays as it is.
                this.legacy_once = true;
                this.phase = Phase::Card;
                this.card_error = None;
                this.focus_field = true;
                cx.notify();
            }))
        });
        let body = body.child(
            if system_first {
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(system)
                    .child(reconnect)
            } else {
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(reconnect)
                    .child(system)
            }
            .children(legacy),
        );
        self.card_frame(format!("Remote Desktop · {}", self.address()), body)
    }
}

fn strip_button(
    id: &'static str,
    label: impl Into<gpui::SharedString>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(18.0))
        .px_2()
        .flex()
        .items_center()
        .rounded(px(size::R_SM))
        .cursor_pointer()
        .border_1()
        .border_color(c(color::BORDER))
        .hover(|s| s.bg(c(color::HOVER)))
        .text_size(px(11.0))
        .text_color(c(color::TEXT))
        .child(label.into())
}

impl Render for RdpView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for img in self.retired.drain(..) {
            let _ = window.drop_image(img);
        }
        if std::mem::take(&mut self.focus_field) {
            self.focus_card_field(window, cx);
        }
        let connected = matches!(self.phase, Phase::Connected);
        if connected && self.visible {
            self.upload();
        }
        let focused = self.focus.contains_focused(window, cx);
        let tiles: Vec<(Rect, Arc<RenderImage>)> = if connected {
            self.tiles
                .iter()
                .map(|t| (t.rect, t.image.clone()))
                .collect()
        } else {
            Vec::new()
        };
        let remote = self.remote;
        let bounds_cell = self.bounds.clone();
        let weak = cx.weak_entity();
        let input_entity = cx.entity();
        let input_focus = self.focus.clone();
        let surface = canvas(
            move |bounds, _window, cx| {
                let old = bounds_cell.replace(bounds);
                if old.size != bounds.size {
                    let weak = weak.clone();
                    cx.defer(move |cx| {
                        let _ = weak.update(cx, |v, cx| v.pane_resized(cx));
                    });
                }
            },
            move |bounds, _, window, cx| {
                // Committed text (typing, IME, dictation) reaches the pane only through the OS text-input system.
                window.handle_input(
                    &input_focus,
                    ElementInputHandler::new(bounds, input_entity),
                    cx,
                );
                if remote.0 == 0 || remote.1 == 0 {
                    return;
                }
                let fit = Fit::new(
                    f32::from(bounds.size.width),
                    f32::from(bounds.size.height),
                    remote.0,
                    remote.1,
                );
                let scale = fit.w / f32::from(remote.0);
                for (r, img) in tiles {
                    let origin = point(
                        bounds.origin.x + px(fit.x + f32::from(r.x) * scale),
                        bounds.origin.y + px(fit.y + f32::from(r.y) * scale),
                    );
                    let tb = Bounds {
                        origin,
                        size: gsize(px(f32::from(r.w) * scale), px(f32::from(r.h) * scale)),
                    };
                    let _ = window.paint_image(tb, tb, Corners::default(), img, 0, false);
                }
            },
        )
        .absolute()
        .size_full();

        let overlay = match &self.phase {
            Phase::Connected => None,
            Phase::Card => Some(self.sign_in_card(cx)),
            Phase::Connecting(s) => Some(self.connecting_card(*s, cx)),
            Phase::Trust(info) => Some(self.trust_card(info, cx)),
            Phase::TlsConsent {
                source, downgrade, ..
            } => Some(self.tls_consent_card(*source, *downgrade, cx)),
            Phase::Changed { pinned, presented } => Some(self.changed_card(pinned, presented, cx)),
            Phase::Ended {
                text,
                error,
                summary,
            } => Some(self.ended_card(text, *error, summary.as_deref(), cx)),
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.strip(focused, cx))
            .child(
                div()
                    .id("rdp-desktop")
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .overflow_hidden()
                    .bg(c(if connected { 0x000000 } else { color::TERMINAL }))
                    .track_focus(&self.focus)
                    .key_context("RemoteDesktop")
                    .on_drop(cx.listener(|this, paths: &gpui::ExternalPaths, _, cx| {
                        this.offer_paths(paths.paths().to_vec(), cx);
                    }))
                    .capture_key_down(cx.listener(Self::card_key_capture))
                    .on_key_down(cx.listener(Self::key_down))
                    .on_key_up(cx.listener(Self::key_up))
                    // On a checkbox, a button or the pane itself Tab arrives as the workspace's FocusNextControl /
                    // FocusPrevControl, which would walk the whole window: the sign-in card keeps its own order.
                    .on_action(
                        cx.listener(|this, _: &crate::FocusNextControl, window, cx| {
                            this.tab_action(false, window, cx)
                        }),
                    )
                    .on_action(
                        cx.listener(|this, _: &crate::FocusPrevControl, window, cx| {
                            this.tab_action(true, window, cx)
                        }),
                    )
                    .on_modifiers_changed(cx.listener(Self::modifiers_changed))
                    .on_any_mouse_down(cx.listener(Self::mouse_down))
                    .capture_any_mouse_up(cx.listener(Self::mouse_up))
                    .on_mouse_move(cx.listener(Self::mouse_move))
                    .on_scroll(cx.listener(Self::scroll))
                    .when(connected, |d| d.cursor_default())
                    .child(surface)
                    .when_some(overlay, |d, card| {
                        d.child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .p_4()
                                .child(card),
                        )
                    }),
            )
    }
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// OS text input while the keyboard is captured: committed text goes to the remote as Unicode; pre-edit text is
/// held (not drawn over the remote's pixels) until the input method commits it.
impl EntityInputHandler for RdpView {
    fn text_for_range(
        &mut self,
        range: std::ops::Range<usize>,
        adjusted_range: &mut Option<std::ops::Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let units: Vec<u16> = self
            .marked
            .as_deref()
            .unwrap_or("")
            .encode_utf16()
            .collect();
        let end = range.end.min(units.len());
        let start = range.start.min(end);
        adjusted_range.replace(start..end);
        Some(String::from_utf16_lossy(&units[start..end]))
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let len = self.marked.as_deref().map_or(0, utf16_len);
        Some(UTF16Selection {
            range: len..len,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<std::ops::Range<usize>> {
        self.marked.as_deref().map(|m| 0..utf16_len(m))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        if self.marked.take().is_some() {
            self.keyboard.composition_changed();
        }
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<std::ops::Range<usize>>,
        text: &str,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        if self.marked.take().is_some() {
            // The commit's own key (Enter, Space...) went to the input method, not to the pane.
            self.keyboard.composition_changed();
        }
        if !self.takes_text() || !self.focus.is_focused(window) {
            return;
        }
        let out = self.keyboard.text(text);
        if !out.is_empty() {
            self.last_input = Some(Instant::now());
        }
        self.send(&out);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<std::ops::Range<usize>>,
        new_text: &str,
        _: Option<std::ops::Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        if !self.takes_text() {
            return;
        }
        self.keyboard.composition_changed();
        self.marked = (!new_text.is_empty()).then(|| new_text.to_string());
    }

    fn bounds_for_range(
        &mut self,
        _: std::ops::Range<usize>,
        element_bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // The candidate window opens at the desktop's top-left corner (the remote caret is unknown).
        Some(Bounds::new(element_bounds.origin, gsize(px(1.0), px(20.0))))
    }

    fn character_index_for_point(
        &mut self,
        _: gpui::Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }

    fn accepts_text_input(&self, _: &mut Window, _: &mut Context<Self>) -> bool {
        self.takes_text()
    }
}

#[cfg(test)]
mod tests {
    use super::{RemoteCopy, clipboard_chord, is_paste, remote_copy};
    use myxterm_rdp::input::Mods;
    use std::time::Duration;

    fn m(control: bool, alt: bool, shift: bool, platform: bool) -> Mods {
        Mods {
            control,
            alt,
            shift,
            platform,
        }
    }

    /// BUG-070: a Disconnect while a paste is still waiting to be typed kills the helper instead of queueing a
    /// request behind the paste; without a backlog the helper is asked (and watched by the client).
    #[test]
    fn disconnect_never_waits_behind_input() {
        use super::{Hangup, hangup_for};
        assert_eq!(hangup_for(true, true, 0), Hangup::Clean);
        assert_eq!(hangup_for(true, true, 1), Hangup::Kill);
        assert_eq!(hangup_for(true, true, 60_000), Hangup::Kill);
        // Still connecting: stopped at once, whatever waits.
        assert_eq!(hangup_for(false, true, 0), Hangup::Abandon);
        assert_eq!(hangup_for(false, true, 9), Hangup::Abandon);
        assert_eq!(hangup_for(true, false, 9), Hangup::Nothing);
        assert_eq!(hangup_for(false, false, 0), Hangup::Nothing);
        // The outbox is dropped before the keyboard is let go and before the helper is told.
        let src = include_str!("rdp_view.rs");
        let body = src
            .split("pub(crate) fn disconnect(&mut self, cx: &mut Context<Self>) {")
            .nth(1)
            .and_then(|s| s.split("\n    }\n").next())
            .expect("disconnect()");
        let clear = body
            .find("self.outbox.clear();")
            .expect("clears the outbox");
        assert!(clear < body.find("self.release_keyboard(cx);").unwrap());
        assert!(clear < body.find("cl.disconnect();").unwrap());
    }

    /// BUG-068: a pin file that can't be read, or a damaged line that may have been this host's pin, is an error
    /// for the card, never "nothing pinned"; a missing file is first use.
    #[test]
    fn an_unreadable_pin_file_is_never_no_pin() {
        use super::pin_in;
        let dir = std::env::temp_dir().join(format!("myxterm-rdp-pins-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cert_pins.txt");
        // First use: no file yet.
        assert_eq!(pin_in(&file, "192.0.2.10", 3389), Ok(None));
        let fp = myxterm_tlstrust::fingerprint_hex(&[7; 32]);
        std::fs::write(&file, format!("rdp 192.0.2.10:3389 {fp}\n")).unwrap();
        assert_eq!(pin_in(&file, "192.0.2.10", 3389), Ok(Some([7; 32])));
        assert_eq!(pin_in(&file, "192.0.2.11", 3389), Ok(None));
        // The host's line lost its last characters (a torn write, a bad edit).
        std::fs::write(
            &file,
            format!("rdp 192.0.2.10:3389 {}\n", &fp[..fp.len() - 3]),
        )
        .unwrap();
        let e = pin_in(&file, "192.0.2.10", 3389).unwrap_err();
        assert!(e.contains("Line 1") && e.contains("192.0.2.10:3389"), "{e}");
        assert!(e.contains("Nothing was sent"), "{e}");
        assert_eq!(pin_in(&file, "192.0.2.11", 3389), Ok(None));
        // Bytes that aren't text: nobody's pin can be told apart, pinned hosts are still held to their pin.
        let mut bytes = format!("rdp 192.0.2.10:3389 {fp}\n").into_bytes();
        bytes.extend_from_slice(b"\xff\xfe\x00garbage\n");
        std::fs::write(&file, bytes).unwrap();
        assert_eq!(pin_in(&file, "192.0.2.10", 3389), Ok(Some([7; 32])));
        assert!(pin_in(&file, "192.0.2.11", 3389).is_err());
        // The file itself can't be read (a folder in its place).
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        let e = pin_in(&file, "192.0.2.10", 3389).unwrap_err();
        assert!(
            e.contains("can't read") && e.contains("nothing was sent"),
            "{e}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
        // connect() asks before the PROD arm, the engine and anything else, and stops on an error.
        let src = include_str!("rdp_view.rs");
        let body = src
            .split("fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {")
            .nth(1)
            .expect("connect()");
        let pin = body.find("stored_pin(&self.host, self.port)").unwrap();
        assert!(pin < body.find("myxterm_rdp::engine_path()").unwrap());
        assert!(pin < body.find("Client::spawn(").unwrap());
    }

    fn rdp(id: &str, host: &str, port: Option<u16>, user: Option<&str>) -> myxterm_sessions::Entry {
        myxterm_sessions::Entry {
            id: id.into(),
            name: id.into(),
            kind: myxterm_sessions::Kind::Rdp,
            host: host.into(),
            port,
            user: user.map(Into::into),
            ..Default::default()
        }
    }

    /// RC1: two saved sessions on one host with different ports (xrdp on 3390, Windows on 3389). Opening either finds
    /// only its own tab; a tab is never found by host alone, and an edit of the port or user means a new tab.
    #[test]
    fn a_tab_is_found_by_session_and_whole_endpoint_never_by_host() {
        use super::{Endpoint, find_tab};
        let xrdp = rdp("s-xrdp", "lab.example", Some(3390), Some("me"));
        let win = rdp("s-win", "lab.example", None, Some("me"));
        let (ex, ew) = (Endpoint::of(&xrdp), Endpoint::of(&win));
        assert_ne!(ex, ew);
        assert_eq!(ew.port, 3389);
        let tabs = [(Some("s-xrdp"), &ex), (None, &ew)];
        assert_eq!(find_tab(tabs, "s-xrdp", &ex), Some(0));
        // Only the xrdp tab is open: the Windows session opens its own tab, it isn't sent to the xrdp one.
        assert_eq!(find_tab([(Some("s-xrdp"), &ex)], "s-win", &ew), None);
        // The tab without a saved session at the same endpoint isn't the saved one either.
        assert_eq!(find_tab(tabs, "s-win", &ew), None);
        let both = [(Some("s-xrdp"), &ex), (Some("s-win"), &ew)];
        assert_eq!(find_tab(both, "s-win", &ew), Some(1));
        assert_eq!(find_tab(both, "s-xrdp", &ex), Some(0));
        // The same session edited to another port or user: its old tab isn't reused.
        let moved = Endpoint::of(&rdp("s-xrdp", "lab.example", Some(3391), Some("me")));
        assert_eq!(find_tab(both, "s-xrdp", &moved), None);
        let other_user = Endpoint::of(&rdp("s-xrdp", "lab.example", Some(3390), Some("admin")));
        assert_eq!(find_tab(both, "s-xrdp", &other_user), None);
        // Host case, IPv6 brackets, spaces and user case don't make a different endpoint.
        assert_eq!(
            Endpoint::of(&rdp("a", " LAB.example ", Some(3390), Some("ME"))),
            ex
        );
        assert_eq!(
            Endpoint::of(&rdp("a", "[fd00::1]", None, None)),
            Endpoint::of(&rdp("a", "fd00::1", Some(3389), Some(" ")))
        );
        // Tab titles name the port only while another tab is on the same host at another port.
        assert_eq!(super::tab_title("Lab xrdp", &ex, [&ew]), "Lab xrdp :3390");
        assert_eq!(
            super::tab_title("Lab Windows", &ew, [&ex]),
            "Lab Windows :3389"
        );
        assert_eq!(super::tab_title("Lab xrdp", &ex, []), "Lab xrdp");
        let elsewhere = Endpoint::of(&rdp("b", "other.example", Some(3391), None));
        assert_eq!(super::tab_title("Lab xrdp", &ex, [&elsewhere]), "Lab xrdp");
        // An unsaved session (no id) never matches a tab.
        assert_eq!(find_tab([(Some(""), &ex)], "", &ex), None);
    }

    #[test]
    fn remote_text_reaches_the_clipboard_only_right_after_input_in_the_pane() {
        let recent = Some(Duration::from_millis(500));
        assert_eq!(remote_copy(true, recent), RemoteCopy::Write);
        assert_eq!(
            remote_copy(false, recent),
            RemoteCopy::Hold,
            "pane not focused"
        );
        assert_eq!(remote_copy(true, None), RemoteCopy::Hold, "no input yet");
        assert_eq!(
            remote_copy(true, Some(Duration::from_secs(10))),
            RemoteCopy::Hold,
            "a remote copying on its own"
        );
    }

    #[test]
    fn cmd_c_x_v_go_as_ctrl_on_macos_only() {
        let cmd = m(false, false, false, true);
        assert_eq!(
            clipboard_chord("v", cmd, true),
            m(true, false, false, false)
        );
        assert_eq!(
            clipboard_chord("c", cmd, true),
            m(true, false, false, false)
        );
        assert_eq!(
            clipboard_chord("x", m(false, false, true, true), true),
            m(true, false, true, false)
        );
        assert_eq!(
            clipboard_chord("v", cmd, false),
            cmd,
            "elsewhere Super+V stays"
        );
        assert_eq!(
            clipboard_chord("r", cmd, true),
            cmd,
            "other chords unchanged"
        );
        assert_eq!(
            clipboard_chord("v", m(false, true, false, true), true),
            m(false, true, false, true)
        );
    }

    #[test]
    fn copy_gestures_are_ctrl_c_x_and_ctrl_insert_only() {
        use super::is_copy;
        assert!(is_copy("c", m(true, false, false, false)));
        assert!(is_copy("x", m(true, false, false, false)));
        assert!(is_copy("insert", m(true, false, false, false)));
        assert!(!is_copy("c", m(false, false, false, false)), "typing c");
        assert!(!is_copy("v", m(true, false, false, false)), "paste");
        assert!(
            !is_copy("c", m(true, true, false, false)),
            "AltGr+C is a character"
        );
        assert!(
            !is_copy("c", m(false, false, false, true)),
            "Super+C (not mapped)"
        );
    }

    #[test]
    fn paste_is_ctrl_v_or_shift_insert() {
        assert!(is_paste("v", m(true, false, false, false)));
        assert!(
            is_paste("v", m(true, false, true, false)),
            "Ctrl+Shift+V (terminals)"
        );
        assert!(is_paste("insert", m(false, false, true, false)));
        assert!(!is_paste("v", m(false, false, false, false)));
        assert!(
            !is_paste("v", m(true, true, false, false)),
            "AltGr+V is a character"
        );
        assert!(
            !is_paste("v", m(false, false, false, true)),
            "Super+V is the remote's clipboard history"
        );
    }

    use super::*;

    /// BUG-055: the remembered credential's label doesn't repeat "RDP".
    #[test]
    fn credential_label_does_not_double_rdp() {
        assert_eq!(credential_label("RDP 203.0.113.5"), "RDP 203.0.113.5");
        assert_eq!(credential_label("rdp-jump"), "rdp-jump");
        assert_eq!(credential_label("RDP"), "RDP");
        assert_eq!(credential_label("win-jump"), "RDP win-jump");
        assert_eq!(credential_label("rdpgw01"), "RDP rdpgw01");
        assert_eq!(credential_label("  db host "), "RDP db host");
    }

    /// BUG-054: an NLA server with nothing typed brings back the sign-in card (with its fields) instead of an ended
    /// card without them, and the field to type next gets the cursor; Reconnect focuses it too.
    #[test]
    fn nla_without_a_password_keeps_the_sign_in_fields() {
        let src = include_str!("rdp_view.rs");
        let req = &src[src.find("fn password_requested(").unwrap()..];
        let req = &req[..req.find("\n    }\n").unwrap()];
        assert!(req.contains("self.back_to_card(Some(NLA_NEEDS_CREDENTIALS.into()), cx)"));
        assert!(!req.contains("vault_failed"));
        let back = &src[src.find("fn back_to_card(").unwrap()..];
        let back = &back[..back.find("\n    }\n").unwrap()];
        assert!(back.contains("self.phase = Phase::Card;"));
        assert!(back.contains("self.focus_field = true;"));
        let render = &src[src.find("fn render(&mut self, window").unwrap()..];
        let render = &render[..render.find("\n    }\n").unwrap()];
        assert!(render.contains("if std::mem::take(&mut self.focus_field) {"));
        let ended = &src[src.find("\"rdp-reconnect\",").unwrap()..];
        let ended = &ended[..ended.find("let body = body.child(").unwrap()];
        assert_eq!(
            ended.matches("this.focus_field = true;").count(),
            2,
            "both Reconnect buttons"
        );
        assert!(NLA_NEEDS_CREDENTIALS.contains("Nothing was sent."));
    }

    /// BUG-053, BUG-082: Tab and Shift+Tab walk every control of the sign-in card in screen order and wrap inside
    /// it; with the saved credential ticked there is no password field, and a tunnelled session has no Connect.
    #[test]
    fn tab_walks_the_sign_in_card_in_screen_order() {
        use CardStop::{Connect, Password, Remember, SystemClient, UseCredential, User};
        let plain = CardShape {
            credential: false,
            password: true,
            remember: true,
            connect: true,
        };
        let stops = card_stops(plain);
        assert_eq!(stops, [User, Password, Remember, Connect, SystemClient]);
        assert_eq!(card_tab(&stops, Some(User), false), Some(Password));
        assert_eq!(card_tab(&stops, Some(Password), false), Some(Remember));
        assert_eq!(card_tab(&stops, Some(Remember), false), Some(Connect));
        assert_eq!(card_tab(&stops, Some(Connect), false), Some(SystemClient));
        assert_eq!(card_tab(&stops, Some(SystemClient), false), Some(User));
        assert_eq!(card_tab(&stops, Some(User), true), Some(SystemClient));
        assert_eq!(card_tab(&stops, Some(Password), true), Some(User));
        // From the pane itself: Tab starts at the top, Shift+Tab at the bottom.
        assert_eq!(card_tab(&stops, None, false), Some(User));
        assert_eq!(card_tab(&stops, None, true), Some(SystemClient));
        let saved = card_stops(CardShape {
            credential: true,
            password: false,
            remember: false,
            connect: true,
        });
        assert_eq!(saved, [User, UseCredential, Connect, SystemClient]);
        let typed = card_stops(CardShape {
            credential: true,
            password: true,
            remember: true,
            connect: true,
        });
        assert_eq!(
            typed,
            [
                User,
                UseCredential,
                Password,
                Remember,
                Connect,
                SystemClient
            ]
        );
        let tunnelled = card_stops(CardShape {
            credential: false,
            password: true,
            remember: false,
            connect: false,
        });
        assert_eq!(tunnelled, [User, Password, SystemClient]);
        let g = |control, alt, platform| gpui::Modifiers {
            control,
            alt,
            platform,
            shift: true,
            ..Default::default()
        };
        assert!(plain_tab(&g(false, false, false)));
        assert!(!plain_tab(&g(true, false, false)));
        assert!(!plain_tab(&g(false, true, false)));
        assert!(!plain_tab(&g(false, false, true)));
    }

    /// Owner review 2026-11-30: with the saved credential ticked, the password's place says how to type one, and a
    /// click there unticks and focuses the field; a click on a card never takes the keyboard from its field.
    #[test]
    fn saved_credential_explains_the_password_field_and_cards_keep_field_focus() {
        let src = include_str!("rdp_view.rs");
        let card = &src[src.find("fn sign_in_card(").unwrap()..];
        let card = &card[..card.find("\n    fn ").unwrap()];
        assert!(card.contains("SAVED_PASSWORD_HINT"));
        assert!(card.contains("this.use_credential = false;"));
        assert!(SAVED_PASSWORD_HINT.contains("type a password"));
        let down = &src[src.find("fn mouse_down(").unwrap()..];
        let down = &down[..down.find("\n    }\n").unwrap()];
        assert!(down.contains(
            "matches!(self.phase, Phase::Connected) || !self.focus.contains_focused(window, cx)"
        ));
    }

    #[test]
    fn remember_reports_success_and_failure_in_the_pane() {
        let ok: Result<(String, String), String> = Ok(("id-1".into(), "RDP win-lab".into()));
        assert_eq!(
            remember_notice(&ok, true),
            (
                "Saved as credential \u{201c}RDP win-lab\u{201d}".to_string(),
                false
            )
        );
        // The owner's case: macOS "Keychain Not Found" (a redirected HOME). Visible, an error, still connected.
        let err: Result<(String, String), String> =
            Err("The specified keychain could not be found.".into());
        let (text, error) = remember_notice(&err, true);
        assert!(error);
        assert_eq!(
            text,
            "Couldn't save the password: The specified keychain could not be found; you're connected anyway"
        );
        // Already disconnected when the write failed: no claim about being connected.
        let (text, _) = remember_notice(&err, false);
        assert!(!text.contains("connected anyway"), "{text}");
        let (text, _) = remember_notice(&Err("  ".into()), true);
        assert!(text.contains("unknown error"), "{text}");
    }

    #[test]
    fn a_failed_remember_write_is_never_retried() {
        // The held password is consumed by the one write: nothing is left to retry with.
        let mut pending = held("hunter2");
        let connected = Update::Event(Event::Connected {
            nla: true,
            width: 1024,
            height: 768,
        });
        let mut writes = 0;
        let first = settle(&mut pending, &connected, |p| {
            writes += 1;
            p
        });
        assert!(first.is_some());
        assert!(pending.is_none());
        assert!(settle(&mut pending, &connected, |_| writes += 1).is_none());
        assert_eq!(writes, 1);
    }

    #[test]
    fn domains_split_only_on_backslash() {
        assert_eq!(split_domain("LAB\\alice"), ("LAB".into(), "alice".into()));
        assert_eq!(
            split_domain("alice@lab.example"),
            (String::new(), "alice@lab.example".into())
        );
        assert_eq!(split_domain("alice"), (String::new(), "alice".into()));
        assert_eq!(split_domain("\\alice"), (String::new(), "\\alice".into()));
    }

    #[test]
    fn release_chord_is_never_ctrl_alt() {
        let mut k = Keystroke::parse(if cfg!(target_os = "macos") {
            "cmd-;"
        } else {
            "ctrl-shift-space"
        })
        .unwrap();
        assert!(is_release_chord(&k));
        k.modifiers.alt = true;
        assert!(!is_release_chord(&k));
        assert!(!is_release_chord(
            &Keystroke::parse("ctrl-alt-space").unwrap()
        ));
    }

    fn held(pw: &str) -> Option<PendingRemember> {
        Some(PendingRemember {
            username: "LAB\\alice".into(),
            password: Zeroizing::new(pw.into()),
            update: None,
        })
    }

    /// "Update the saved password": after the NLA sign-in the refused credential gets the new secret in place: same
    /// id, no second credential, the sessions file untouched. A failed sign-in never reaches the store.
    #[test]
    fn an_update_replaces_the_refused_credential_in_place() {
        let dir = tmp("update");
        let secrets = std::sync::Arc::new(myxterm_vault::MemoryStore::new());
        let mut vault =
            myxterm_vault::CredentialStore::load(dir.join("credentials.toml"), secrets.clone())
                .unwrap();
        let (id, label) = save_rdp_credential(
            &mut vault,
            "win-lab",
            "win01.lab.example",
            "LAB\\alice",
            "old-pw",
        )
        .unwrap();
        vault.mark_rejected(&id);
        let p = PendingRemember {
            username: "LAB\\alice".into(),
            password: Zeroizing::new("new-pw-9".into()),
            update: Some((id.clone(), label.clone())),
        };
        // Failure outcomes wipe it before any store is touched.
        let mut pending = Some(p);
        let failed = Update::Event(Event::Failed {
            kind: myxterm_rdp::FailKind::Authentication,
            phase: myxterm_rdp::FailPhase::CredSsp,
            message: "logon failure".into(),
        });
        assert!(settle(&mut pending, &failed, |_| ()).is_none());
        assert!(pending.is_none());
        assert_eq!(vault.list().len(), 1);
        // Success: same id, new secret, rejected mark gone, still one credential.
        let p = PendingRemember {
            username: "LAB\\alice".into(),
            password: Zeroizing::new("new-pw-9".into()),
            update: Some((id.clone(), label.clone())),
        };
        let (same, l) = save_held(&mut vault, "win-lab", "win01.lab.example", &p).unwrap();
        assert_eq!((same.as_str(), l.as_str()), (id.as_str(), "RDP win-lab"));
        assert_eq!(vault.list().len(), 1, "no duplicate credential");
        assert!(!vault.is_rejected(&id));
        let rel = vault.release_for_host(&id, "win01.lab.example").unwrap();
        assert_eq!(rel.secret.expose(), b"new-pw-9");
        // A credential that is gone is an error, never a new one.
        let gone = PendingRemember {
            username: String::new(),
            password: Zeroizing::new("x".into()),
            update: Some(("c-gone".into(), "x".into())),
        };
        assert!(save_held(&mut vault, "win-lab", "win01.lab.example", &gone).is_err());
        assert_eq!(vault.list().len(), 1);
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "myxterm-rdp-remember-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_remembered_password_is_stored_only_after_a_successful_nla_sign_in() {
        use myxterm_tlstrust::CertInfo;
        let cert = CertInfo {
            subject: String::new(),
            issuer: String::new(),
            sans: vec![],
            not_before: None,
            not_after: None,
            sha256: [0; 32],
            error: String::new(),
        };
        let failures: Vec<Vec<Update>> = vec![
            vec![
                Update::Event(Event::Stage(Stage::Tls)),
                Update::Event(Event::CertUntrusted(Box::new(cert.clone()))),
            ],
            vec![Update::Event(Event::CertChanged {
                pinned: [1; 32],
                presented: Box::new(cert),
            })],
            vec![
                Update::Event(Event::Stage(Stage::Authenticating)),
                Update::Event(Event::Failed {
                    kind: myxterm_rdp::FailKind::Authentication,
                    phase: myxterm_rdp::FailPhase::CredSsp,
                    message: "logon failure".into(),
                }),
                // A late success must not store a password that was already wiped.
                Update::Event(Event::Connected {
                    width: 800,
                    height: 600,
                    nla: true,
                }),
            ],
            vec![Update::Exited(Some("crashed".into()))],
            vec![Update::Event(Event::Closed {
                reason: "bye".into(),
            })],
            // TLS-only: no NLA, so the server never verified the password.
            vec![Update::Event(Event::Connected {
                width: 800,
                height: 600,
                nla: false,
            })],
        ];
        for seq in failures {
            let mut pending = held("s3cret");
            let mut saves = 0;
            for u in &seq {
                settle(&mut pending, u, |_| saves += 1);
            }
            assert_eq!(saves, 0, "{seq:?}");
            assert!(
                pending.is_none(),
                "the held password is wiped once the outcome is known"
            );
        }
        // Success: saved exactly once, with the typed user and password; later updates do nothing.
        let mut pending = held("s3cret");
        let mut got = Vec::new();
        for u in [
            Update::Event(Event::Stage(Stage::Authenticating)),
            Update::Event(Event::Connected {
                width: 1024,
                height: 768,
                nla: true,
            }),
            Update::Event(Event::Closed {
                reason: String::new(),
            }),
        ] {
            if let Some(p) = settle(&mut pending, &u, |p| {
                (p.username.clone(), p.password.to_string())
            }) {
                got.push(p);
            }
        }
        assert_eq!(got, vec![("LAB\\alice".to_string(), "s3cret".to_string())]);
        assert!(pending.is_none());
    }

    #[test]
    fn a_remembered_password_goes_to_the_keychain_and_never_into_the_sessions_file() {
        let dir = tmp("vault");
        let secrets = std::sync::Arc::new(myxterm_vault::MemoryStore::new());
        let mut vault =
            myxterm_vault::CredentialStore::load(dir.join("credentials.toml"), secrets.clone())
                .unwrap();
        let mut sessions = myxterm_sessions::Store::load(dir.join("sessions.toml")).unwrap();
        let mut e = Entry {
            name: "win-lab".into(),
            host: "win01.lab.example".into(),
            kind: myxterm_sessions::Kind::Rdp,
            ..Entry::default()
        };
        e.desktop.embed = Some(true);
        let session = sessions.add(e).unwrap();

        let password = "Tr1cky-Pa55w0rd!";
        let (id, label) = save_rdp_credential(
            &mut vault,
            "win-lab",
            "win01.lab.example",
            "LAB\\alice",
            password,
        )
        .unwrap();
        assert_eq!(label, "RDP win-lab");
        assign_credential(&mut sessions, &session, &id).unwrap();

        let text = std::fs::read_to_string(dir.join("sessions.toml")).unwrap();
        assert!(!text.contains(password), "{text}");
        assert!(text.contains(&format!("credential = \"{id}\"")), "{text}");
        let index = std::fs::read_to_string(dir.join("credentials.toml")).unwrap();
        assert!(
            !index.contains(password),
            "the credential index holds no secret: {index}"
        );
        // The secret is in the (keychain) store, released only for the session's host.
        let rel = vault.release_for_host(&id, "win01.lab.example").unwrap();
        assert_eq!(rel.secret.expose(), password.as_bytes());
        assert_eq!(rel.username.as_deref(), Some("LAB\\alice"));
        assert!(vault.release_for_host(&id, "other.example").is_err());
        // The next connect finds it through the session.
        let reloaded = myxterm_sessions::Store::load(dir.join("sessions.toml")).unwrap();
        assert_eq!(
            reloaded.get(&session).and_then(|e| e.credential.clone()),
            Some(id)
        );
        // Assigning to a session that's gone is an error, not a new entry.
        assert!(assign_credential(&mut sessions, "s-missing", "c").is_err());
    }

    #[test]
    fn no_password_or_keychain_read_before_the_certificate_decision() {
        use myxterm_tlstrust::CertInfo;
        let cert = || CertInfo {
            subject: String::new(),
            issuer: String::new(),
            sans: vec![],
            not_before: None,
            not_after: None,
            sha256: [0; 32],
            error: String::new(),
        };
        // Everything the helper can say before (or instead of) a verified certificate: nothing reads a secret.
        let before = [
            Update::Event(Event::Stage(Stage::Connecting)),
            Update::Event(Event::Stage(Stage::Tls)),
            Update::Event(Event::CertUntrusted(Box::new(cert()))),
            Update::Event(Event::CertChanged {
                pinned: [1; 32],
                presented: Box::new(cert()),
            }),
            Update::Event(Event::Failed {
                kind: myxterm_rdp::FailKind::NlaNotOffered,
                phase: myxterm_rdp::FailPhase::X224,
                message: String::new(),
            }),
            Update::Exited(None),
        ];
        for source in [Source::Typed, Source::Credential] {
            let mut gate = PasswordGate::new(source);
            for u in &before {
                assert_eq!(gate.on(u), None, "{u:?}");
            }
            // Only the helper's request after the certificate is verified releases it, once.
            let mut gate = PasswordGate::new(source);
            assert_eq!(gate.on(&Update::Event(Event::Stage(Stage::Tls))), None);
            for nla in [true, false] {
                let mut gate = PasswordGate::new(source);
                assert_eq!(
                    gate.on(&Update::Event(Event::NeedPassword { nonce: 9, nla })),
                    Some((source, 9, nla))
                );
                assert_eq!(
                    gate.on(&Update::Event(Event::NeedPassword { nonce: 9, nla })),
                    None,
                    "once per connection"
                );
            }
        }
    }

    #[test]
    fn a_rejected_credential_is_never_retried_automatically() {
        let mut gate = PasswordGate::new(Source::Credential);
        assert_eq!(
            gate.on(&Update::Event(Event::NeedPassword {
                nonce: 1,
                nla: true
            })),
            Some((Source::Credential, 1, true))
        );
        assert_eq!(
            gate.on(&Update::Event(Event::Failed {
                kind: myxterm_rdp::FailKind::Authentication,
                phase: myxterm_rdp::FailPhase::CredSsp,
                message: "logon failure".into(),
            })),
            None
        );
        assert!(gate.rejected());
        // A helper that asks again on the same connection gets nothing: no second keychain read, no resend.
        assert_eq!(
            gate.on(&Update::Event(Event::NeedPassword {
                nonce: 2,
                nla: true
            })),
            None
        );
        // A keychain read still running for it is no longer current: it is dropped, not sent.
        assert!(!gate.is_current(gate.generation(), 1));
        // A rejection before anything was sent also blocks a later request.
        let mut gate = PasswordGate::new(Source::Typed);
        gate.on(&Update::Event(Event::Failed {
            kind: myxterm_rdp::FailKind::Authentication,
            phase: myxterm_rdp::FailPhase::CredSsp,
            message: String::new(),
        }));
        assert_eq!(
            gate.on(&Update::Event(Event::NeedPassword {
                nonce: 3,
                nla: true
            })),
            None
        );
    }

    #[test]
    fn a_stale_keychain_read_is_never_sent_to_a_new_attempt() {
        // Attempt 1 asks; its keychain read is slow.
        let mut first = PasswordGate::new(Source::Credential);
        let (_, nonce, _) = first
            .on(&Update::Event(Event::NeedPassword {
                nonce: 77,
                nla: true,
            }))
            .unwrap();
        let generation = first.generation();
        assert!(first.is_current(generation, nonce));
        // Cancel + Connect again: a new gate for attempt 2, still before its certificate check.
        let mut second = PasswordGate::new(Source::Credential);
        assert!(
            !second.is_current(generation, nonce),
            "attempt 1's read must not reach attempt 2"
        );
        // Even once attempt 2's helper asks (another nonce), the old read doesn't match.
        second.on(&Update::Event(Event::NeedPassword {
            nonce: 78,
            nla: false,
        }));
        assert!(!second.is_current(generation, nonce));
        assert!(!second.is_current(second.generation(), nonce));
        assert!(second.is_current(second.generation(), 78));
    }

    #[test]
    fn tunnelled_sessions_never_open_in_a_tab() {
        let mut e = Entry {
            name: "behind-bastion".into(),
            host: "10.0.0.5".into(),
            kind: myxterm_sessions::Kind::Rdp,
            ..Entry::default()
        };
        assert!(tab_supported(&e).is_ok());
        e.desktop.tunnel_via = Some("s-bastion".into());
        let err = tab_supported(&e).unwrap_err();
        assert!(err.contains("系统客户端"), "{err}");
    }

    #[test]
    fn a_prod_first_press_expires() {
        let t0 = std::time::Instant::now();
        assert!(!prod_confirmed(None, t0));
        assert!(prod_confirmed(
            Some(t0),
            t0 + std::time::Duration::from_secs(3)
        ));
        assert!(!prod_confirmed(Some(t0), t0 + PROD_ARM));
        assert!(!prod_confirmed(
            Some(t0),
            t0 + std::time::Duration::from_secs(24 * 3600)
        ));
    }

    #[test]
    fn mouse_buttons_map_to_rdp_indices() {
        assert_eq!(button_index(MouseButton::Left), Some(0));
        assert_eq!(button_index(MouseButton::Middle), Some(1));
        assert_eq!(button_index(MouseButton::Right), Some(2));
        assert_eq!(
            button_index(MouseButton::Navigate(gpui::NavigationDirection::Forward)),
            Some(4)
        );
    }
}

/// The sign-in card driven through the real key dispatch: the app's keymap and a host with the workspace's key
/// context and its Tab actions, as in the window.
#[cfg(test)]
mod card_ui_tests {
    use super::*;
    use gpui::{Entity, TestAppContext, VisualTestContext};

    struct Host {
        rdp: Entity<RdpView>,
    }
    impl Render for Host {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .key_context("Workspace")
                .on_action(
                    cx.listener(|_, _: &crate::FocusNextControl, window, cx| window.focus_next(cx)),
                )
                .on_action(
                    cx.listener(|_, _: &crate::FocusPrevControl, window, cx| window.focus_prev(cx)),
                )
                .child(self.rdp.clone())
        }
    }

    fn card<'a>(
        cx: &'a mut TestAppContext,
        user: Option<&str>,
    ) -> (Entity<RdpView>, &'a mut VisualTestContext) {
        cx.update(|cx| {
            cx.bind_keys(crate::key_bindings());
            cx.bind_keys(crate::text_input::key_bindings());
        });
        let entry = myxterm_sessions::Entry {
            id: "s-lab".into(),
            name: "lab".into(),
            kind: myxterm_sessions::Kind::Rdp,
            host: "192.0.2.10".into(),
            user: user.map(Into::into),
            ..Default::default()
        };
        let (host, cx) = cx.add_window_view(|window, cx| Host {
            rdp: cx.new(|cx| RdpView::new(&entry, true, window, cx)),
        });
        cx.simulate_resize(gpui::size(px(1280.0), px(720.0)));
        let rdp = host.read_with(cx, |h, _| h.rdp.clone());
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        // Opening the tab focuses the view (Workspace::activate).
        cx.update(|window, cx| window.focus(&rdp.focus_handle(cx), cx));
        cx.run_until_parked();
        (rdp, cx)
    }

    fn focused(rdp: &Entity<RdpView>, cx: &mut VisualTestContext) -> Option<CardStop> {
        cx.update(|window, cx| rdp.read(cx).card_focus_for_test(window, cx))
    }

    fn press(cx: &mut VisualTestContext, keys: &str) {
        cx.simulate_keystrokes(keys);
        cx.run_until_parked();
    }

    /// REG-137 (BUG-082): on the sign-in card Tab goes user name, password, Remember, Connect, Open in system client
    /// and back to the user name; Shift+Tab goes the other way. The keymap is the app's, so Tab on a checkbox or a
    /// button arrives as the workspace's FocusNextControl, as in the window.
    #[gpui::test]
    fn tab_and_shift_tab_cycle_the_sign_in_card(cx: &mut TestAppContext) {
        use CardStop::{Connect, Password, Remember, SystemClient, User};
        let (rdp, cx) = card(cx, None);
        assert_eq!(
            focused(&rdp, cx),
            Some(User),
            "the card starts on the user name"
        );
        press(cx, "a d m i n");
        for want in [Password, Remember, Connect, SystemClient, User, Password] {
            press(cx, "tab");
            assert_eq!(focused(&rdp, cx), Some(want), "Tab");
        }
        for want in [User, SystemClient, Connect, Remember, Password] {
            press(cx, "shift-tab");
            assert_eq!(focused(&rdp, cx), Some(want), "Shift+Tab");
        }
        // Tab moved the keyboard; it typed nothing into the fields.
        assert_eq!(
            cx.update(|_, cx| rdp.read(cx).user.read(cx).text()),
            "admin"
        );
        assert!(cx.update(|_, cx| rdp.read(cx).password.read(cx).is_empty()));
    }

    /// The platform's Tab (macOS reports a key character, a tab) from the user name field reaches the password field,
    /// whichever field the card started on; a click on the user name field first changes nothing.
    #[gpui::test]
    fn the_platforms_tab_moves_from_a_clicked_user_name_to_the_password(cx: &mut TestAppContext) {
        let (rdp, cx) = card(cx, Some("admin"));
        assert_eq!(
            focused(&rdp, cx),
            Some(CardStop::Password),
            "a filled-in user name starts on the password"
        );
        let at = cx
            .update(|_, cx| rdp.read(cx).user.read(cx).painted_bounds())
            .expect("the user name field is drawn")
            .center();
        cx.simulate_mouse_move(at, None, gpui::Modifiers::none());
        cx.simulate_mouse_down(at, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(at, MouseButton::Left, gpui::Modifiers::none());
        assert_eq!(focused(&rdp, cx), Some(CardStop::User));
        let tab = gpui::Keystroke {
            modifiers: gpui::Modifiers::none(),
            key: "tab".into(),
            key_char: Some("\t".into()),
        };
        cx.simulate_event(KeyDownEvent {
            keystroke: tab.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.simulate_event(KeyUpEvent { keystroke: tab });
        assert_eq!(focused(&rdp, cx), Some(CardStop::Password));
        assert_eq!(
            cx.update(|_, cx| rdp.read(cx).user.read(cx).text()),
            "admin"
        );
    }

    /// With the pane itself focused (a filled-in user name and the saved credential ticked leave the keyboard there),
    /// Tab enters the card at the top instead of leaving for the rest of the window.
    #[gpui::test]
    fn tab_from_the_pane_enters_the_card(cx: &mut TestAppContext) {
        let (rdp, cx) = card(cx, Some("admin"));
        // The pane's own focus hands the keyboard to a field on the next frame: Tab is pressed before that frame.
        cx.update(|window, cx| {
            let h = rdp.read(cx).focus.clone();
            window.focus(&h, cx);
            window.dispatch_action(Box::new(crate::FocusNextControl), cx);
        });
        cx.run_until_parked();
        assert_eq!(focused(&rdp, cx), Some(CardStop::User));
    }

    /// Enter on a focused button presses that button once; Enter in a field still connects (the PROD first press
    /// arms Connect; a second Enter is needed).
    #[test]
    fn enter_on_a_focused_button_is_the_buttons() {
        let src = include_str!("rdp_view.rs");
        let down = &src[src
            .find("fn key_down(&mut self, ev: &KeyDownEvent")
            .unwrap()..];
        let down = &down[..down.find("\n    }\n").unwrap()];
        assert!(down.contains("Some(CardStop::Connect | CardStop::SystemClient)"));
        assert!(!down.contains("\"tab\""), "Tab is the capture handler's");
        let render = &src[src.find("fn render(&mut self, window").unwrap()..];
        assert!(render.contains(".capture_key_down(cx.listener(Self::card_key_capture))"));
        assert!(render.contains("this.tab_action(false, window, cx)"));
        assert!(render.contains("this.tab_action(true, window, cx)"));
    }
}
