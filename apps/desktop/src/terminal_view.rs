//! One terminal pane: identity strip + GPU-painted grid + input, selection, scrollback and the paste guard.

use crate::auth_card::{AuthEvent, AuthPane, TypeAheadFate};
use crate::connect::SshTarget;
use crate::keys::{self, Mods};
use crate::reconnect::{Ask, Link, Phase, Press, Request};
use crate::theme::{self, c, color, lit, size};
use crate::{
    ClearScrollback, Copy, CopyLastOutput, DismissPaneNotes, Find, FocusLinks, NextPrompt, Paste,
    PrevPrompt, SendBreak, SendSavedPassword, StartXQuartz, ZoomIn, ZoomOut, ZoomReset,
};
use find_bar::{FindBar, FindBarEvent};
use futures::StreamExt;
use gpui::{
    App, Bounds, ClipboardItem, Context, ElementInputHandler, Entity, EntityInputHandler,
    EventEmitter, FocusHandle, Focusable, FontStyle, FontWeight, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollEvent, SharedString,
    Subscription, Task, TextAlign, TextRun, UTF16Selection, UnderlineStyle, Window, canvas, div,
    fill, point, prelude::*, px, size as gsize,
};
use myxterm_sshterm::{Note, NoteAction, NoteLevel};
use myxterm_terminal::{
    Command, LinkAction, LinkHit, Notice, NoticeInbox, NoticeSet, Palette, SelectKind, Session,
    Size, Snapshot, StreamSpec, Why,
};
use unicode_width::UnicodeWidthChar;

#[path = "find_bar.rs"]
mod find_bar;
#[path = "zmodem_card.rs"]
mod zmodem_card;

/// Inner padding of the terminal pane in logical px (VISUAL_POLISH_R1 §4.5), before device-pixel snapping.
const PAD_X: f32 = 8.0;
const PAD_Y: f32 = 6.0;

/// Rounds a logical length to whole device pixels, so the grid origin and rows land on the pixel grid at any scale
/// factor (1.0, 1.25, 1.5, 2.0 …), not only on Retina.
fn snap(v: f32, scale: f32) -> f32 {
    let scale = if scale > 0.0 { scale } else { 1.0 };
    (v * scale).round() / scale
}

/// Padding (x, y) in logical px, snapped to device pixels.
fn padding(scale: f32) -> (f32, f32) {
    (snap(PAD_X, scale), snap(PAD_Y, scale))
}

/// Terminal grid that fits a pane of `width` × `height` logical px with cells of `cell_w` × `line_h`, inside the
/// padding. Overlays (find bar, paste guard) are not inputs: they never change cols or rows.
fn grid_dims(width: f32, height: f32, cell_w: f32, line_h: f32, scale: f32) -> (u16, u16) {
    let (px_, py) = padding(scale);
    let w = (width - 2.0 * px_).max(0.0);
    let h = (height - 2.0 * py).max(0.0);
    // A hair of tolerance so 2 × 8 + 80 × 7.8 = 640 doesn't lose a column to float error.
    let cols = ((w / cell_w.max(1.0)) + 1e-3).floor().clamp(2.0, 1000.0) as u16;
    let rows = ((h / line_h.max(1.0)) + 1e-3).floor().clamp(1.0, 500.0) as u16;
    (cols, rows)
}

/// Overlay scrollbar (issue #175): drawn over the grid's right edge, never in a gutter, so it never changes the
/// terminal's columns or rows. Shown on the primary screen with scrollback, while the view is scrolled back, for
/// [`SB_LINGER`] after a scroll, and while the pointer is near it or drags it.
const SB_WIDTH: f32 = 6.0;
/// The thumb's width while the pointer is over the bar or drags it.
const SB_WIDTH_HOVER: f32 = 10.0;
/// Gap between the thumb and the pane's right edge, and at the track's ends.
const SB_INSET: f32 = 2.0;
/// The strip at the right edge where the pointer counts as "near" (shows the bar, takes clicks and drags).
const SB_HIT: f32 = 14.0;
const SB_MIN_THUMB: f32 = 24.0;
/// How long the bar stays after the last scroll or after the pointer leaves it.
const SB_LINGER: std::time::Duration = std::time::Duration::from_millis(1000);

#[derive(Default)]
struct Scrollbar {
    /// Shown until then (after a scroll, or after the pointer left the bar).
    until: Option<std::time::Instant>,
    /// The one-shot hide timer: it sleeps until `until`, hides the bar and ends (no repeating timer).
    timer: Option<Task<()>>,
    /// The pointer is in the bar's strip at the right edge.
    hover: bool,
    /// Dragging the thumb: where on the thumb (px from its top) it was grabbed.
    drag: Option<f32>,
}

/// Whether the overlay scrollbar is drawn.
fn scrollbar_shown(alt_screen: bool, history: usize, offset: usize, sb: &Scrollbar) -> bool {
    !alt_screen
        && history > 0
        && (offset > 0 || sb.until.is_some() || sb.hover || sb.drag.is_some())
}

/// The thumb in a track `track` px tall: (top, height) in px from the track's top. Its height is the visible share
/// of all rows (at least `min`, at most the track); at offset 0 (live) it sits at the bottom, at `history` at the
/// top. `None` without scrollback.
fn thumb_geometry(
    history: usize,
    rows: u16,
    offset: usize,
    track: f32,
    min: f32,
) -> Option<(f32, f32)> {
    if history == 0 || track <= 0.0 {
        return None;
    }
    let rows = f32::from(rows.max(1));
    let total = history as f32 + rows;
    let h = (track * rows / total).max(min).min(track);
    let offset = offset.min(history) as f32;
    let top = (track - h) * (1.0 - offset / history as f32);
    Some((top, h))
}

/// The scrollback offset that puts the thumb's top at `top` px (clamped to the track): the inverse of
/// [`thumb_geometry`] for a drag.
fn offset_for_thumb_top(history: usize, top: f32, track: f32, thumb_h: f32) -> usize {
    let travel = track - thumb_h;
    if history == 0 || travel <= 0.0 {
        return 0;
    }
    let frac = (top / travel).clamp(0.0, 1.0);
    ((1.0 - frac) * history as f32).round() as usize
}

/// Shift+PgUp / Shift+PgDn (issue #175): how many lines to scroll the view (positive = back into history), or `None`
/// when the key is not one of them and goes on as usual. Only on the primary screen: on the alternate screen (vim,
/// less, htop) the keys go to the program. Shift+Home / Shift+End are left alone (PSReadLine selects with them).
fn scroll_key(key: &str, mods: Mods, platform: bool, alt_screen: bool, rows: u16) -> Option<i32> {
    if alt_screen || !mods.shift || mods.ctrl || mods.alt || platform {
        return None;
    }
    let page = i32::from(rows.max(1));
    match key {
        "pageup" => Some(page),
        "pagedown" => Some(-page),
        _ => None,
    }
}

/// Clipboard chords on Windows/Linux (plain Ctrl+letter belongs to the shell there): Ctrl+Shift+C / Ctrl+Insert copy,
/// Ctrl+Shift+V / Shift+Insert paste. On macOS ⌘C/⌘V are key bindings and this returns `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipChord {
    Copy,
    Paste,
}

fn clip_chord(key: &str, ctrl: bool, shift: bool, alt: bool, mac: bool) -> Option<ClipChord> {
    if mac || alt {
        return None;
    }
    match (key.to_ascii_lowercase().as_str(), ctrl, shift) {
        ("c", true, true) | ("insert", true, false) => Some(ClipChord::Copy),
        ("v", true, true) | ("insert", false, true) => Some(ClipChord::Paste),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub enum Identity {
    Local {
        shell: String,
    },
    Ssh(SshTarget),
    /// A serial console: the port, its line settings ("9600 8N1") and the BREAK length.
    Serial {
        port: String,
        settings: String,
        break_len: std::time::Duration,
    },
    /// Telnet. Always cleartext ([`myxterm_telnet::CLEARTEXT`]); the strip says so in the warning colour.
    Telnet {
        host: String,
        port: u16,
    },
    /// Mosh through the external client (PROTO-002): `user@host[:port]` and the command, reused by splits.
    Mosh {
        label: String,
        launch: Command,
    },
}

impl Identity {
    /// The tab title before the remote sets one.
    pub fn default_title(&self) -> String {
        match self {
            Identity::Local { shell } => shell.clone(),
            Identity::Ssh(t) => t.label(),
            Identity::Serial { port, .. } => {
                port.rsplit(['/', '\\']).next().unwrap_or(port).to_string()
            }
            Identity::Telnet { host, port } => format!("telnet {host}:{port}"),
            Identity::Mosh { label, .. } => label.clone(),
        }
    }

    /// Serial, telnet or built-in-engine SSH: a byte stream, not a PTY.
    pub fn is_stream(&self) -> bool {
        match self {
            Identity::Serial { .. } | Identity::Telnet { .. } => true,
            Identity::Ssh(t) => t.is_builtin(),
            _ => false,
        }
    }
}

/// Telnet and serial consoles: the saved session's credential, sent only when the user presses "Send saved password"
/// (VAULT_R1 §5). Never sent by itself on a matched prompt: the remote's text is untrusted and the channel has no
/// server authentication, so whoever controls the wire or the device could print "Password:" to collect it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedPassword {
    pub id: String,
    pub label: String,
    /// The scope host the vault checks: the Telnet host, or `serial:` + the serial port's device name
    /// ("serial:ttyUSB0", "serial:COM3").
    pub host: String,
}

/// The scope host of a Telnet or serial session's saved password (see [`SavedPassword::host`]).
pub fn saved_password_host(e: &myxterm_sessions::Entry) -> Option<String> {
    let h = match e.kind {
        myxterm_sessions::Kind::Telnet => e.host.trim().to_string(),
        // A namespace of its own, so a serial credential can never match a host name.
        myxterm_sessions::Kind::Serial => {
            let port = e.serial.port.trim();
            format!("serial:{}", port.rsplit(['/', '\\']).next().unwrap_or(port))
        }
        _ => return None,
    };
    (!h.is_empty()).then_some(h)
}

/// What one press of "Send saved password" writes: the secret and a carriage return, nothing else.
pub fn saved_password_bytes(secret: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(secret.len() + 1);
    v.extend_from_slice(secret);
    v.push(b'\r');
    v
}

pub enum TerminalEvent {
    TitleChanged,
    Exited,
    CloseRequested,
    /// User input while broadcasting (multi-input): the workspace forwards it to the other panes.
    Input(Vec<u8>),
    /// A confirmed paste while broadcasting; each receiver applies its own bracketed-paste mode.
    Pasted(String),
    /// The shell reported a new working directory (OSC 7); read it with [`TerminalView::cwd`].
    CwdChanged,
    /// A sign-in card started or stopped waiting (tab badge), or the connection came up (identity strip).
    Attention,
    /// Reconnect pressed on the reconnect bar (SSH-012): re-open the bound session into this pane, then call
    /// [`TerminalView::restart`] or [`TerminalView::reconnect_failed`].
    ReconnectRequested(Request),
    /// "Duplicate as new tab" on the reconnect bar.
    DuplicateRequested,
    /// Something to tell the user about this pane's session log (a failure is a lasting warning, TERM-014).
    Log(crate::session_log::Tell),
    /// "Remember this password" stored a password as `credential` (in the OS store already): point saved session
    /// `session` at it (one write of the sessions file, which never holds a secret).
    AssignCredential {
        session: String,
        credential: String,
        label: String,
    },
    /// A pane action from the identity strip (APP_REVIEW_R1 #5), acting on this pane.
    Pane(PaneAction),
}

/// The identity strip's pane buttons (APP_REVIEW_R1 #5). The workspace runs them through the same split and close
/// paths as the shortcuts, so a live pane still gets the close sheet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneAction {
    SplitRight,
    SplitDown,
    Close,
}

/// How [`TerminalView::restart`] starts the pane's next session.
pub enum Launch {
    Pty(Command),
    Stream(StreamSpec),
    /// Built-in-engine SSH: a new connection with its own broker queue (the sign-in runs again in the pane).
    Engine {
        spec: StreamSpec,
        requests: tokio::sync::mpsc::Receiver<myxterm_sshterm::Request>,
        prod: bool,
    },
    /// System OpenSSH with the in-pane password card (VAULT-101): `cmd` already carries the askpass variables.
    #[cfg(unix)]
    SystemSsh {
        cmd: Command,
        plan: Box<crate::ssh_tab::SystemPlan>,
    },
}

pub struct TerminalView {
    session: Session,
    focus: FocusHandle,
    /// When you last typed in this pane (not input mirrored from another pane): a remote program's clipboard write
    /// (OSC 52) is applied only right after (TERM-020).
    typed_at: Option<std::time::Instant>,
    palette: Palette,
    palette_theme: crate::theme::Theme,
    identity: Identity,
    title: String,
    exited: bool,
    font_size: f32,
    cell: (Pixels, Pixels),
    bounds: Option<Bounds<Pixels>>,
    scroll_acc: f32,
    selecting: bool,
    pending_paste: Option<PendingPaste>,
    /// A short note in the identity strip: the last Send BREAK on a serial tab, prompt navigation, copy output.
    break_note: Option<StripNote>,
    /// The OSC 8 link under the pointer (TERM-008): underlined; its real target is shown in the link status line.
    hover_link: Option<LinkHit>,
    /// A link waiting for the user's decision (confirm / copy first / refused), shown as a card.
    link_card: Option<LinkCard>,
    /// Keyboard access to the links on screen: the list and the focused one (TERM-008 acceptance 1).
    link_focus: Option<(Vec<LinkHit>, usize)>,
    /// The cell the pointer is on, so the hovered link is re-read when output changes it (R2 N2).
    hover_cell: Option<(u16, u16)>,
    /// When a link card or link focus appeared: Enter does nothing for a moment, so a key press meant for something
    /// else (or a held key) can't confirm it (R2 N3).
    link_armed_at: Option<std::time::Instant>,
    /// One-shot timer flushing an open synchronized update (DEC 2026) on a local PTY (OSC8_OSC133_R1 M4).
    sync_timer: Option<Task<()>>,
    /// The overlay scrollbar's state (issue #175).
    sb: Scrollbar,
    /// IME pre-edit text (e.g. Japanese/Chinese composition), drawn at the cursor until committed.
    marked: Option<String>,
    /// Cursor cell from the last frame, for placing the IME candidate window.
    last_cursor: Option<(u16, u16)>,
    /// Per painted frame: the grid size of the screen drawn and the session's grid size then (tests only).
    #[cfg(test)]
    drawn_frames: Vec<((u16, u16), (u16, u16))>,
    /// Multi-input: report typed bytes and pastes as events so the workspace can mirror them.
    broadcast: bool,
    /// Device-pixel-snapped padding from the last layout.
    pad: (Pixels, Pixels),
    find: Option<Entity<FindBar>>,
    _find_events: Option<Subscription>,
    /// Built-in-engine SSH: progress, sign-in cards and notes for this pane's connection (auth_card.rs).
    auth: Option<Entity<AuthPane>>,
    /// When the pane's current session started (the first open, or the last reconnect).
    opened: std::time::Instant,
    _auth_events: Option<Subscription>,
    /// System OpenSSH: stops the pane's askpass thread when the pane, or this `ssh`, goes away.
    #[cfg(unix)]
    _system: Option<myxterm_sshterm::system::SystemGuard>,
    _io: Task<()>,
    /// Last OSC 7 report (TERM-011).
    cwd: Option<myxterm_terminal::WorkingDir>,
    /// Dropped / reconnecting state behind the reconnect bar (SSH-012).
    /// The bound session's environment (prod / staging / lab / custom), drawn on the identity strip (UI_SPEC §5).
    environment: Option<String>,
    link: Link,
    /// key_down already gave this keystroke to the reconnect bar (so the committed-text path skips it).
    bar_key_taken: bool,
    /// The reconnect bar's buttons (Reconnect, Duplicate, Close) as Tab stops (RC1 S7.04).
    bar_focus: [FocusHandle; 3],
    /// The pane's session log (TERM-014).
    log: Option<PaneLog>,
    /// A split divider is being dragged: the grid keeps its size until the drag settles, so the PTY or SSH channel
    /// gets one window change instead of one per mouse move (APP_REVIEW_R1 #4).
    resize_held: bool,
    /// Telnet / serial: the saved password offered as "Send saved password" (never sent by itself).
    saved_password: Option<SavedPassword>,
    /// The keychain read of a press in progress (one at a time).
    _saved_task: Option<Task<()>>,
    /// In-band ZMODEM transfers (XFER-101); `None` where the session's output can't be filtered.
    zm: Option<zmodem_card::Zm>,
    /// Notes for this pane (engine notes, X11 status): a bar under the identity strip that pushes the terminal down,
    /// never drawn over its lines (PR #50 live test). Oldest dropped beyond [`MAX_NOTES`].
    notes: Vec<Note>,
    /// Built-in-engine SSH: keys typed while the connection is being made, sent once the shell is open (BUG-083).
    type_ahead: TypeAhead,
}

/// Keys typed into a built-in-engine SSH pane before its shell is open (BUG-083). A real terminal keeps type-ahead:
/// QA double-clicked a session that signs in with a key and typed `echo qa157` at once, and the shell got `ho qa157`
/// because everything typed before the engine reported the open shell was dropped. Now it is kept, bounded, and
/// sent in order once the shell is open ([`TypeAheadFate::Send`]: host key verified, signed in). If a card comes up
/// in that attempt (host key, password, MFA, "send stored password?") or the attempt fails, all of it is dropped and
/// never sent, to the card or the shell ([`TypeAheadFate::Drop`]); the pane says how much.
#[derive(Debug, Default)]
pub(crate) struct TypeAhead {
    buf: Vec<u8>,
    /// Characters not kept: over [`TypeAhead::MAX`].
    over: usize,
}

impl TypeAhead {
    /// At most this much is kept (bounded, CLAUDE.md §4); what comes after it is counted, not kept.
    pub const MAX: usize = 4096;

    /// Keeps `bytes` (a key's whole sequence or nothing, so an escape sequence is never cut).
    pub fn hold(&mut self, bytes: &[u8]) {
        if self.buf.len() + bytes.len() <= Self::MAX && self.over == 0 {
            self.buf.extend_from_slice(bytes);
        } else {
            self.over += chars(bytes);
        }
    }

    /// What was kept, to be sent now, and how many characters past [`TypeAhead::MAX`] were not; empty afterwards.
    pub fn take(&mut self) -> (Vec<u8>, usize) {
        (
            std::mem::take(&mut self.buf),
            std::mem::take(&mut self.over),
        )
    }

    /// Drops everything kept; returns how many typed characters that was (kept or not).
    pub fn discard(&mut self) -> usize {
        let n = chars(&self.buf) + self.over;
        self.buf = Vec::new();
        self.over = 0;
        n
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty() && self.over == 0
    }
}

/// Characters in typed bytes, for "N typed characters were not sent" (an escape sequence counts as one key).
fn chars(bytes: &[u8]) -> usize {
    if bytes.first() == Some(&0x1b) && bytes.len() > 1 {
        return 1;
    }
    String::from_utf8_lossy(bytes).chars().count()
}

/// The pane's note for type-ahead that was dropped.
fn type_ahead_note(n: usize) -> String {
    format!(
        "{n} typed character{} not sent: a sign-in question came up, or the connection failed, before the shell \
         opened.",
        if n == 1 { " was" } else { "s were" }
    )
}

/// A short note at the end of the identity strip (Send BREAK, prompt navigation, copy output, PROD mouse paste).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StripNote {
    pub text: String,
    /// Said as an error.
    pub err: bool,
    /// Bytes at the end of `text` that are never cut or split across lines (the key to use instead, BUG-084). When
    /// the strip has no room for the whole note on one line, the note wraps onto a second line inside it (BUG-087).
    pub keep: usize,
    /// A shorter form of the part before the kept end, for a pane too narrow for the whole note even on two lines:
    /// then this goes on the first line and the kept end on the second (BUG-087).
    pub short: Option<&'static str>,
}

impl StripNote {
    pub fn new(text: impl Into<String>, err: bool) -> StripNote {
        StripNote {
            text: text.into(),
            err,
            keep: 0,
            short: None,
        }
    }

    /// The part that may be cut and the part that never is.
    pub fn parts(&self) -> (&str, &str) {
        let at = self.text.len().saturating_sub(self.keep);
        let at = (0..=at)
            .rev()
            .find(|i| self.text.is_char_boundary(*i))
            .unwrap_or(0);
        self.text.split_at(at)
    }

    /// The text as drawn: the part that is never cut has no break opportunity (its spaces are no-break spaces), so
    /// when the note wraps that part stays whole on one line (BUG-087).
    pub fn display(&self) -> String {
        let (cut, kept) = self.parts();
        format!("{cut}{}", kept.replace(' ', "\u{a0}"))
    }
}

impl From<(String, bool)> for StripNote {
    fn from((text, err): (String, bool)) -> StripNote {
        StripNote::new(text, err)
    }
}

/// Right or middle click in a PROD pane (UI_SPEC §5): why nothing was pasted, and the key that pastes. The key, with
/// "use", is never cut (BUG-084: on Windows the note ended at "Ctrl+Shift", on macOS without the final "V"); in a
/// narrow pane the note wraps onto two lines, or in a very narrow one takes its short form, instead of cutting the
/// reason (BUG-087).
pub(crate) fn prod_paste_note(mac: bool) -> StripNote {
    let tail = format!("use {}", if mac { "⌘V" } else { "Ctrl+Shift+V" });
    StripNote {
        text: format!("Mouse paste is off in PROD sessions: {tail}"),
        err: true,
        keep: tail.len(),
        short: Some("Mouse paste off in PROD:"),
    }
}

/// Pane notes kept at most.
const MAX_NOTES: usize = 4;

/// Adds a note: an identical one isn't repeated, and the oldest goes beyond [`MAX_NOTES`].
fn push_note(notes: &mut Vec<Note>, n: Note) {
    if notes.contains(&n) {
        return;
    }
    if notes.len() == MAX_NOTES {
        notes.remove(0);
    }
    notes.push(n);
}

/// The notes a pane starts with: for a system-ssh tab whose X11 can't work because XQuartz isn't running, an offer to
/// start it (the X11 status itself is the dim line in the terminal). The built-in engine sends its own.
fn initial_notes(identity: &Identity) -> Vec<Note> {
    match identity {
        Identity::Ssh(t) if !t.is_builtin() && t.system_x11().start_xquartz => vec![xquartz_note()],
        _ => Vec::new(),
    }
}

fn xquartz_note() -> Note {
    Note {
        level: NoteLevel::Warn,
        text: "XQuartz isn't running, so this connection has no X11: start XQuartz, then reconnect the tab.".into(),
        action: Some(NoteAction::StartXQuartz),
    }
}

/// The note after "Start XQuartz" was pressed.
fn started_note(r: std::io::Result<()>) -> Note {
    match r {
        Ok(()) => Note {
            level: NoteLevel::Info,
            text: "XQuartz 正在启动。请重新连接此标签页或新建标签页，以启用 X11 转发。".into(),
            action: None,
        },
        Err(e) => Note {
            level: NoteLevel::Warn,
            text: format!("Couldn't start XQuartz: {e}"),
            action: None,
        },
    }
}

/// A running session log: the logger, what it was started with (a reconnect starts it again the same way) and the
/// state the identity strip shows.
struct PaneLog {
    logger: myxterm_sessionlog::Logger,
    settings: crate::app_settings::LogSettings,
    names: myxterm_sessionlog::Names,
    state: crate::session_log::LogState,
    /// The file being written (from the logger's events), for a reconnect that continues it.
    path: Option<std::path::PathBuf>,
    /// Required by policy (PROD): Stop is refused.
    forced: bool,
    _events: Task<()>,
}

struct PendingPaste {
    text: String,
    check: crate::paste_guard::PasteCheck,
    /// Asked because the pane is PROD (a line break in any paste).
    prod: bool,
    /// Mirrored here by multi-input from another pane.
    mirrored: bool,
}

/// A link the user activated that needs a decision before anything opens.
struct LinkCard {
    /// The real target (validated again at click time).
    uri: String,
    /// The text it was drawn under.
    text: String,
    action: LinkAction,
}

impl EventEmitter<TerminalEvent> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// A dim line drawn before a system-ssh session's output: the X11 forwarding status (SSH-018), when the session
/// forwards X11. Drawn locally, never sent to ssh.
fn local_notice(identity: &Identity) -> Vec<u8> {
    let Identity::Ssh(t) = identity else {
        return Vec::new();
    };
    if t.is_builtin() {
        return Vec::new(); // the built-in engine reports X11 as an in-pane note
    }
    match t.system_x11().notice {
        Some(n) => {
            let clean: String = n.chars().filter(|c| !c.is_control()).collect();
            format!("\x1b[2m{clean}\x1b[0m\r\n").into_bytes()
        }
        None => Vec::new(),
    }
}

impl TerminalView {
    /// Starts `cmd` on a PTY and creates the view. Fails if the process can't be started.
    pub fn open(
        cmd: Command,
        identity: Identity,
        cx: &mut App,
    ) -> std::io::Result<Entity<TerminalView>> {
        let (inbox, notify) = notice_inbox();
        let initial = Size {
            cols: 100,
            rows: 30,
            cell_width: 8,
            cell_height: 16,
        };
        let prelude = local_notice(&identity);
        let session = Session::spawn_seeded(&cmd, initial, &prelude, notify)?;
        Ok(cx.new(|cx| TerminalView::from_parts(session, inbox, identity, cx)))
    }

    /// Starts a serial or telnet session and creates the view. Connecting runs on the session's I/O thread: the tab
    /// opens at once and shows "Connecting…", then the device output or the error.
    pub fn open_stream(
        spec: StreamSpec,
        identity: Identity,
        cx: &mut App,
    ) -> std::io::Result<Entity<TerminalView>> {
        Self::open_stream_seeded(spec, identity, &[], cx)
    }

    /// [`Self::open_stream`] with `prelude` drawn first (tests seed output this way: no reader thread touches the
    /// UI's executor).
    pub(crate) fn open_stream_seeded(
        spec: StreamSpec,
        identity: Identity,
        prelude: &[u8],
        cx: &mut App,
    ) -> std::io::Result<Entity<TerminalView>> {
        let (inbox, notify) = notice_inbox();
        let initial = Size {
            cols: 100,
            rows: 30,
            cell_width: 8,
            cell_height: 16,
        };
        let session = Session::spawn_stream_seeded(spec, initial, prelude, notify)?;
        Ok(cx.new(|cx| TerminalView::from_parts(session, inbox, identity, cx)))
    }

    /// Delivers a session's notices to the view: everything that arrived since the last wake-up, at once. The
    /// session sends each kind once until the view takes it, and the inbox is one bit per kind, so nothing on this
    /// path grows with what the remote sends (no queue, no allocation per wake-up). Ends with the view.
    fn pump(inbox: std::sync::Arc<NoticeInbox>, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let got = inbox.recv().await;
                if this.update(cx, |view, cx| view.handle(got, cx)).is_err() {
                    break;
                }
            }
        })
    }

    fn from_parts(
        session: Session,
        inbox: std::sync::Arc<NoticeInbox>,
        identity: Identity,
        cx: &mut Context<Self>,
    ) -> TerminalView {
        let io = Self::pump(inbox, cx);
        let title = identity.default_title();
        let notes = initial_notes(&identity);
        let mut view = TerminalView {
            session,
            focus: cx.focus_handle(),
            typed_at: None,
            palette: crate::theme::terminal_palette(),
            palette_theme: crate::theme::theme(),
            identity,
            title,
            exited: false,
            font_size: size::TERMINAL_FONT,
            cell: (px(8.0), px(16.0)),
            bounds: None,
            scroll_acc: 0.0,
            selecting: false,
            pending_paste: None,
            break_note: None,
            hover_link: None,
            link_card: None,
            link_focus: None,
            hover_cell: None,
            link_armed_at: None,
            sync_timer: None,
            sb: Scrollbar::default(),
            marked: None,
            last_cursor: None,
            #[cfg(test)]
            drawn_frames: Vec::new(),
            broadcast: false,
            pad: (px(PAD_X), px(PAD_Y)),
            find: None,
            _find_events: None,
            auth: None,
            opened: std::time::Instant::now(),
            _auth_events: None,
            _io: io,
            cwd: None,
            link: Link::default(),
            environment: None,
            bar_key_taken: false,
            bar_focus: [cx.focus_handle(), cx.focus_handle(), cx.focus_handle()],
            log: None,
            resize_held: false,
            saved_password: None,
            _saved_task: None,
            #[cfg(unix)]
            _system: None,
            zm: None,
            notes,
            type_ahead: TypeAhead::default(),
        };
        view.attach_zmodem(cx);
        view
    }

    /// Opens a built-in-engine SSH tab: the stream connects on the session's thread while `requests` (the broker's
    /// queue) drive the in-pane sign-in. `prod` removes keyboard defaults from host-key cards (UI_SPEC §5).
    pub fn open_engine(
        spec: StreamSpec,
        identity: Identity,
        requests: tokio::sync::mpsc::Receiver<myxterm_sshterm::Request>,
        prod: bool,
        cx: &mut App,
    ) -> std::io::Result<Entity<TerminalView>> {
        let view = TerminalView::open_stream(spec, identity, cx)?;
        view.update(cx, |v, cx| v.attach_auth(requests, prod, false, cx));
        Ok(view)
    }

    /// System OpenSSH (VAULT-101): starts answering the pane's `ssh` password prompts with the saved credential or
    /// the in-pane card. Without a child pid (not a PTY session) nothing starts and ssh asks in the terminal.
    #[cfg(unix)]
    pub fn start_system_sign_in(
        &mut self,
        plan: crate::ssh_tab::SystemPlan,
        cx: &mut Context<Self>,
    ) {
        let Some(pid) = self.session.child_pid() else {
            return;
        };
        let prod = plan.prod;
        let (guard, requests) = plan.start(pid);
        self._system = Some(guard);
        self.attach_auth(requests, prod, true, cx);
    }

    /// A new sign-in pane for one connection attempt (the earlier one, with anything typed into it, is dropped).
    fn attach_auth(
        &mut self,
        requests: tokio::sync::mpsc::Receiver<myxterm_sshterm::Request>,
        prod: bool,
        pty: bool,
        cx: &mut Context<Self>,
    ) {
        let focus = self.focus.clone();
        let auth = cx.new(|cx| AuthPane::new(requests, prod, pty, focus, cx));
        // Type-ahead belongs to one connection attempt.
        self.drop_type_ahead(cx);
        self._auth_events = Some(cx.subscribe(&auth, |this, _, ev: &AuthEvent, cx| match ev {
            AuthEvent::Changed => {
                this.settle_type_ahead(cx);
                cx.emit(TerminalEvent::Attention);
                cx.notify();
            }
            AuthEvent::CloseRequested => cx.emit(TerminalEvent::CloseRequested),
            AuthEvent::Remembered {
                session,
                credential,
                label,
            } => cx.emit(TerminalEvent::AssignCredential {
                session: session.clone(),
                credential: credential.clone(),
                label: label.clone(),
            }),
            AuthEvent::Note(n) => {
                push_note(&mut this.notes, n.clone());
                cx.notify();
            }
        }));
        self.auth = Some(auth);
    }

    /// The saved session this pane shows, whether it is PROD (SSH-012) and its environment for the identity strip
    /// (PREMIUM_R3 T1). Set by the workspace when the pane opens; [`Self::rebind_safety`] keeps it current.
    pub fn bind_session(
        &mut self,
        session: Option<String>,
        prod: bool,
        environment: Option<String>,
    ) {
        self.link.bind(session, prod);
        self.environment = environment;
    }

    /// The bound session's PROD state and environment as they are now (BUG-072): the workspace calls this for every
    /// open pane when saved sessions or environment labels change, in both directions. Every guard of the pane
    /// (paste card, right-click paste, reconnect's second press, the saved-password button, the strip) reads
    /// [`Link::prod`], so they all follow at once. A pane that became PROD loses its "Send saved password" offer.
    pub fn rebind_safety(
        &mut self,
        prod: bool,
        environment: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.link.prod() == prod && self.environment == environment {
            return;
        }
        self.link.set_prod(prod);
        self.environment = environment;
        if prod {
            self.saved_password = None;
        }
        cx.notify();
    }

    /// The bound session's environment, as last bound.
    pub fn environment(&self) -> Option<&str> {
        self.environment.as_deref()
    }

    /// A note in the pane's note bar (e.g. why this tab can't use stored passwords).
    pub fn add_note(&mut self, level: NoteLevel, text: String, cx: &mut Context<Self>) {
        push_note(
            &mut self.notes,
            Note {
                level,
                text,
                action: None,
            },
        );
        cx.notify();
    }

    /// Telnet / serial: offer "Send saved password" for this credential (None hides it).
    pub fn set_saved_password(&mut self, p: Option<SavedPassword>) {
        self.saved_password = p;
    }

    /// "Send saved password" (Telnet / serial, VAULT_R1 §5): one press, one release of the session's credential for
    /// exactly this host over an unencrypted channel, written to the session with a carriage return. The vault
    /// refuses a credential without "may be sent unencrypted" or an explicit host, and any PROD session. The keychain
    /// read runs off the UI thread. This is the only place that sends it: nothing in the output path does.
    fn send_saved_password(
        &mut self,
        _: &SendSavedPassword,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(
            self.identity,
            Identity::Telnet { .. } | Identity::Serial { .. }
        ) || self.exited
            || self._saved_task.is_some()
        {
            return;
        }
        let Some(p) = self.saved_password.clone() else {
            return;
        };
        let prod = self.link.prod();
        let read = cx.background_executor().spawn(async move {
            crate::ssh_tab::release_to(
                &p.id,
                &myxterm_vault::Destination {
                    host: &p.host,
                    encrypted: false,
                    prod,
                    exact_scope: true,
                },
            )
            .map(|r| r.secret)
            .map_err(|e| e.to_string())
        });
        let label = self
            .saved_password
            .as_ref()
            .map(|p| p.label.clone())
            .unwrap_or_default();
        self._saved_task = Some(cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |v, cx| {
                v._saved_task = None;
                v.break_note = Some(
                    match result {
                        Ok(secret) if !v.exited => {
                            v.session.scroll_to_bottom();
                            v.session.write(saved_password_bytes(secret.expose()));
                            (
                                format!("Sent the saved password of \u{201c}{label}\u{201d}"),
                                false,
                            )
                        }
                        Ok(_) => ("Not sent: the session ended".into(), true),
                        Err(e) => (format!("Saved password not sent: {e}"), true),
                    }
                    .into(),
                );
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// The pane's link state (reconnect bar).
    pub fn link(&self) -> &Link {
        &self.link
    }

    /// A reconnect-bar action: the bar's buttons, or "Reconnect this tab" from the tab menu. PROD arms first.
    pub fn press(&mut self, ask: Ask, cx: &mut Context<Self>) -> Press {
        let p = self.link.press(ask);
        self.apply_press(p, cx);
        p
    }

    /// Keys while one of the reconnect bar's buttons has focus: Tab / Shift+Tab move between the buttons and back to
    /// the terminal, Esc returns to the terminal, R and N work as in the terminal. Enter and Space press the focused
    /// button (its own click), never anything else.
    fn bar_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(i) = self.bar_focus.iter().position(|h| h.is_focused(window)) else {
            return;
        };
        let k = &ev.keystroke;
        if k.modifiers.platform || k.modifiers.control || k.modifiers.alt {
            return;
        }
        match k.key.as_str() {
            "tab" => {
                let next =
                    crate::reconnect::bar_tab(Some(i), k.modifiers.shift, self.bar_focus.len());
                match next {
                    Some(j) => window.focus(&self.bar_focus[j], cx),
                    None => window.focus(&self.focus, cx),
                }
            }
            "escape" => window.focus(&self.focus, cx),
            "r" | "n" => {
                let p = self.link.key_with(&k.key, k.modifiers.shift);
                self.apply_press(p, cx);
                window.focus(&self.focus, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Open all on an ended pane's session (BUG-085): starts its reconnect as its bar's Reconnect would. The caller
    /// never does this for PROD (that needs the pane's own second press).
    pub fn begin_reconnect(&mut self, cx: &mut Context<Self>) -> Option<crate::reconnect::Request> {
        let req = self.link.begin();
        cx.notify();
        req
    }

    fn apply_press(&mut self, p: Press, cx: &mut Context<Self>) {
        match p {
            Press::Run(Ask::Reconnect) => {
                if let Some(req) = self.link.begin() {
                    cx.emit(TerminalEvent::ReconnectRequested(req));
                }
            }
            Press::Run(Ask::Duplicate) => cx.emit(TerminalEvent::DuplicateRequested),
            Press::Run(Ask::Close) => cx.emit(TerminalEvent::CloseRequested),
            Press::Armed(_) | Press::Ignored => {}
        }
        cx.notify();
    }

    /// Starts the pane's next session (SSH-012) in place of the ended one, with the same grid size. The earlier
    /// scrollback is carried over as plain text under a "— reconnected HH:MM —" line; nothing is sent to the new
    /// session. The earlier session, its sign-in pane and its find state are dropped.
    pub fn restart(
        &mut self,
        launch: Launch,
        identity: Identity,
        cx: &mut Context<Self>,
    ) -> std::io::Result<()> {
        let hhmm = crate::reconnect::clock_hhmm();
        let marker = crate::reconnect::marker(&identity, &hhmm);
        let prelude = myxterm_terminal::reconnect_prelude(&self.session.transcript(), &marker);
        let size = self.session.size();
        let (inbox, notify) = notice_inbox();
        #[cfg(unix)]
        let mut system = None;
        let (session, auth) = match launch {
            Launch::Pty(cmd) => (Session::spawn_seeded(&cmd, size, &prelude, notify)?, None),
            #[cfg(unix)]
            Launch::SystemSsh { cmd, plan } => {
                system = Some(plan);
                (Session::spawn_seeded(&cmd, size, &prelude, notify)?, None)
            }
            Launch::Stream(spec) => (
                Session::spawn_stream_seeded(spec, size, &prelude, notify)?,
                None,
            ),
            Launch::Engine {
                spec,
                requests,
                prod,
            } => (
                Session::spawn_stream_seeded(spec, size, &prelude, notify)?,
                Some((requests, prod)),
            ),
        };
        // The old inbox goes with its task, so a late notice from the old session can't reach this one.
        self._io = Self::pump(inbox, cx);
        self.session = session;
        self.attach_zmodem(cx);
        self.type_ahead.discard();
        self.auth = None;
        self.opened = std::time::Instant::now();
        self._auth_events = None;
        #[cfg(unix)]
        {
            // The earlier ssh's askpass thread stops; the new one gets its own.
            self._system = None;
            if let Some(plan) = system {
                self.start_system_sign_in(*plan, cx);
            }
        }
        if let Some((requests, prod)) = auth {
            self.attach_auth(requests, prod, false, cx);
        }
        self.title = identity.default_title();
        self.notes = initial_notes(&identity);
        self.identity = identity;
        self.exited = false;
        self.cwd = None;
        self.break_note = None;
        self.pending_paste = None;
        self.marked = None;
        if let Some(bar) = &self.find {
            bar.update(cx, |b, cx| b.set_result(None, cx));
        }
        self.link.started();
        // A running log continues on the new session: in a new file, or for an appending log in the same file
        // (SESSION_LOGGING_R1 M2: "if the file exists" applies once per pane, never to its own earlier file).
        if let Some(old) = self.log.take() {
            let (mut settings, names, forced) =
                (old.settings.clone(), old.names.clone(), old.forced);
            if settings.if_exists == myxterm_sessions::LogIfExists::Append {
                settings.resume = old.path.clone();
            }
            drop(old);
            if let Err(e) = self.start_logging(&settings, names, forced, cx) {
                cx.emit(TerminalEvent::Log(crate::session_log::Tell::Warn(e)));
            }
        }
        cx.emit(TerminalEvent::TitleChanged);
        cx.emit(TerminalEvent::Attention);
        cx.notify();
        Ok(())
    }

    /// Starts logging what this pane receives (TERM-014). The file is created off the UI thread; the strip shows LOG
    /// once it is open, or the failure. Demo mode never logs. With "lock input on failure", the session's input
    /// lock is set by the logger itself the moment a write fails, so no keystroke slips through before the UI hears.
    pub fn start_logging(
        &mut self,
        settings: &crate::app_settings::LogSettings,
        names: myxterm_sessionlog::Names,
        forced: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        crate::app_settings::logging_allowed().map_err(str::to_string)?;
        if !self.session.can_observe_output() {
            return Err(
                "Can't log this pane: output of local shells can't be logged on this platform yet."
                    .into(),
            );
        }
        self.end_log();
        let config = settings.config(Some(self.session.input_lock()))?;
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<myxterm_sessionlog::Event>();
        let logger = myxterm_sessionlog::start(config, names.clone(), move |e| {
            let _ = tx.unbounded_send(e);
        })
        .map_err(|e| format!("Can't start logging: {e}"))?;
        // Plain logs join soft-wrapped rows and apply a shell's redraw to the right row: they need the width, before
        // the first chunk and after every resize.
        logger.set_columns(self.session.size().cols);
        let mut tap = logger.tap();
        self.session
            .set_output_sink(Some(Box::new(move |b: &[u8]| tap.observe(b))))
            .map_err(|e| format!("Can't start logging: {e}"))?;
        let events = cx.spawn(async move |this, cx| {
            while let Some(e) = rx.next().await {
                if this.update(cx, |v, cx| v.on_log_event(e, cx)).is_err() {
                    break;
                }
            }
        });
        self.log = Some(PaneLog {
            logger,
            settings: settings.clone(),
            names,
            state: crate::session_log::LogState::Starting,
            path: None,
            forced,
            _events: events,
        });
        cx.notify();
        Ok(())
    }

    /// Stops logging (queued output is still written). Refused when a policy requires logging on this pane.
    pub fn stop_logging(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        if self.log.as_ref().is_some_and(|l| l.forced) {
            return Err(
                "Logging can't be stopped: a policy requires it for production sessions.".into(),
            );
        }
        self.end_log();
        cx.notify();
        Ok(())
    }

    /// After a failure: a new file, and input flows again once it is open.
    pub fn retry_logging(&mut self, cx: &mut Context<Self>) {
        if let Some(l) = &mut self.log {
            l.logger.retry();
            cx.notify();
        }
    }

    fn end_log(&mut self) {
        if let Some(l) = self.log.take() {
            let _ = self.session.set_output_sink(None);
            drop(l);
            // Stopping resolves a failure: whatever the logger locked is unlocked.
            self.session
                .input_lock()
                .store(false, std::sync::atomic::Ordering::Release);
        }
    }

    fn on_log_event(&mut self, e: myxterm_sessionlog::Event, cx: &mut Context<Self>) {
        let (state, tell) = crate::session_log::on_event(&e);
        if let Some(l) = self.log.as_mut()
            && let myxterm_sessionlog::Event::Opened { path }
            | myxterm_sessionlog::Event::Rotated { path }
            | myxterm_sessionlog::Event::Resumed { path, .. } = &e
        {
            l.path = Some(path.clone());
        }
        if let (Some(l), Some(s)) = (self.log.as_mut(), state) {
            l.state = s;
        }
        if let Some(t) = tell {
            cx.emit(TerminalEvent::Log(t));
        }
        cx.notify();
    }

    /// The pane's log state, when logging.
    pub fn log_state(&self) -> Option<&crate::session_log::LogState> {
        self.log.as_ref().map(|l| &l.state)
    }

    /// The user ended this pane's session (tab menu Disconnect): the process or connection is closed, the screen
    /// stays, and the reconnect bar shows "disconnected by you". Never reconnects by itself.
    pub fn disconnect(&mut self, cx: &mut Context<Self>) {
        if self.exited {
            return;
        }
        self.session.shut_down();
        self.drop_type_ahead(cx);
        self.auth = None;
        self._auth_events = None;
        // System OpenSSH: the askpass thread and its socket stop with the ssh they answer (VAULT-101).
        #[cfg(unix)]
        {
            self._system = None;
        }
        self.exited = true;
        self.link.disconnected_by_user();
        cx.emit(TerminalEvent::Exited);
        cx.emit(TerminalEvent::Attention);
        cx.notify();
    }

    /// The reconnect couldn't be started: the bar shows why and offers it again.
    pub fn reconnect_failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.link.failed(error);
        cx.notify();
    }

    /// A sign-in card waits in this pane (the tab shows a badge; the card never takes focus from another tab).
    /// How far this pane got since it was started, for the bulk-connect queue (RC2 S12.07).
    pub fn queue_state(&self, cx: &App) -> crate::cold::PaneState {
        crate::cold::PaneState {
            exited: self.exited,
            by_user: self.link.is_by_user(),
            attention: self.zmodem_attention(),
            auth: self.auth.as_ref().map(|a| a.read(cx).sign_in_facts()),
            unreported_ssh: matches!(self.identity, Identity::Ssh(_) | Identity::Mosh { .. }),
            age: self.opened.elapsed(),
        }
    }

    pub fn needs_attention(&self, cx: &App) -> bool {
        self.auth
            .as_ref()
            .is_some_and(|a| a.read(cx).needs_attention())
            || self.zmodem_attention()
    }

    /// Until a built-in-engine shell is open, typed input is dropped, never queued for the remote shell (a password
    /// typed into the terminal instead of the card must not reach the shell later).
    fn input_blocked(&self, cx: &App) -> bool {
        self.auth
            .as_ref()
            .is_some_and(|a| a.read(cx).blocks_input())
    }

    /// Keys typed while [`Self::input_blocked`]: kept for the shell while the engine connects without a card
    /// (BUG-083); otherwise dropped. Returns whether they were kept.
    fn hold_type_ahead(&mut self, bytes: &[u8], cx: &mut Context<Self>) -> bool {
        let fate = self.auth.as_ref().map(|a| a.read(cx).type_ahead());
        if self.exited || fate != Some(TypeAheadFate::Hold) {
            self.drop_type_ahead(cx);
            return false;
        }
        self.type_ahead.hold(bytes);
        true
    }

    /// The sign-in moved: kept type-ahead goes to the shell once it is open, or is dropped for good if a card came up
    /// or the attempt failed.
    fn settle_type_ahead(&mut self, cx: &mut Context<Self>) {
        if self.type_ahead.is_empty() {
            return;
        }
        match self.auth.as_ref().map(|a| a.read(cx).type_ahead()) {
            Some(TypeAheadFate::Hold) => {}
            Some(TypeAheadFate::Send) if !self.exited => {
                let (bytes, over) = self.type_ahead.take();
                if !bytes.is_empty() {
                    self.session.scroll_to_bottom();
                    self.session.write(bytes);
                }
                if over > 0 {
                    self.add_note(
                        NoteLevel::Info,
                        format!(
                            "{over} typed character{} not sent: more was typed while connecting than is kept.",
                            if over == 1 { " was" } else { "s were" }
                        ),
                        cx,
                    );
                }
            }
            _ => self.drop_type_ahead(cx),
        }
    }

    /// Drops kept type-ahead, never to be sent; the pane says how much there was.
    fn drop_type_ahead(&mut self, cx: &mut Context<Self>) {
        let n = self.type_ahead.discard();
        if n > 0 {
            self.add_note(NoteLevel::Info, type_ahead_note(n), cx);
        }
    }

    /// Typed input was just dropped by [`Self::input_blocked`]: if a sign-in card is up, that was type-ahead, and the
    /// card's guard counts it (no key decides the card while typing goes on) and says typing was paused (BUG-066).
    fn input_held_back(&mut self, cx: &mut Context<Self>) {
        if let Some(a) = self.auth.clone() {
            a.update(cx, |a, cx| a.typing_held_back(cx));
        }
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// The last directory the shell reported with OSC 7, if any (unverified: the host is the shell's claim).
    pub fn cwd(&self) -> Option<&myxterm_terminal::WorkingDir> {
        self.cwd.as_ref()
    }

    /// A mouse press in the terminal started a text selection (tests: a press on a divider must never do this).
    #[cfg(test)]
    pub(crate) fn is_selecting(&self) -> bool {
        self.selecting
    }

    pub fn exited(&self) -> bool {
        self.exited
    }

    /// The shell's process id when this is a live local shell (for the idle check at close, S3.01).
    pub fn local_shell_pid(&self) -> Option<u32> {
        if self.exited || !matches!(self.identity, Identity::Local { .. }) {
            return None;
        }
        self.session.child_pid()
    }

    pub fn set_broadcast(&mut self, on: bool) {
        self.broadcast = on;
    }

    /// Input mirrored from another pane (multi-input). Never re-broadcast.
    pub fn send_input(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        if self.exited || self.input_blocked(cx) {
            return;
        }
        self.session.scroll_to_bottom();
        self.session.write(bytes.to_vec());
        cx.notify();
    }

    /// A paste mirrored from another pane (multi-input), confirmed there by that pane's rules. A PROD pane asks again
    /// for anything its own guard would ask for (BUG-021): a non-PROD source never asks for one line ending in Enter.
    pub fn send_paste(&mut self, text: &str, cx: &mut Context<Self>) {
        if self.exited || self.input_blocked(cx) {
            return;
        }
        let prod = self.link.prod();
        let check = crate::paste_guard::check(text);
        if prod && check.needs_confirm(true) {
            self.pending_paste = Some(PendingPaste {
                text: text.to_string(),
                check,
                prod,
                mirrored: true,
            });
            cx.emit(TerminalEvent::Attention);
            cx.notify();
            return;
        }
        self.session.scroll_to_bottom();
        self.session.paste(text);
        cx.notify();
    }

    /// Writes user input to this pane's PTY and, while broadcasting, reports it for the other panes.
    fn typed(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        if self.input_blocked(cx) {
            if !self.hold_type_ahead(&bytes, cx) {
                self.input_held_back(cx);
            }
            return;
        }
        // Kept type-ahead always goes first (the shell just opened and its event may not have been handled yet).
        self.settle_type_ahead(cx);
        if self.broadcast {
            cx.emit(TerminalEvent::Input(bytes.clone()));
        }
        self.typed_at = Some(std::time::Instant::now());
        self.session.write(bytes);
    }

    fn pasted(&mut self, text: &str, cx: &mut Context<Self>) {
        if self.input_blocked(cx) {
            // A paste isn't kept (how it is framed depends on the remote shell's mode); keys typed around it would
            // then arrive without it, so they go too (BUG-083).
            self.drop_type_ahead(cx);
            self.input_held_back(cx);
            return;
        }
        self.settle_type_ahead(cx);
        if self.broadcast {
            cx.emit(TerminalEvent::Pasted(text.to_string()));
        }
        self.session.paste(text);
    }

    /// The frames painted since the last call: (grid size of the screen drawn, session grid size then).
    #[cfg(test)]
    pub(crate) fn take_drawn_frames(&mut self) -> Vec<((u16, u16), (u16, u16))> {
        std::mem::take(&mut self.drawn_frames)
    }

    pub fn grid_size(&self) -> (u16, u16) {
        let s = self.session.size();
        (s.cols, s.rows)
    }

    /// One wake-up's notices. Each kind arrives once until it is taken here (output: until the next frame takes it,
    /// see [`TerminalView::take_frame_damage`]), so under a flood this runs once per frame for a shown pane and once
    /// in all for a pane that isn't drawn.
    fn handle(&mut self, got: NoticeSet, cx: &mut Context<Self>) {
        let mut redraw = false;
        if got.contains(Notice::Bell) {
            // Coalesced until taken; the bell itself isn't signalled yet.
            self.session.take_bell();
        }
        // OSC 7 (TERM-011): kept for the Files panel, which checks the host before acting on it.
        // Coalesced on the PTY side: one notice per batch of reports; take the latest.
        if got.contains(Notice::Cwd)
            && let Some(wd) = self.session.take_cwd()
            && self.cwd.as_ref() != Some(&wd)
        {
            self.cwd = Some(wd);
            cx.emit(TerminalEvent::CwdChanged);
        }
        // The latest title only, at most MAX_TITLE_CHARS; listeners hear about it only when it really changed (a
        // program that sets the same title on every prompt, or floods titles, doesn't redraw the window chrome).
        if got.contains(Notice::Title)
            && let Some(t) = self.session.take_title()
            && let Some(title) = next_title(&self.title, t, || self.identity.default_title())
        {
            self.title = title;
            cx.emit(TerminalEvent::TitleChanged);
            redraw = true;
        }
        // OSC 52 clipboard writes (tmux, vim, neovim "yank to system clipboard"): applied only when the request
        // arrived within 3 s after you typed in this pane, and only up to 1 MB, so a remote program can't replace
        // your clipboard on its own. Its own notice, so a pane that isn't drawn is judged when the request arrives
        // too. Reads are never answered (REG-014).
        if got.contains(Notice::Clipboard)
            && let Some(req) = self.session.take_clipboard_request()
            && osc52_allowed(self.typed_at, req.at, req.text.len())
        {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(req.text));
        }
        if got.contains(Notice::Exited) {
            self.exited = true;
            // The connection ended before its shell opened: what was typed meanwhile is never sent (BUG-083).
            self.drop_type_ahead(cx);
            self.zmodem_session_ended();
            self.link.dropped(self.session.exit_reason());
            cx.emit(TerminalEvent::Exited);
            redraw = true;
        }
        if got.contains(Notice::Damage) {
            // A pane that isn't drawn gets no frame to arm the flush timer from: do it here for its one notice.
            self.arm_sync_timer(cx);
            redraw = true;
        }
        if redraw {
            cx.notify();
        }
    }

    /// Start of a frame: takes the session's pending output notice, which re-arms it, before the screen is read. So
    /// output parsed before this point is in the frame, and output parsed after it wakes the view again; never
    /// neither. Keep it unconditional in `render`: a shown pane that got an output notice must come through here, or
    /// it stops updating. Also what the output notice used to do per chunk, now once per frame: a synchronized
    /// update whose deadline passed while the pane wasn't drawn is applied, the flush timer is armed (an update
    /// opened by a chunk that sent no notice of its own would otherwise stay open if the program went quiet), and
    /// the links under the pointer and the keyboard focus are re-read.
    fn take_frame_damage(&mut self, cx: &mut Context<Self>) {
        let mut changed = self.session.take_damage();
        // While the timer is armed it does the flushing (also for a pane that isn't drawn).
        if self.sync_timer.is_none()
            && let Some(deadline) = self.session.sync_deadline()
        {
            if deadline <= std::time::Instant::now() {
                changed |= self.session.flush_sync();
            }
            self.arm_sync_timer(cx);
        }
        if changed {
            self.refresh_links();
        }
    }

    /// Output may have redrawn the cells under the pointer or the focused link with another target: re-read them so
    /// the plate always shows what a click would open (R2 N2). Called while a frame is built (no `notify`: the frame
    /// that is being built shows the result).
    fn refresh_links(&mut self) {
        if let Some((col, row)) = self.hover_cell {
            // A new target is a new handle, so a changed link is a changed key.
            let fresh = self.session.link_at(col, row);
            self.apply_hover(fresh);
        }
        if let Some((links, idx)) = &self.link_focus {
            let focused = links.get(*idx).map(|h| (h.key.clone(), h.uri.clone()));
            let fresh = self.session.visible_links();
            if fresh.is_empty() {
                self.link_focus = None;
                self.session
                    .set_link_hover(self.hover_link.as_ref().map(|h| h.key.clone()));
                return;
            }
            let i = focused
                .and_then(|(k, u)| fresh.iter().position(|h| h.key == k && h.uri == u))
                .unwrap_or(0);
            self.session.set_link_hover(Some(fresh[i].key.clone()));
            self.link_focus = Some((fresh, i));
        }
    }

    /// A local PTY's synchronized update (DEC 2026) left open is flushed when its deadline passes, even if the
    /// program goes quiet: one timer, only while an update is open (no polling).
    fn arm_sync_timer(&mut self, cx: &mut Context<Self>) {
        if self.sync_timer.is_some() {
            return;
        }
        let Some(deadline) = self.session.sync_deadline() else {
            return;
        };
        self.sync_timer = Some(cx.spawn(async move |this, cx| {
            let mut deadline = deadline;
            loop {
                let wait = deadline.saturating_duration_since(std::time::Instant::now())
                    + std::time::Duration::from_millis(1);
                cx.background_executor().timer(wait).await;
                let next = this
                    .update(cx, |v, cx| {
                        if v.session.flush_sync() {
                            cx.notify();
                        }
                        let next = v.session.sync_deadline();
                        if next.is_none() {
                            v.sync_timer = None;
                        }
                        next
                    })
                    .ok()
                    .flatten();
                match next {
                    Some(d) => deadline = d,
                    None => break,
                }
            }
        }));
    }

    /// Called from the canvas prepaint with the real bounds: fits the grid to the pane. When that resized the grid,
    /// returns the resized screen for this frame to draw (BUG-086): the frame read the screen in `render`, before
    /// the resize, and GPUI drops a `notify` made while a frame is drawn, so drawing the earlier screen would leave
    /// the old size's rows and cursor in the new bounds until more output arrived. One extra read per size change;
    /// none in steady state.
    fn layout(
        &mut self,
        bounds: Bounds<Pixels>,
        cell_w: Pixels,
        line_h: Pixels,
        scale: f32,
    ) -> Option<Snapshot> {
        self.bounds = Some(bounds);
        self.cell = (cell_w, line_h);
        let (pad_x, pad_y) = padding(scale);
        self.pad = (px(pad_x), px(pad_y));
        let (cols, rows) = grid_dims(
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
            f32::from(cell_w),
            f32::from(line_h),
            scale,
        );
        let new = Size {
            cols,
            rows,
            cell_width: f32::from(cell_w) as u16,
            cell_height: f32::from(line_h) as u16,
        };
        if new == self.session.size() || self.resize_held {
            return None;
        }
        self.session.resize(new);
        if let Some(l) = &self.log {
            l.logger.set_columns(self.session.size().cols);
        }
        // Too small to apply (the session keeps its size): the screen read in `render` is still the right one.
        if self.session.size() != new {
            return None;
        }
        let snapshot = self.session.snapshot(&self.palette);
        self.last_cursor = snapshot.cursor.map(|c| (c.col, c.row));
        Some(snapshot)
    }

    /// Holds the grid at its current size while a split divider is dragged; releasing applies the final size on the
    /// next frame (one window change per drag, never one per mouse event).
    pub fn hold_resize(&mut self, hold: bool, cx: &mut Context<Self>) {
        if self.resize_held != hold {
            self.resize_held = hold;
            if !hold {
                cx.notify();
            }
        }
    }

    /// How many columns this pane would have at `width` logical px (`None` before its first layout). The same
    /// arithmetic as the real fit ([`grid_dims`], with the padding snapped at the last layout), for the "narrower
    /// than 80 columns" note.
    pub fn cols_at(&self, width: f32) -> Option<u16> {
        self.bounds?;
        let cell = f32::from(self.cell.0);
        if cell <= 0.0 {
            return None;
        }
        let w = (width - 2.0 * f32::from(self.pad.0)).max(0.0);
        Some(((w / cell) + 1e-3).floor().clamp(2.0, 1000.0) as u16)
    }

    fn cell_at(&self, pos: Point<Pixels>) -> (u16, u16) {
        let Some(b) = self.bounds else { return (0, 0) };
        let x = (f32::from(pos.x - b.origin.x - self.pad.0)) / f32::from(self.cell.0);
        let y = (f32::from(pos.y - b.origin.y - self.pad.1)) / f32::from(self.cell.1);
        (x.max(0.0) as u16, y.max(0.0) as u16)
    }

    fn key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        self.bar_key_taken = false;
        if !self.focus.is_focused(window) {
            // Focus is in a child (the find bar): its keys must never reach the PTY.
            return;
        }
        if std::env::var_os("MYXTERM_DEBUG_KEYS").is_some() {
            // Opt-in diagnostics; never on by default (typed secrets must not reach logs).
            eprintln!(
                "key: key={:?} key_char={:?} mods={:?} held={} prefer_char={}",
                k.key, k.key_char, k.modifiers, ev.is_held, ev.prefer_character_input
            );
        }
        if k.modifiers.platform {
            // macOS: ⌘ shortcuts are app actions (UI_SPEC §6). Windows/Linux: the Win/Super key belongs to the OS.
            return;
        }
        // A ZMODEM transfer owns the connection (XFER-101): Ctrl+C cancels it, other keys are not sent.
        if self.zmodem_key(
            &k.key,
            k.modifiers.control,
            k.modifiers.shift,
            k.modifiers.alt,
            cx,
        ) {
            cx.stop_propagation();
            return;
        }
        if let Some(chord) = clip_chord(
            &k.key,
            k.modifiers.control,
            k.modifiers.shift,
            k.modifiers.alt,
            cfg!(target_os = "macos"),
        ) {
            match chord {
                ClipChord::Copy => self.copy(&Copy, window, cx),
                ClipChord::Paste => self.paste(&Paste, window, cx),
            }
            cx.stop_propagation();
            return;
        }
        if self.link_card.is_some() || self.link_focus.is_some() {
            // A held key never walks through a card or the link list (R2 N3).
            if !ev.is_held {
                self.link_key(k, cx);
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if let Some(p) = &self.pending_paste {
            match k.key.as_str() {
                "enter" => {
                    let (text, mirrored) = (p.text.clone(), p.mirrored);
                    self.pending_paste = None;
                    if mirrored {
                        // Already sent to the other panes by the one it came from: this pane only.
                        if !self.exited && !self.input_blocked(cx) {
                            self.session.scroll_to_bottom();
                            self.session.paste(&text);
                        }
                    } else {
                        self.pasted(&text, cx);
                    }
                }
                "escape" => self.pending_paste = None,
                _ => {}
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        // Shift+PgUp / Shift+PgDn page through the scrollback on the primary screen (issue #175); on the alternate
        // screen they fall through to the program as before. Also in an exited pane: its output stays readable.
        if self.marked.is_none()
            && let Some(lines) = scroll_key(
                &k.key,
                Mods {
                    ctrl: k.modifiers.control,
                    alt: k.modifiers.alt,
                    shift: k.modifiers.shift,
                },
                k.modifiers.platform,
                self.session.alt_screen(),
                self.session.size().rows,
            )
        {
            self.session.scroll(lines);
            self.sb_poke(cx);
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if self.exited {
            // Reconnect bar keys (SSH-012). Nothing runs in the pane, so no key is taken from a shell. Tab and
            // Shift+Tab reach the bar's buttons (RC1 S7.04).
            if k.key == "tab" && !k.modifiers.control && !k.modifiers.alt {
                if let Some(j) =
                    crate::reconnect::bar_tab(None, k.modifiers.shift, self.bar_focus.len())
                {
                    window.focus(&self.bar_focus[j], cx);
                }
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if !k.modifiers.control && !k.modifiers.alt && !k.modifiers.function {
                let p = self
                    .link
                    .key_with(&k.key.to_ascii_lowercase(), k.modifiers.shift);
                // The same keystroke may also arrive as committed text (macOS text input): count it once, or a
                // PROD pane would arm and confirm on a single press. Only a key the bar used counts.
                self.bar_key_taken = !matches!(p, crate::reconnect::Press::Ignored);
                self.apply_press(p, cx);
            }
            cx.stop_propagation();
            return;
        }
        if self.marked.is_some() {
            return; // An IME composition is in progress: every key belongs to the input method.
        }
        let mods = Mods {
            ctrl: k.modifiers.control,
            alt: k.modifiers.alt,
            shift: k.modifiers.shift,
        };
        // Plain text goes through the OS text-input system (EntityInputHandler below), which gives correct results for
        // every keyboard layout, dead keys, IME, dictation and accessibility tools. So does AltGr text on Windows, which
        // arrives as Ctrl+Alt plus the layout's character (BUG-067, `platform::CTRL_ALT_IS_ALTGR`): left unhandled, the
        // key becomes WM_CHAR. Only control/navigation keys and Ctrl/Meta chords are translated here.
        // "Option as Meta" (S14.02): which side is held is read only for an Alt press under Left/Right.
        let setting = option_as_meta();
        let meta = mods.alt
            && keys::meta_applies(
                setting,
                if matches!(setting, OptionAsMeta::Left | OptionAsMeta::Right) {
                    myxterm_kbd_probe::option_keys()
                } else {
                    None
                },
            );
        if let keys::Route::Bytes(bytes) = keys::route(
            &k.key,
            k.key_char.as_deref(),
            mods,
            self.session.app_cursor(),
            meta,
            crate::platform::CTRL_ALT_IS_ALTGR,
        ) {
            self.session.scroll_to_bottom();
            self.session.selection_clear();
            self.typed(bytes, cx);
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        // A press always starts afresh: a thumb drag whose release was never seen ends here.
        self.sb.drag = None;
        if ev.click_count == 1 && !ev.modifiers.secondary(cx) && self.sb_mouse_down(ev.position, cx)
        {
            return;
        }
        let (col, row) = self.cell_at(ev.position);
        // ⌘-click (Ctrl-click on Windows/Linux): an OSC 8 link goes through the scheme policy (TERM-008); a plain web
        // address gets the link card first and opens in the browser on Enter (TERM-107, S3.08).
        if ev.modifiers.secondary(cx) && ev.click_count == 1 {
            if let Some(hit) = self.link_under(ev.position) {
                // Only the target the plate showed may open: if output changed it since, show the new one first.
                let shown = self
                    .hover_link
                    .as_ref()
                    .is_some_and(|h| h.key == hit.key && h.uri == hit.uri);
                if shown {
                    self.activate_link(hit, cx);
                } else {
                    self.hover_cell = Some(self.cell_at(ev.position));
                    self.set_hover(Some(hit), cx);
                    self.break_note = Some(StripNote::new(
                        "Check the link address shown, then click again",
                        false,
                    ));
                }
                return;
            }
            let snap = self.session.snapshot(&self.palette);
            if let Some(url) = snap
                .lines
                .get(usize::from(row))
                .and_then(|l| url_at(&l.text, usize::from(col)))
            {
                // The usual link card first (S3.08): Enter opens, C copies, Esc cancels. Never opened by the click.
                let local = matches!(self.identity, Identity::Local { .. });
                let host = gethostname::gethostname().to_string_lossy().into_owned();
                self.link_card = Some(LinkCard {
                    action: myxterm_terminal::links::decide_plain(&url, local, &host),
                    text: url.clone(),
                    uri: url,
                });
                self.link_armed_at = Some(std::time::Instant::now());
                cx.notify();
                return;
            }
        }
        let kind = match ev.click_count {
            2 => SelectKind::Word,
            n if n >= 3 => SelectKind::Line,
            _ if ev.modifiers.alt => SelectKind::Block,
            _ => SelectKind::Simple,
        };
        self.session.selection_start(col, row, kind);
        self.selecting = true;
        cx.notify();
    }

    fn mouse_move(&mut self, ev: &MouseMoveEvent, _window: &mut Window, cx: &mut Context<Self>) {
        // A selection only follows the button that started it: a move without it (the release was missed) ends
        // it, and a drag of something else (a split divider, files) never extends it.
        if self.selecting && ev.pressed_button != Some(MouseButton::Left) {
            self.selecting = false;
        }
        if self.sb.drag.is_some() {
            // The thumb drag follows the pointer through a window listener (see `render`), also outside the pane.
            return;
        }
        if ev.pressed_button.is_none() {
            self.sb_set_hover(self.sb_near(ev.position), cx);
        }
        if self.selecting && !cx.has_active_drag() {
            let (col, row) = self.cell_at(ev.position);
            self.session.selection_update(col, row);
            cx.notify();
        } else if ev.pressed_button.is_none() {
            let hit = self.link_under(ev.position);
            self.hover_cell = hit.as_ref().map(|_| self.cell_at(ev.position));
            self.set_hover(hit, cx);
        }
    }

    /// The OSC 8 link under a window position, if the position is on a grid cell.
    fn link_under(&self, pos: Point<Pixels>) -> Option<LinkHit> {
        let b = self.bounds?;
        let x = f32::from(pos.x - b.origin.x - self.pad.0);
        let y = f32::from(pos.y - b.origin.y - self.pad.1);
        if x < 0.0 || y < 0.0 {
            return None;
        }
        let (col, row) = self.cell_at(pos);
        let size = self.session.size();
        if col >= size.cols || row >= size.rows {
            return None;
        }
        self.session.link_at(col, row)
    }

    fn set_hover(&mut self, hit: Option<LinkHit>, cx: &mut Context<Self>) {
        if self.apply_hover(hit) {
            cx.notify();
        }
    }

    /// Makes `hit` the hovered link; whether it changed.
    fn apply_hover(&mut self, hit: Option<LinkHit>) -> bool {
        if hit.as_ref().map(|h| &h.key) == self.hover_link.as_ref().map(|h| &h.key) {
            return false;
        }
        if self.link_focus.is_none() {
            self.session
                .set_link_hover(hit.as_ref().map(|h| h.key.clone()));
        }
        self.hover_link = hit;
        true
    }

    /// A deliberate activation (⌘/Ctrl-click, or Enter on a focused link). Remote output alone never gets here.
    fn activate_link(&mut self, hit: LinkHit, cx: &mut Context<Self>) {
        let local = matches!(self.identity, Identity::Local { .. });
        let host = gethostname::gethostname().to_string_lossy().into_owned();
        match myxterm_terminal::links::decide(&hit.uri, &hit.text, local, &host) {
            LinkAction::Open => cx.open_url(&hit.uri),
            action => {
                self.link_card = Some(LinkCard {
                    uri: hit.uri,
                    text: hit.text,
                    action,
                });
                self.link_armed_at = Some(std::time::Instant::now());
            }
        }
        cx.notify();
    }

    /// Keys while a link card or link focus is up: nothing reaches the shell.
    fn link_key(&mut self, k: &gpui::Keystroke, cx: &mut Context<Self>) {
        let plain = !k.modifiers.control && !k.modifiers.alt && !k.modifiers.platform;
        let key = k.key.as_str();
        let armed = self
            .link_armed_at
            .is_none_or(|t| t.elapsed() >= std::time::Duration::from_millis(400));
        if key == "enter" && !armed {
            return;
        }
        if let Some(card) = &self.link_card {
            let uri = card.uri.clone();
            match key {
                "escape" => self.link_card = None,
                "enter" if plain => match &card.action {
                    LinkAction::Confirm(_) => {
                        cx.open_url(&uri);
                        self.link_card = None;
                    }
                    LinkAction::Reveal(path) => {
                        cx.reveal_path(path);
                        self.link_card = None;
                    }
                    // Copy-first and refused cards have no Enter action (R1 M6): no default that opens.
                    _ => {}
                },
                "c" if plain => {
                    cx.write_to_clipboard(ClipboardItem::new_string(uri));
                    self.link_card = None;
                    self.break_note = Some(StripNote::new("Link address copied", false));
                }
                "o" if plain && card.action == LinkAction::CopyFirst => {
                    cx.open_url(&uri);
                    self.link_card = None;
                }
                _ => {}
            }
            return;
        }
        let Some((links, idx)) = self.link_focus.as_mut() else {
            return;
        };
        let n = links.len();
        match key {
            "tab" if k.modifiers.shift => *idx = (*idx + n - 1) % n,
            "tab" | "down" | "right" => *idx = (*idx + 1) % n,
            "up" | "left" => *idx = (*idx + n - 1) % n,
            "escape" => {
                self.link_focus = None;
                self.session
                    .set_link_hover(self.hover_link.as_ref().map(|h| h.key.clone()));
                return;
            }
            "c" if plain => {
                cx.write_to_clipboard(ClipboardItem::new_string(links[*idx].uri.clone()));
                self.break_note = Some(StripNote::new("Link address copied", false));
                return;
            }
            "enter" if plain => {
                let hit = links[*idx].clone();
                self.link_focus = None;
                self.session.set_link_hover(None);
                self.activate_link(hit, cx);
                return;
            }
            _ => return,
        }
        self.session.set_link_hover(Some(links[*idx].key.clone()));
    }

    /// Links on screen… (palette): keyboard focus on the first link; Tab / arrows move, Enter activates.
    fn focus_links(&mut self, _: &FocusLinks, _window: &mut Window, cx: &mut Context<Self>) {
        let links = self.session.visible_links();
        if links.is_empty() {
            self.break_note = Some(StripNote::new("No links on screen", false));
        } else {
            self.session.set_link_hover(Some(links[0].key.clone()));
            self.link_focus = Some((links, 0));
            self.link_armed_at = Some(std::time::Instant::now());
        }
        cx.notify();
    }

    fn jump_prompt(&mut self, older: bool, cx: &mut Context<Self>) {
        if !self.session.jump_prompt(older) {
            self.break_note = Some(StripNote::new(
                if older {
                    "No earlier prompt (needs shell integration, OSC 133)"
                } else {
                    "No later prompt"
                },
                false,
            ));
        } else {
            self.break_note = None;
        }
        cx.notify();
    }

    fn copy_last_output(
        &mut self,
        _: &CopyLastOutput,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.break_note = Some(
            match self.session.last_command_output() {
                Some(text) => {
                    let lines = text.lines().count();
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    (
                        format!(
                            "Copied {lines} line{} of output",
                            if lines == 1 { "" } else { "s" }
                        ),
                        false,
                    )
                }
                None => (
                    "No command output found (needs shell integration, OSC 133)".into(),
                    false,
                ),
            }
            .into(),
        );
        cx.notify();
    }

    fn mouse_up(&mut self, _ev: &MouseUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.sb_release(cx);
        // "Copy on select" (TERM-124): the selection just finished with the mouse goes to the clipboard. A plain
        // click selects nothing and leaves the clipboard alone.
        if copy_on_release(self.selecting, copy_on_select())
            && let Some(text) = self.session.selection_text()
        {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
        self.selecting = false;
        cx.notify();
    }

    /// A left release outside the terminal (over another pane, the strip or a divider): ends this pane's selection
    /// there too. Every other pane ignores it (no redraw for a click elsewhere).
    fn mouse_up_out(&mut self, ev: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.selecting {
            self.mouse_up(ev, window, cx);
        }
    }

    /// Right or middle click: "Paste with the mouse" (TERM-124), when Settings turns that button on. Never in a PROD
    /// pane (UI_SPEC §5: right-click paste off); the paste itself takes the same path as ⌘V / Ctrl+Shift+V, so a
    /// multi-line or hidden-character paste still waits for Enter.
    fn mouse_paste(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let right = ev.button == MouseButton::Right;
        // The same PROD state as every other guard of the pane (kept current by `rebind_safety`).
        let prod = self.link.prod();
        match click_paste(mouse_paste_setting(), right, prod) {
            ClickPaste::Ignore => {}
            ClickPaste::RefusedProd => {
                window.focus(&self.focus, cx);
                self.break_note = Some(prod_paste_note(cfg!(target_os = "macos")));
                cx.notify();
            }
            ClickPaste::Paste => {
                window.focus(&self.focus, cx);
                let text = cx.read_from_clipboard().and_then(|i| i.text());
                self.paste_text(text, cx);
            }
        }
    }

    fn scroll_wheel(&mut self, ev: &ScrollEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let line_h = self.cell.1;
        self.scroll_acc += f32::from(ev.delta.pixel_delta(line_h).y) / f32::from(line_h);
        let lines = self.scroll_acc.trunc();
        if lines == 0.0 {
            return;
        }
        self.scroll_acc -= lines;
        if self.session.alt_screen() {
            // While sign-in holds input back (a card is up), the wheel sends no arrow keys either.
            if self.link_card.is_some() || self.link_focus.is_some() || self.input_blocked(cx) {
                return;
            }
            // Alternate screen (vim, less, htop): wheel becomes arrow keys, as most terminals do.
            let seq: &[u8] = if self.session.app_cursor() {
                if lines > 0.0 { b"\x1bOA" } else { b"\x1bOB" }
            } else if lines > 0.0 {
                b"\x1b[A"
            } else {
                b"\x1b[B"
            };
            for _ in 0..(lines.abs() as usize).min(50) {
                self.session.write(seq.to_vec());
            }
        } else {
            self.session.scroll(lines as i32);
            self.sb_poke(cx);
        }
        cx.notify();
    }

    /// Shows the overlay scrollbar for [`SB_LINGER`] more (issue #175). One one-shot timer per burst: it sleeps until
    /// the latest deadline, hides the bar and ends; nothing runs without input.
    fn sb_poke(&mut self, cx: &mut Context<Self>) {
        let (_, history) = self.session.scroll_position();
        if history == 0 || self.session.alt_screen() {
            return;
        }
        self.sb.until = Some(std::time::Instant::now() + SB_LINGER);
        if self.sb.timer.is_some() {
            return;
        }
        self.sb.timer = Some(cx.spawn(async move |this, cx| {
            loop {
                let wait = this
                    .update(cx, |v, _| {
                        v.sb.until
                            .map(|u| u.saturating_duration_since(std::time::Instant::now()))
                    })
                    .ok()
                    .flatten();
                match wait {
                    Some(w) if !w.is_zero() => cx.background_executor().timer(w).await,
                    _ => break,
                }
            }
            this.update(cx, |v, cx| {
                v.sb.until = None;
                v.sb.timer = None;
                cx.notify();
            })
            .ok();
        }));
    }

    /// The scrollbar's track in window px: (top, height).
    fn sb_track(&self) -> Option<(f32, f32)> {
        let b = self.bounds?;
        let h = f32::from(b.size.height) - 2.0 * SB_INSET;
        (h > 0.0).then_some((f32::from(b.origin.y) + SB_INSET, h))
    }

    /// The pointer is in the scrollbar's strip at the pane's right edge.
    fn sb_near(&self, pos: Point<Pixels>) -> bool {
        self.bounds.is_some_and(|b| {
            let (x, y) = (f32::from(pos.x), f32::from(pos.y));
            x >= f32::from(b.right()) - SB_HIT
                && x <= f32::from(b.right())
                && y >= f32::from(b.top())
                && y <= f32::from(b.bottom())
        })
    }

    /// The pointer entered or left the bar's strip: show it while there, then for [`SB_LINGER`].
    fn sb_set_hover(&mut self, near: bool, cx: &mut Context<Self>) {
        if self.sb.hover != near {
            self.sb.hover = near;
            if !near {
                self.sb_poke(cx);
            }
            cx.notify();
        }
    }

    /// A left press on the bar: on the thumb it starts a drag; on the track it pages toward the press. Whether the
    /// bar took the press (then no selection starts).
    fn sb_mouse_down(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) -> bool {
        if !self.sb_near(pos) || self.session.alt_screen() {
            return false;
        }
        let (offset, history) = self.session.scroll_position();
        let rows = self.session.size().rows;
        let Some((top, track)) = self.sb_track() else {
            return false;
        };
        let Some((t, h)) = thumb_geometry(history, rows, offset, track, SB_MIN_THUMB) else {
            return false;
        };
        let y = f32::from(pos.y) - top;
        if y >= t && y <= t + h {
            self.sb.drag = Some(y - t);
        } else {
            let page = i32::from(rows.max(1));
            self.session.scroll(if y < t { page } else { -page });
        }
        self.sb.hover = true;
        cx.notify();
        true
    }

    /// Tests elsewhere (the workspace): (scrollback offset, the thumb's centre in window px, a drag is held).
    #[cfg(test)]
    pub(crate) fn scrollbar_probe(&self) -> (usize, Option<Point<Pixels>>, bool) {
        let (offset, history) = self.session.scroll_position();
        let thumb = self
            .bounds
            .zip(self.sb_track())
            .and_then(|(b, (top, track))| {
                let (t, h) = thumb_geometry(
                    history,
                    self.session.size().rows,
                    offset,
                    track,
                    SB_MIN_THUMB,
                )?;
                Some(point(b.right() - px(4.0), px(top + t + h / 2.0)))
            });
        (offset, thumb, self.sb.drag.is_some())
    }

    /// The thumb follows a drag: the view scrolls so the thumb's top is where the pointer holds it.
    fn sb_drag_to(&mut self, y: Pixels, cx: &mut Context<Self>) {
        let Some(grab) = self.sb.drag else { return };
        let (offset, history) = self.session.scroll_position();
        let Some((top, track)) = self.sb_track() else {
            return;
        };
        let rows = self.session.size().rows;
        let Some((_, h)) = thumb_geometry(history, rows, offset, track, SB_MIN_THUMB) else {
            return;
        };
        let to = offset_for_thumb_top(history, f32::from(y) - top - grab, track, h);
        if to != offset {
            self.session.scroll_to_offset(to);
            cx.notify();
        }
    }

    fn sb_release(&mut self, cx: &mut Context<Self>) {
        if self.sb.drag.take().is_some() {
            self.sb_poke(cx);
            cx.notify();
        }
    }

    /// Removes note `i`; focus goes back to the terminal (the button had it, or the pointer was there).
    fn dismiss_note(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        if i < self.notes.len() {
            self.notes.remove(i);
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    fn dismiss_notes(
        &mut self,
        _: &DismissPaneNotes,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.notes.is_empty() {
            self.notes.clear();
            cx.notify();
        }
    }

    /// A note's button. "Start XQuartz" starts it off the UI thread, then says what to do next.
    fn note_action(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(n) = self.notes.get(i) else { return };
        let Some(NoteAction::StartXQuartz) = n.action else {
            return;
        };
        let started = n.clone();
        window.focus(&self.focus, cx);
        self.start_xquartz_for(started, cx);
    }

    /// The palette's "Start XQuartz" (the keyboard way: Tab in the terminal goes to the shell, X11_R3 G3). Replaces this
    /// pane's offer, or adds the outcome as a note when there is none.
    fn start_xquartz(&mut self, _: &StartXQuartz, _window: &mut Window, cx: &mut Context<Self>) {
        let offer = self
            .notes
            .iter()
            .find(|n| n.action == Some(NoteAction::StartXQuartz))
            .cloned();
        match offer {
            Some(n) => self.start_xquartz_for(n, cx),
            None => {
                let placeholder = Note {
                    level: NoteLevel::Info,
                    text: "Starting XQuartz…".into(),
                    action: None,
                };
                push_note(&mut self.notes, placeholder.clone());
                cx.notify();
                self.start_xquartz_for(placeholder, cx);
            }
        }
    }

    /// Runs the start off the UI thread and replaces `started` (wherever it is by then) with the outcome.
    fn start_xquartz_for(&mut self, started: Note, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let r = cx
                .background_spawn(async { crate::platform::start_xquartz() })
                .await;
            let _ = this.update(cx, |v, cx| {
                // The note may have moved or gone while `open` ran: replace it where it is now.
                if let Some(slot) = v.notes.iter_mut().find(|n| **n == started) {
                    *slot = started_note(r);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The note bar: one row per note, between the identity strip and the terminal, so it pushes the grid down
    /// instead of covering its first lines. Each row has a real button (22 px target, Tab stop, Enter/Space) to
    /// dismiss it; "Dismiss pane notes" in the palette clears them all from the keyboard.
    fn notes_bar(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        if self.notes.is_empty() {
            return None;
        }
        let mut col = div().flex().flex_col().flex_none();
        for (i, n) in self.notes.iter().enumerate() {
            let warn = n.level == NoteLevel::Warn;
            col = col.child(
                div()
                    .h(px(28.0))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .border_b_1()
                    .border_color(c(color::SEPARATOR))
                    .text_size(px(size::UI_SECONDARY))
                    .map(|d| {
                        if warn {
                            d.bg(theme::tint(color::WARN)).text_color(c(color::TEXT))
                        } else {
                            d.bg(c(color::SURFACE)).text_color(c(color::TEXT_SECONDARY))
                        }
                    })
                    .child(crate::assets::icon(
                        if warn { "warning" } else { "info" },
                        13.0,
                        if warn {
                            color::WARN
                        } else {
                            color::TEXT_TERTIARY
                        },
                    ))
                    // One line, the full text in the tooltip: a long note never grows the bar (each height change
                    // resizes the terminal; X11_R3 G2).
                    .child(
                        div()
                            .id(("pane-note-text", i))
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .tooltip(crate::files_panel::tip(n.text.clone(), &[]))
                            .child(n.text.clone()),
                    )
                    .when(n.action == Some(NoteAction::StartXQuartz), |d| {
                        d.child(
                            crate::workspace::focusable(Self::strip_button(
                                "note-start-xquartz",
                                "Start XQuartz",
                            ))
                            .flex_none()
                            .on_click(cx.listener(
                                move |this, _, window, cx| this.note_action(i, window, cx),
                            )),
                        )
                    })
                    .child(
                        crate::workspace::focusable(div().id(("pane-note-close", i)))
                            .size(px(22.0))
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .rounded(px(size::R_SM))
                            .cursor_pointer()
                            .hover(|s| s.bg(c(color::HOVER)))
                            .tooltip(crate::files_panel::tip("关闭提示", &[]))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.dismiss_note(i, window, cx)
                            }))
                            .child(crate::assets::icon("close", 12.0, color::TEXT_TERTIARY)),
                    ),
            );
        }
        Some(col)
    }

    /// Send BREAK (serial tabs): holds the line in BREAK for the session's length, after any queued input. Runs on
    /// the session's writer thread, so the UI never waits for it.
    fn send_break(&mut self, _: &SendBreak, _window: &mut Window, cx: &mut Context<Self>) {
        let Identity::Serial { break_len, .. } = &self.identity else {
            return;
        };
        if self.exited {
            return;
        }
        self.break_note = Some(
            match self.session.send_break(*break_len) {
                Ok(()) => (format!("BREAK sent ({} ms)", break_len.as_millis()), false),
                Err(e) => (format!("BREAK failed: {e}"), true),
            }
            .into(),
        );
        cx.notify();
    }

    fn copy(&mut self, _: &Copy, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.session.selection_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn paste(&mut self, _: &Paste, _window: &mut Window, cx: &mut Context<Self>) {
        let text = cx.read_from_clipboard().and_then(|i| i.text());
        self.paste_text(text, cx);
    }

    /// The one way clipboard text reaches the session, whatever asked for it (the Paste action or a mouse button).
    fn paste_text(&mut self, text: Option<String>, cx: &mut Context<Self>) {
        let Some(text) = text else {
            return;
        };
        // Nothing reaches the shell while a link card or the link list has the keyboard (R2 S3).
        if self.exited || text.is_empty() || self.link_card.is_some() || self.link_focus.is_some() {
            return;
        }
        // Paste guard (TERM-009 / SAFE-101, UI_SPEC §5): never send multi-line or hidden-character pastes without a
        // deliberate Enter, and on PROD nothing with a line break at all (BUG-021).
        let check = crate::paste_guard::check(&text);
        let prod = self.link.prod();
        if check.needs_confirm(prod) {
            self.pending_paste = Some(PendingPaste {
                text,
                check,
                prod,
                mirrored: false,
            });
        } else {
            self.session.scroll_to_bottom();
            self.pasted(&text, cx);
        }
        cx.notify();
    }

    /// "Save output to file…" (TERM-014): copies the scrollback or the visible screen *now* (off the UI thread, while
    /// the save dialog is open, so lines can't scroll away meanwhile; R1 Q6), then writes it as text or HTML through a
    /// private temp file renamed into place. The result (lines, host, path) is a toast or a warning banner.
    pub fn save_output(
        &mut self,
        scope: myxterm_terminal::export::Scope,
        html: bool,
        folder: Option<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let src = self.session.capture_source();
        let palette = self.palette.clone();
        let captured = cx.background_spawn(async move { src.capture(scope, &palette) });
        let ext = if html { "html" } else { "txt" };
        let label = match &self.environment {
            Some(env) => format!("{} ({})", self.title, env.to_uppercase()),
            None => self.title.clone(),
        };
        let stamp = jiff::ZonedDateTime::now()
            .strftime("%Y-%m-%d_%H%M%S")
            .to_string();
        let name = format!(
            "{}_{stamp}.{ext}",
            myxterm_sessionlog::sanitize_piece(&self.title, myxterm_sessionlog::Os::CURRENT)
        );
        let dir = folder
            .filter(|d| d.is_dir())
            .or_else(crate::platform::home_dir)
            .unwrap_or_else(std::env::temp_dir);
        let rx = cx.prompt_for_new_path(&dir, Some(&name));
        cx.spawn(async move |this, cx| {
            let path = match rx.await {
                Ok(Ok(Some(p))) => p,
                Ok(Err(e)) => {
                    let _ = this.update(cx, |_, cx| {
                        cx.emit(TerminalEvent::Log(crate::session_log::Tell::Warn(format!(
                            "Couldn't open the save dialog: {e}"
                        ))))
                    });
                    return;
                }
                // Cancelled: the copy is dropped.
                _ => return,
            };
            let capture = captured.await;
            let result = cx
                .background_spawn(async move {
                    let path = saved_name(path, html);
                    let title = label.clone();
                    let n = myxterm_sessionlog::save_atomic(&path, |w| {
                        if html {
                            capture.write_html(&title, w)
                        } else {
                            capture.write_text(w)
                        }
                    });
                    (n, path, label, capture.alt_screen)
                })
                .await;
            let tell = match result {
                (Ok(n), path, label, alt) => {
                    let what = match scope {
                        myxterm_terminal::export::Scope::Scrollback if alt => {
                            " (a full-screen program was showing: only its screen was saved)"
                        }
                        _ => "",
                    };
                    let unit = if html { "rows" } else { "lines" };
                    crate::session_log::Tell::Info(format!(
                        "Saved {n} {unit} from {label} to {}{what}.",
                        path.display()
                    ))
                }
                (Err(e), path, _, _) => crate::session_log::Tell::Warn(format!(
                    "Couldn't save the output to {}: {e}",
                    path.display()
                )),
            };
            let _ = this.update(cx, |_, cx| cx.emit(TerminalEvent::Log(tell)));
        })
        .detach();
    }

    fn clear_scrollback(
        &mut self,
        _: &ClearScrollback,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.session.clear_scrollback();
        cx.notify();
    }

    /// ⌘F (Ctrl+Shift+F on Windows/Linux): opens the find bar, or gives it focus again.
    fn open_find(&mut self, _: &Find, window: &mut Window, cx: &mut Context<Self>) {
        let bar = match &self.find {
            Some(bar) => bar.clone(),
            None => {
                let bar = cx.new(FindBar::new);
                self._find_events = Some(cx.subscribe_in(&bar, window, Self::on_find_event));
                self.find = Some(bar.clone());
                bar
            }
        };
        let focus = bar.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    fn on_find_event(
        &mut self,
        bar: &Entity<FindBar>,
        event: &FindBarEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (query, opts) = {
            let b = bar.read(cx);
            (b.query().to_string(), b.options())
        };
        let result = match event {
            FindBarEvent::Close => {
                self.close_find(window, cx);
                return;
            }
            _ if query.is_empty() => {
                self.session.find_clear();
                None
            }
            FindBarEvent::Changed => Some(self.session.find(&query, opts)),
            FindBarEvent::Older | FindBarEvent::Newer => {
                let older = matches!(event, FindBarEvent::Older);
                match self.session.find_step(older) {
                    Some(status) => Some(Ok(status)),
                    // No active search (e.g. the last query was an invalid regex): search again.
                    None => Some(self.session.find(&query, opts)),
                }
            }
        };
        bar.update(cx, |b, cx| b.set_result(result, cx));
        cx.notify();
    }

    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.session.find_clear();
        self.find = None;
        self._find_events = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn zoom(&mut self, delta: f32, cx: &mut Context<Self>) {
        self.font_size = if delta == 0.0 {
            size::TERMINAL_FONT
        } else {
            (self.font_size + delta).clamp(size::TERMINAL_FONT_MIN, size::TERMINAL_FONT_MAX)
        };
        cx.notify();
    }

    fn identity_strip(&self, focused: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let mut warn_text: Option<&'static str> = None;
        // `text` (who and where) is never cut; `detail` (how: engine, confidence) gives way first when the pane is
        // narrow, so a note at the strip's end stays inside the pane (BUG-081).
        let (kind, text, detail) = match &self.identity {
            Identity::Local { shell } => (
                "LOCAL",
                format!("{shell} on {}", crate::platform::local_label()),
                String::new(),
            ),
            Identity::Ssh(t) => {
                let via = t
                    .jump
                    .as_ref()
                    .map(|j| format!("  ·  via {j}"))
                    .unwrap_or_default();
                let engine = if t.is_builtin() {
                    match self.auth.as_ref().and_then(|a| {
                        a.read(cx)
                            .connected()
                            .and_then(|c| c.hops.last())
                            .map(|h| h.known)
                    }) {
                        Some(true) => "built-in SSH (verified)",
                        Some(false) => "built-in SSH (verified · key trusted now)",
                        None if self.exited => "built-in SSH",
                        None => "built-in SSH (connecting)",
                    }
                } else {
                    "system OpenSSH (reported)"
                };
                (
                    "SSH",
                    format!("{}{via}", t.label()),
                    format!("  ·  {engine}"),
                )
            }
            Identity::Mosh { label, .. } => (
                "MOSH",
                label.clone(),
                "  ·  mosh over SSH + UDP (reported)".to_string(),
            ),
            Identity::Serial { port, settings, .. } => {
                ("SERIAL", format!("{port}  {settings}"), String::new())
            }
            Identity::Telnet { host, port } => {
                const { assert!(myxterm_telnet::CLEARTEXT) };
                warn_text = Some("unencrypted");
                (
                    "TELNET",
                    if *port == myxterm_sessions::TELNET_PORT {
                        host.clone()
                    } else {
                        format!("{host}:{port}")
                    },
                    String::new(),
                )
            }
        };
        let spec = strip_spec(&self.identity, self.environment.as_deref());
        let state = if self.exited {
            Some((
                if self.identity.is_stream() {
                    "已断开"
                } else {
                    "EXITED"
                },
                color::WARN,
            ))
        } else {
            None
        };
        // TERM-014: LOG while logging; a loud failure state (with Retry / Stop) when it fails.
        let log = self.log.as_ref().map(|l| {
            let failed = matches!(l.state, crate::session_log::LogState::Failed(_));
            (failed, failed && l.settings.lock_input)
        });
        // The reason is on the reconnect bar under the terminal (SSH-012).
        let serial_live = matches!(self.identity, Identity::Serial { .. }) && !self.exited;
        let saved_live = self.saved_password.is_some()
            && !self.exited
            && matches!(
                self.identity,
                Identity::Telnet { .. } | Identity::Serial { .. }
            );
        let note = self.break_note.clone().filter(|_| !self.exited);
        // APP_REVIEW_R1 #5: the pane buttons collapse first; the identity text is never squeezed out for them.
        let content = StripContent {
            text_chars: text.chars().count(),
            env: spec.env.is_some(),
            kind: kind != "LOCAL" && kind != "TELNET",
            local: kind == "LOCAL",
            telnet: kind == "TELNET",
            state: state.is_some(),
            log: log.map(|(failed, _)| failed),
            note_chars: note.as_ref().map_or(0, |n| n.text.chars().count()),
            serial: serial_live,
            saved_chars: if saved_live {
                self.saved_password
                    .as_ref()
                    .map_or(0, |p| p.label.chars().count())
                    .max(1)
            } else {
                0
            },
        };
        let pane_buttons = self
            .bounds
            .is_some_and(|b| pane_buttons_fit(f32::from(b.size.width), &content));
        // BUG-087: a note too long for two lines of what the strip leaves it takes its short form, if it has one.
        let note_short = note.as_ref().and_then(|n| n.short).filter(|_| {
            self.bounds.is_some_and(|b| {
                !note_fits(
                    f32::from(b.size.width),
                    &content,
                    pane_buttons,
                    content.note_chars,
                )
            })
        });
        // A serial port can only be open once: no split buttons on a serial pane.
        let can_split = !matches!(self.identity, Identity::Serial { .. });
        div()
            .flex()
            .flex_col()
            .flex_none()
            .child(
                div()
                    .debug_selector(|| "strip-row".into())
                    .h(px(size::IDENTITY_STRIP))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .overflow_hidden()
                    // R3 T4, APP_REVIEW_R1 #3: which pane has the keyboard is told four ways: the RAISED plane,
                    // primary text, the accent line on top and a keyboard glyph at the right edge. The environment
                    // plate is never dimmed (it is the same filled plate focused or not).
                    .bg(c(if focused { color::RAISED } else { color::APP }))
                    .text_size(px(size::UI_SECONDARY))
                    .text_color(c(if focused {
                        color::TEXT
                    } else {
                        color::TEXT_TERTIARY
                    }))
                    // R3 T1: the environment leads the strip, filled (the safety surface, UI_SPEC §5). Local panes
                    // get a quiet LOCAL tint; the connection kind is plain text, not a plate.
                    .when_some(spec.env.clone(), |d, env| {
                        d.child(crate::workspace::env_plate(&env, true))
                    })
                    .when(kind == "LOCAL", |d| {
                        d.child(crate::workspace::plate("LOCAL".into(), color::LOCAL, false))
                    })
                    .child(
                        div()
                            .debug_selector(|| "strip-text".into())
                            .flex_none()
                            .whitespace_nowrap()
                            .font_family(theme::MONO_FONT)
                            .text_color(c(if focused {
                                color::TEXT
                            } else {
                                color::TEXT_TERTIARY
                            }))
                            .child(text),
                    )
                    // The first part of the strip to give way (cut with an ellipsis; the whole of it on hover),
                    // long before a note's text does. The strip's gap is between parts, so the detail starts right
                    // after the text.
                    .when(!detail.is_empty(), |d| {
                        d.child(
                            div()
                                .id("strip-detail")
                                .debug_selector(|| "strip-detail".into())
                                .ml(px(-8.0))
                                .min_w_0()
                                .map(|mut d| {
                                    d.style().flex_shrink = Some(STRIP_DETAIL_SHRINK);
                                    d
                                })
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .font_family(theme::MONO_FONT)
                                .text_color(c(if focused {
                                    color::TEXT
                                } else {
                                    color::TEXT_TERTIARY
                                }))
                                .tooltip(crate::files_panel::tip(detail.trim_start().to_string(), &[]))
                                .child(detail),
                        )
                    })
                    .when(kind != "LOCAL" && kind != "TELNET", |d| {
                        d.child(
                            div()
                                .text_size(px(12.0))
                                .text_color(c(color::TEXT_TERTIARY))
                                .child(kind),
                        )
                    })
                    .when(kind == "TELNET", |d| {
                        d.child(crate::workspace::plate("TELNET".into(), color::WARN, true))
                    })
                    .when_some(warn_text, |d, w| {
                        d.child("·").child(
                            div()
                                .text_color(c(color::WARN))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(w),
                        )
                    })
                    .when_some(state, |d, (label, col)| {
                        d.child(crate::workspace::plate(label.to_string(), col, false))
                    })
                    .when_some(log, |d, (failed, locked)| {
                        if !failed {
                            return d.child(crate::workspace::plate(
                                "LOG".into(),
                                color::OK,
                                false,
                            ));
                        }
                        d.child(crate::workspace::plate(
                            "LOG FAILED".into(),
                            color::ERROR,
                            true,
                        ))
                        .when(locked, |d| {
                            d.child(
                                div()
                                    .text_color(c(color::ERROR))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("input locked"),
                            )
                        })
                        .child(
                            Self::strip_button("log-retry", "重试").on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.retry_logging(cx);
                                    window.focus(&this.focus, cx);
                                },
                            )),
                        )
                        .child(
                            Self::strip_button("log-stop", "Stop logging").on_click(cx.listener(
                                |this, _, window, cx| {
                                    if let Err(e) = this.stop_logging(cx) {
                                        cx.emit(TerminalEvent::Log(
                                            crate::session_log::Tell::Warn(e),
                                        ));
                                    }
                                    window.focus(&this.focus, cx);
                                },
                            )),
                        )
                    })
                    .child(div().flex_1())
                    .when_some(note, |d, n| {
                        // BUG-081/084/087: the strip's engine detail gives way first. When the note still doesn't fit
                        // on the strip's one line it wraps at word breaks onto a second line, inside the strip's own
                        // height, so the strip (and the terminal under it) never changes size; its kept end ("use
                        // Ctrl+Shift+V") never breaks. In a pane too narrow for that, its short form goes on the first
                        // line and the kept end, never cut, on the second. The whole note is on hover.
                        let tint = c(if n.err {
                            color::ERROR
                        } else {
                            color::TEXT_TERTIARY
                        });
                        let note = div()
                            .id("strip-note")
                            .debug_selector(|| "strip-note".into())
                            .min_w_0()
                            .max_h(px(size::IDENTITY_STRIP))
                            .overflow_hidden()
                            .text_size(px(NOTE_TEXT))
                            .line_height(px(NOTE_LINE))
                            .text_color(tint)
                            .tooltip(crate::files_panel::tip(n.text.clone(), &[]));
                        d.child(match note_short {
                            None => note
                                .line_clamp(NOTE_LINES)
                                .text_ellipsis()
                                .child(n.display()),
                            Some(short) => note
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .debug_selector(|| "strip-note-short".into())
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .child(short),
                                )
                                .child(
                                    div()
                                        .debug_selector(|| "strip-note-key".into())
                                        .flex_none()
                                        .whitespace_nowrap()
                                        .child(n.parts().1.to_string()),
                                ),
                        })
                    })
                    .when(serial_live, |d| {
                        d.child(
                            div()
                                .id("send-break")
                                .h(px(18.0))
                                .px_2()
                                .flex()
                                .items_center()
                                .gap_1()
                                .rounded(px(size::R_SM))
                                .cursor_pointer()
                                .border_1()
                                .border_color(c(color::BORDER))
                                .hover(|s| s.bg(c(color::HOVER)))
                                .text_size(px(11.0))
                                .text_color(c(color::TEXT))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.send_break(&SendBreak, window, cx);
                                    window.focus(&this.focus, cx);
                                }))
                                .child(crate::assets::icon("bolt", 11.0, color::TEXT_SECONDARY))
                                .child("Send BREAK")
                                .child(
                                    div()
                                        .text_color(c(color::TEXT_TERTIARY))
                                        .child(crate::platform::key("⌘⌥B", "Ctrl+Shift+F9")),
                                ),
                        )
                    })
                    .when(saved_live, |d| {
                        let label = self
                            .saved_password
                            .as_ref()
                            .map(|p| p.label.clone())
                            .unwrap_or_default();
                        d.child(
                            div()
                                .id("send-saved-password")
                                .h(px(18.0))
                                .px_2()
                                .flex()
                                .items_center()
                                .gap_1()
                                .rounded(px(size::R_SM))
                                .cursor_pointer()
                                .border_1()
                                .border_color(c(color::WARN))
                                .hover(|s| s.bg(c(color::HOVER)))
                                .text_size(px(11.0))
                                .text_color(c(color::TEXT))
                                .tooltip(crate::files_panel::tip(
                                    "Types the saved password of this credential once, in clear text. Never sent by itself.",
                                    &[],
                                ))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.send_saved_password(&SendSavedPassword, window, cx);
                                    window.focus(&this.focus, cx);
                                }))
                                .child(crate::assets::icon("key", 11.0, color::WARN))
                                .child(format!("Send saved password \u{201c}{label}\u{201d}"))
                                .child(
                                    div()
                                        .text_color(c(color::WARN))
                                        .child("unencrypted"),
                                )
                                .child(
                                    div()
                                        .text_color(c(color::TEXT_TERTIARY))
                                        .child(crate::platform::key("⌘⌥P", "Ctrl+Shift+F8")),
                                ),
                        )
                    })
                    .when(pane_buttons, |d| {
                        d.child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap(px(2.0))
                                .when(can_split, |d| {
                                    d.child(
                                        Self::pane_button("pane-split-r", "split-right", focused)
                                            .tooltip(crate::files_panel::tip(
                                                "向右分屏",
                                                crate::platform::keys(
                                                    &["⌘", "D"],
                                                    &["Alt", "Shift", "="],
                                                ),
                                            ))
                                            .on_click(cx.listener(|_, _, _, cx| {
                                                cx.emit(TerminalEvent::Pane(PaneAction::SplitRight))
                                            })),
                                    )
                                    .child(
                                        Self::pane_button("pane-split-d", "split-down", focused)
                                            .tooltip(crate::files_panel::tip(
                                                "向下分屏",
                                                crate::platform::keys(
                                                    &["⇧", "⌘", "D"],
                                                    &["Alt", "Shift", "-"],
                                                ),
                                            ))
                                            .on_click(cx.listener(|_, _, _, cx| {
                                                cx.emit(TerminalEvent::Pane(PaneAction::SplitDown))
                                            })),
                                    )
                                })
                                .child(
                                    Self::pane_button("pane-close", "close", focused)
                                        .tooltip(crate::files_panel::tip(
                                            "关闭窗格",
                                            crate::platform::keys(
                                                &["⌘", "W"],
                                                &["Ctrl", "Shift", "W"],
                                            ),
                                        ))
                                        .on_click(cx.listener(|_, _, _, cx| {
                                            cx.emit(TerminalEvent::Pane(PaneAction::Close))
                                        })),
                                ),
                        )
                    })
                    // The keyboard-focus glyph: drawn only on the pane that receives keystrokes. Its slot is
                    // always reserved so the strip text never shifts when focus moves.
                    .child(
                        div()
                            .id("strip-focus")
                            .w(px(14.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_end()
                            .when(focused, |d| {
                                d.child(crate::assets::icon("keyboard", 12.0, color::ACCENT))
                                    .tooltip(crate::files_panel::tip(
                                        "Keyboard input goes to this pane",
                                        &[],
                                    ))
                            }),
                    ),
            )
            .child(match spec.band {
                StripBand::Env => crate::workspace::band(self.environment.as_deref(), false)
                    .unwrap_or_else(|| div().h(px(size::BAND)).into_any_element()),
                StripBand::Plain(col) => div()
                    .h(px(size::BAND))
                    .flex_none()
                    .bg(c(col))
                    .into_any_element(),
            })
    }

    /// A 20 px icon button for a pane action in the identity strip (APP_REVIEW_R1 #5). Quiet until hovered, so the
    /// environment plate and the host stay the loudest things on the strip.
    fn pane_button(
        id: &'static str,
        icon: &'static str,
        focused: bool,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .size(px(PANE_BUTTON))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(size::R_SM))
            .cursor_pointer()
            .hover(|s| s.bg(c(color::HOVER)))
            .child(crate::assets::icon(
                icon,
                12.0,
                if focused {
                    color::TEXT_SECONDARY
                } else {
                    color::TEXT_TERTIARY
                },
            ))
    }

    /// A small bordered button in the identity strip.
    fn strip_button(id: &'static str, label: &'static str) -> gpui::Stateful<gpui::Div> {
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
            .child(label)
    }

    fn overlay(&self) -> Option<impl IntoElement> {
        // (title, body, the full target in monospace, hint)
        let (title, body, detail, hint): (String, String, Option<String>, String) = if let Some(
            card,
        ) =
            &self.link_card
        {
            let scheme = card
                .uri
                .split_once(':')
                .map_or("", |(s, _)| s)
                .to_ascii_lowercase();
            let copy = "C: copy address";
            match &card.action {
                    LinkAction::Confirm(why) => (
                        match why {
                            Why::Scheme => format!("Open this {scheme}: link?"),
                            Why::TextDiffers => "The text and the link go to different places".into(),
                            Why::OddAuthority => "Check this address before opening it".into(),
                            Why::PlainText => "Open this web address?".into(),
                        },
                        match why {
                            Why::Scheme => "It opens in the app your system uses for it. It goes to:".into(),
                            Why::TextDiffers => format!(
                                "The text on screen says \u{201c}{}\u{201d}, but the link goes to:",
                                card.text.trim()
                            ),
                            Why::OddAuthority => {
                                "The address hides its real host (user info or escaped characters). It goes to:"
                                    .into()
                            }
                            Why::PlainText => {
                                "It was found in the text; the program didn't mark it as a link. It opens in your browser:"
                                    .into()
                            }
                        },
                        Some(card.uri.clone()),
                        format!("Enter: open   ·   {copy}   ·   Esc: cancel"),
                    ),
                    LinkAction::CopyFirst => (
                        format!("Unknown kind of link ({scheme}:)"),
                        "MyXterm doesn't know what opens this. Copy it, or open it with your system's handler:"
                            .into(),
                        Some(card.uri.clone()),
                        format!("{copy}   ·   O: open with the system handler   ·   Esc: close"),
                    ),
                    LinkAction::Reveal(path) => (
                        crate::platform::key("Show this file in Finder?", "Show this file in the file manager?")
                            .into(),
                        "The file is selected in a window; it is never opened or run from here.".into(),
                        Some(path.display().to_string()),
                        format!("Enter: show   ·   {copy}   ·   Esc: cancel"),
                    ),
                    LinkAction::Refuse(why) => (
                        "This link isn't opened".into(),
                        format!("{}{}.", why[..1].to_uppercase(), &why[1..]),
                        Some(card.uri.clone()),
                        format!("{copy}   ·   Esc: close"),
                    ),
                    LinkAction::Open => return None,
                }
        } else if let Some(p) = &self.pending_paste {
            let lines = p.check.lines;
            let mut body = if p.prod && lines <= 1 && p.check.breaks > 0 {
                "You're about to paste into a PROD session, and the text ends with a line break: it runs as soon as it arrives.".to_string()
            } else {
                format!(
                    "You're about to paste {lines} line{}{}.",
                    if lines == 1 { "" } else { "s" },
                    if p.prod { " into a PROD session" } else { "" }
                )
            };
            if p.mirrored {
                body.push_str(" Multi-input sent it from another pane.");
            }
            if p.check.hidden > 0 {
                body.push_str(&format!(" It contains {} hidden or control character{} (zero-width, bidi or control codes).", p.check.hidden, if p.check.hidden == 1 { "" } else { "s" }));
            }
            (
                "Confirm paste".into(),
                body,
                None,
                "Enter: paste   ·   Esc: cancel".into(),
            )
        } else {
            return None;
        };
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
                        .max_w(px(560.0))
                        .p_3()
                        .bg(c(color::RAISED))
                        .border_1()
                        .border_color(c(color::BORDER))
                        .rounded(px(6.0))
                        .shadow(theme::elevation(2))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .text_size(px(size::UI_TEXT))
                        .text_color(c(color::TEXT))
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
                        .child(div().text_color(c(color::TEXT_SECONDARY)).child(body))
                        .when_some(detail, |d, t| {
                            // The whole target, wrapped, in the terminal font: what opens is what you read.
                            d.child(
                                div()
                                    .font_family(theme::MONO_FONT)
                                    .text_color(c(color::TEXT))
                                    .child(t),
                            )
                        })
                        .child(
                            div()
                                .pt_1()
                                .text_color(c(color::TEXT_TERTIARY))
                                .text_size(px(size::UI_SECONDARY))
                                .child(hint),
                        ),
                ),
        )
    }

    /// The link status line (TERM-008 acceptance 1): the real target of the link under the pointer or keyboard
    /// focus, before anything is activated. A raised plate in the UI font with the host emphasised, so remote output
    /// drawn in the grid can't pass for it; an overlay, so the grid never changes size.
    fn link_status(&self) -> Option<impl IntoElement> {
        if self.link_card.is_some() {
            return None;
        }
        let (uri, hint) = match &self.link_focus {
            Some((links, i)) => (
                links[*i].uri.as_str(),
                Some(format!(
                    "Link {} of {}   ·   Tab: next   ·   Enter: open   ·   C: copy   ·   Esc: done",
                    i + 1,
                    links.len()
                )),
            ),
            None => (self.hover_link.as_ref()?.uri.as_str(), None),
        };
        let shown = myxterm_terminal::links::display(uri, 140);
        let (head, host, tail) = split_host(&shown);
        let open_hint = crate::platform::key("⌘-click to open", "Ctrl+click to open");
        Some(
            div()
                .absolute()
                .bottom(px(8.0))
                .left(px(12.0))
                .right(px(12.0))
                .flex()
                .child(
                    div()
                        .max_w_full()
                        .px_2()
                        .py_1()
                        .bg(c(color::RAISED))
                        .border_1()
                        .border_color(c(color::BORDER))
                        .rounded(px(size::R_SM))
                        .shadow(theme::elevation(1))
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .text_size(px(size::UI_SECONDARY))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(crate::assets::icon("link", 12.0, color::TEXT_SECONDARY))
                                .child(div().text_color(c(color::TEXT_SECONDARY)).child(head))
                                .child(
                                    div()
                                        .text_color(c(color::TEXT))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(host),
                                )
                                .child(div().text_color(c(color::TEXT_SECONDARY)).child(tail))
                                .when(hint.is_none(), |d| {
                                    d.child(
                                        div()
                                            .pl_2()
                                            .text_color(c(color::TEXT_TERTIARY))
                                            .child(open_hint),
                                    )
                                }),
                        )
                        .when_some(hint, |d, h| {
                            d.child(div().text_color(c(color::TEXT_TERTIARY)).child(h))
                        }),
                ),
        )
    }
}

/// `scheme://` · host · rest of a displayed address (no host: everything in the first part).
fn split_host(shown: &str) -> (String, String, String) {
    match shown.find("://") {
        Some(i) => {
            let start = i + 3;
            let end = shown[start..]
                .find(['/', '?', '#', '…'])
                .map_or(shown.len(), |j| start + j);
            (
                shown[..start].to_string(),
                shown[start..end].to_string(),
                shown[end..].to_string(),
            )
        }
        None => (shown.to_string(), String::new(), String::new()),
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Follow the app theme (cheap: compares a byte; rebuilds the palette only after a switch).
        if self.palette_theme != crate::theme::theme() {
            self.palette_theme = crate::theme::theme();
            self.palette = crate::theme::terminal_palette();
        }
        let mono = theme::mono_font();
        let font_size = px(self.font_size);
        let font_id = window.text_system().resolve_font(&mono);
        let cell_w = window
            .text_system()
            .advance(font_id, font_size, 'm')
            .map(|s| s.width)
            .unwrap_or(px(8.0));
        let scale = window.scale_factor();
        let line_h = px(snap((self.font_size * size::LINE_HEIGHT).round(), scale));
        self.take_frame_damage(cx);
        let snapshot = self.session.snapshot(&self.palette);
        let palette = self.palette.clone();
        let focused = self.focus.is_focused(window);
        let entity = cx.entity();
        let input_entity = cx.entity();
        #[cfg(test)]
        let entity_for_tests = cx.entity();
        let input_focus = self.focus.clone();
        self.last_cursor = snapshot.cursor.map(|c| (c.col, c.row));
        // The overlay scrollbar (issue #175): whether it shows this frame, and wide while pointed at or dragged.
        let sb_on = scrollbar_shown(
            snapshot.alt_screen,
            snapshot.history,
            snapshot.display_offset,
            &self.sb,
        );
        let sb_wide = self.sb.hover || self.sb.drag.is_some();
        let sb_dragging = self.sb.drag.is_some();
        let sb_entity = cx.entity();
        let marked = self.marked.clone();
        // A sign-in card takes focus only from this pane's own terminal, never from another tab or pane: the card is
        // this pane's own connection asking, and a keyboard user must be able to answer it. Typing that was meant
        // for the terminal then lands on the card, so the card's guard (auth_card.rs, BUG-066) lets no such key
        // answer it: no single-key shortcut, no default button on trust cards, half a second of no typing first.
        if focused
            && let Some(target) = self.auth.as_ref().and_then(|a| a.read(cx).focus_target(cx))
        {
            cx.defer_in(window, move |_, window, cx| window.focus(&target, cx));
        }

        div()
            .flex()
            .flex_col()
            .size_full()
            .child(self.identity_strip(focused, cx))
            .when_some(self.notes_bar(cx), |d, bar| d.child(bar))
            .child(
                div()
                    .id("terminal")
                    .flex_1()
                    .relative()
                    .overflow_hidden()
                    .bg(lit(palette.background))
                    .track_focus(&self.focus)
                    .key_context("Terminal")
                    .on_key_down(cx.listener(Self::key_down))
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                    .on_mouse_move(cx.listener(Self::mouse_move))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
                    // Released over another pane, the strip or a divider: the selection still ends here.
                    .on_mouse_up_out(MouseButton::Left, cx.listener(Self::mouse_up_out))
                    .on_mouse_down(MouseButton::Right, cx.listener(Self::mouse_paste))
                    .on_mouse_down(MouseButton::Middle, cx.listener(Self::mouse_paste))
                    .on_scroll(cx.listener(Self::scroll_wheel))
                    .on_action(cx.listener(Self::copy))
                    .on_action(cx.listener(Self::paste))
                    .on_action(cx.listener(Self::clear_scrollback))
                    .on_action(cx.listener(Self::open_find))
                    .on_action(cx.listener(Self::send_break))
                    .on_action(cx.listener(Self::send_saved_password))
                    .on_action(
                        cx.listener(|this, _: &PrevPrompt, _, cx| this.jump_prompt(true, cx)),
                    )
                    .on_action(
                        cx.listener(|this, _: &NextPrompt, _, cx| this.jump_prompt(false, cx)),
                    )
                    .on_action(cx.listener(Self::copy_last_output))
                    .on_action(cx.listener(Self::focus_links))
                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                        if !*hovered {
                            this.hover_cell = None;
                            this.set_hover(None, cx);
                            this.sb_set_hover(false, cx);
                        }
                    }))
                    .on_action(cx.listener(Self::dismiss_notes))
                    .on_action(cx.listener(Self::start_xquartz))
                    .on_action(cx.listener(|this, _: &ZoomIn, _, cx| this.zoom(1.0, cx)))
                    .on_action(cx.listener(|this, _: &ZoomOut, _, cx| this.zoom(-1.0, cx)))
                    .on_action(cx.listener(|this, _: &ZoomReset, _, cx| this.zoom(0.0, cx)))
                    .child(
                        canvas(
                            // The fit runs here, with the real bounds; a size change draws the resized
                            // screen in this same frame (BUG-086), with the padding of this layout.
                            move |bounds, _window, cx| {
                                entity.update(cx, |view, _| {
                                    (view.layout(bounds, cell_w, line_h, scale), view.pad)
                                })
                            },
                            move |bounds, (resized, pad), window, cx| {
                                let snapshot = resized.as_ref().unwrap_or(&snapshot);
                                #[cfg(test)]
                                {
                                    let drawn = (snapshot.cols, snapshot.rows);
                                    entity_for_tests.update(cx, |v, _| {
                                        let grid = v.grid_size();
                                        v.drawn_frames.push((drawn, grid));
                                    });
                                }
                                window.handle_input(
                                    &input_focus,
                                    ElementInputHandler::new(bounds, input_entity),
                                    cx,
                                );
                                paint_grid(
                                    snapshot,
                                    &palette,
                                    bounds,
                                    pad,
                                    mono.clone(),
                                    font_size,
                                    cell_w,
                                    line_h,
                                    focused,
                                    window,
                                    cx,
                                );
                                if let Some(text) = marked.filter(|t| !t.is_empty()) {
                                    paint_marked(
                                        snapshot, &palette, bounds, pad, mono, font_size, cell_w,
                                        line_h, &text, window, cx,
                                    );
                                }
                                if sb_on {
                                    paint_scrollbar(snapshot, bounds, sb_wide, window);
                                }
                                if sb_dragging {
                                    // Only while the thumb is held: follow the pointer anywhere in the window.
                                    // Every move counts, also one that doesn't report the button (injected or
                                    // remote input; BUG-094): the drag ends on the release, which the platform
                                    // always delivers here (pointer capture), or on the next press.
                                    let e = sb_entity.clone();
                                    window.on_mouse_event(
                                        move |ev: &MouseMoveEvent, phase, _, cx| {
                                            if phase == gpui::DispatchPhase::Bubble {
                                                e.update(cx, |v, cx| {
                                                    v.sb_drag_to(ev.position.y, cx)
                                                });
                                            }
                                        },
                                    );
                                    let e = sb_entity.clone();
                                    window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                                        if phase == gpui::DispatchPhase::Bubble {
                                            e.update(cx, |v, cx| v.sb_release(cx));
                                        }
                                    });
                                }
                            },
                        )
                        .size_full(),
                    )
                    .when_some(self.overlay(), |d, o| d.child(o))
                    .when_some(self.zmodem_overlay(cx), |d, o| d.child(o))
                    .when_some(self.link_status(), |d, o| d.child(o))
                    .when_some(self.auth.clone(), |d, a| d.child(a))
                    // Overlay: absolutely positioned, so the canvas bounds (and the grid) stay the same.
                    .when_some(self.find.clone(), |d, bar| {
                        d.child(
                            div()
                                .absolute()
                                .top(px(8.0))
                                .left(px(12.0))
                                .right(px(12.0))
                                .flex()
                                .justify_end()
                                .child(bar),
                        )
                    }),
            )
            .when(self.exited, |d| d.child(self.reconnect_bar(cx)))
    }
}

impl TerminalView {
    /// The reconnect bar (SSH-012): in the layout under the terminal (not an overlay), so the last output stays
    /// readable; it never takes focus. State and reason, then Reconnect · Duplicate as new tab · Close. On PROD the
    /// first Reconnect / Duplicate arms and the bar says what the second press will do.
    fn reconnect_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let link = &self.link;
        let (state, state_col) = match link.phase() {
            Phase::Failed => ("RECONNECT FAILED", color::ERROR),
            Phase::Reconnecting => ("RECONNECTING", color::ACCENT),
            _ if link.is_by_user() => ("已断开", color::TEXT_SECONDARY),
            _ if self.identity.is_stream() => ("已断开", color::WARN),
            _ => ("EXITED", color::WARN),
        };
        let dest = self.identity.default_title();
        let armed = link
            .armed()
            .and_then(|a| crate::reconnect::armed_text(a, &dest));
        let (detail, detail_col) = match armed {
            Some(text) => (text, color::PROD_TEXT),
            None => match (link.error(), link.reason()) {
                (Some(e), _) => (format!("Couldn't reconnect: {e}"), color::ERROR),
                (None, _) if link.is_by_user() => (
                    crate::reconnect::BY_USER_BAR.to_string(),
                    color::TEXT_SECONDARY,
                ),
                (None, Some(r)) => (r.to_string(), color::TEXT_SECONDARY),
                (None, None) if self.identity.is_stream() => {
                    ("The connection closed.".to_string(), color::TEXT_SECONDARY)
                }
                (None, None) => (
                    "The process in this pane has exited.".to_string(),
                    color::TEXT_SECONDARY,
                ),
            },
        };
        let attempts = link.attempts();
        let prod = link.prod();
        let armed = link.armed();
        let button = |id: &'static str,
                      label: &'static str,
                      key: &'static str,
                      ask: Ask,
                      focus: &FocusHandle,
                      cx: &mut Context<Self>| {
            crate::workspace::focusable(div().id(id))
                .track_focus(focus)
                .role(gpui::Role::Button)
                .aria_label(label)
                .h(px(20.0))
                .px_2()
                .flex()
                .flex_none()
                .items_center()
                .gap_1()
                .rounded(px(size::R_SM))
                .cursor_pointer()
                .border_1()
                .border_color(c(if armed == Some(ask) {
                    color::PROD
                } else {
                    color::SEPARATOR_STRONG
                }))
                .hover(|s| s.bg(c(color::HOVER)))
                .text_color(c(color::TEXT))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.press(ask, cx);
                    // A click in this pane puts the keyboard on this pane's terminal, like a click on the grid.
                    window.focus(&this.focus, cx);
                }))
                .child(label)
                .when(!key.is_empty(), |d| {
                    d.child(div().text_color(c(color::TEXT_TERTIARY)).child(key))
                })
        };
        div()
            .id("reconnect-bar")
            .h(px(28.0))
            .flex_none()
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .bg(c(color::RAISED))
            .border_t_1()
            .border_color(c(if prod { color::PROD } else { state_col }))
            .text_size(px(size::UI_SECONDARY))
            .child(
                div()
                    .flex_none()
                    .text_color(c(state_col))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(state),
            )
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_color(c(detail_col))
                    .child(detail),
            )
            .when(attempts > 0 && link.phase() == Phase::Dropped, |d| {
                d.child(
                    div()
                        .flex_none()
                        .text_color(c(color::TEXT_TERTIARY))
                        .child(format!(
                            "after {attempts} reconnect{}",
                            if attempts == 1 { "" } else { "s" }
                        )),
                )
            })
            .when(prod, |d| d.child(crate::workspace::env_plate("prod", true)))
            .on_key_down(cx.listener(Self::bar_key))
            .child(button(
                "rc-reconnect",
                "重新连接",
                "R",
                Ask::Reconnect,
                &self.bar_focus[0],
                cx,
            ))
            .child(button(
                "rc-duplicate",
                "Duplicate as new tab",
                "N",
                Ask::Duplicate,
                &self.bar_focus[1],
                cx,
            ))
            .child(button(
                "rc-close",
                "关闭",
                crate::platform::key("⌘W", "Ctrl+Shift+W"),
                Ask::Close,
                &self.bar_focus[2],
                cx,
            ))
    }
}

/// The overlay scrollbar's thumb (issue #175), over the grid's right edge: never part of the layout, so the grid
/// keeps its columns and rows. Theme roles, so it reads in dark, light and high contrast.
fn paint_scrollbar(snapshot: &Snapshot, bounds: Bounds<Pixels>, wide: bool, window: &mut Window) {
    let track = f32::from(bounds.size.height) - 2.0 * SB_INSET;
    let Some((top, h)) = thumb_geometry(
        snapshot.history,
        snapshot.rows,
        snapshot.display_offset,
        track,
        SB_MIN_THUMB,
    ) else {
        return;
    };
    let w = if wide { SB_WIDTH_HOVER } else { SB_WIDTH };
    let rect = Bounds::new(
        point(
            bounds.right() - px(SB_INSET + w),
            bounds.top() + px(SB_INSET + top),
        ),
        gsize(px(w), px(h)),
    );
    let role = if wide {
        color::TEXT_SECONDARY
    } else {
        color::SEPARATOR_STRONG
    };
    window.paint_quad(fill(rect, c(role)).corner_radii(px(w / 2.0)));
}

/// Keyword highlighting (TERM-015) is app-wide: the Settings switches flip these and windows repaint.
static HIGHLIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
/// The Rich profile (ENV_COLOUR_R1 §4.2): also addresses, interfaces, URLs and the generic success words.
static HIGHLIGHT_RICH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// "Option as Meta" (S14.02) is app-wide like highlighting: Settings sets it, every terminal reads it per key.
static OPTION_AS_META: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

use crate::app_settings::OptionAsMeta;

pub(crate) fn set_option_as_meta(v: OptionAsMeta) {
    let n = match v {
        OptionAsMeta::Off => 0,
        OptionAsMeta::Left => 1,
        OptionAsMeta::Right => 2,
        OptionAsMeta::Both => 3,
    };
    OPTION_AS_META.store(n, std::sync::atomic::Ordering::Relaxed);
}

fn option_as_meta() -> OptionAsMeta {
    match OPTION_AS_META.load(std::sync::atomic::Ordering::Relaxed) {
        1 => OptionAsMeta::Left,
        2 => OptionAsMeta::Right,
        3 => OptionAsMeta::Both,
        _ => OptionAsMeta::Off,
    }
}

/// "Copy on select" and "Paste with the mouse" (TERM-124) are app-wide: Settings flips these.
static COPY_ON_SELECT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static MOUSE_PASTE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

pub(crate) fn set_copy_on_select(on: bool) {
    COPY_ON_SELECT.store(on, std::sync::atomic::Ordering::Relaxed);
}

fn copy_on_select() -> bool {
    COPY_ON_SELECT.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn set_mouse_paste(choice: crate::app_settings::MousePaste) {
    let i = crate::app_settings::MousePaste::ALL
        .iter()
        .position(|c| *c == choice)
        .unwrap_or(0);
    MOUSE_PASTE.store(i as u8, std::sync::atomic::Ordering::Relaxed);
}

fn mouse_paste_setting() -> crate::app_settings::MousePaste {
    let i = usize::from(MOUSE_PASTE.load(std::sync::atomic::Ordering::Relaxed));
    crate::app_settings::MousePaste::ALL
        .get(i)
        .copied()
        .unwrap_or_default()
}

/// Whether releasing the mouse button copies the selection: only at the end of a mouse selection, with the setting on.
fn copy_on_release(was_selecting: bool, setting: bool) -> bool {
    was_selecting && setting
}

/// What a right or middle click in a terminal does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClickPaste {
    /// The setting doesn't give this button a paste: nothing happens.
    Ignore,
    /// The button would paste, but the pane is PROD (UI_SPEC §5): a note says so and nothing is read or sent.
    RefusedProd,
    /// Paste through the normal paste path (the paste guard still applies).
    Paste,
}

fn click_paste(setting: crate::app_settings::MousePaste, right: bool, prod: bool) -> ClickPaste {
    if !setting.pastes_on(right) {
        ClickPaste::Ignore
    } else if prod {
        ClickPaste::RefusedProd
    } else {
        ClickPaste::Paste
    }
}

pub(crate) fn set_highlight(on: bool) {
    HIGHLIGHT.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn set_highlight_rich(on: bool) {
    HIGHLIGHT_RICH.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// The built-in rules (network devices, which include the generic words and addresses, plus syslog), for one
/// profile. Each profile is compiled once.
fn highlighter(rich: bool) -> &'static myxterm_highlight::Highlighter {
    use myxterm_highlight::{Highlighter, Profile, RuleSet};
    static STANDARD: std::sync::OnceLock<Highlighter> = std::sync::OnceLock::new();
    static RICH: std::sync::OnceLock<Highlighter> = std::sync::OnceLock::new();
    let (cell, profile) = if rich {
        (&RICH, Profile::Rich)
    } else {
        (&STANDARD, Profile::Standard)
    };
    cell.get_or_init(|| Highlighter::with_profile([RuleSet::network(), RuleSet::syslog()], profile))
}

/// The colour of each highlight role for `palette`: its ANSI colours with the contrast guard and a derived muted
/// colour (ENV_COLOUR_R1 §4.3-4.5). Resolved once per palette and kept, so painting a frame computes nothing.
fn role_colours(palette: &Palette) -> myxterm_highlight::RoleColours {
    type Key = ([u32; 16], u32, u32);
    thread_local! {
        static LAST: std::cell::Cell<Option<(Key, myxterm_highlight::RoleColours)>> =
            const { std::cell::Cell::new(None) };
    }
    let key = (palette.ansi, palette.foreground, palette.background);
    LAST.with(|last| match last.get() {
        Some((k, t)) if k == key => t,
        _ => {
            let t = myxterm_highlight::RoleColours::resolve(
                &palette.ansi,
                palette.foreground,
                palette.background,
            );
            last.set(Some((key, t)));
            t
        }
    })
}

/// Splits text runs at highlight spans and recolours only the parts still in the default foreground: colours the
/// server chose (ls, prompts, diffs) always win. A decoration only: the text and its byte ranges are unchanged.
fn apply_highlight(
    runs: Vec<TextRun>,
    spans: &[myxterm_highlight::Span],
    default_fg: gpui::Hsla,
    colour: impl Fn(myxterm_highlight::Role) -> gpui::Hsla,
) -> Vec<TextRun> {
    if spans.is_empty() {
        return runs;
    }
    let mut out = Vec::with_capacity(runs.len() + spans.len() * 2);
    let mut start = 0usize;
    for run in runs {
        let end = start + run.len;
        if run.color != default_fg {
            out.push(run);
            start = end;
            continue;
        }
        let mut at = start;
        for sp in spans.iter().filter(|sp| sp.start < end && sp.end > start) {
            let (s0, s1) = (sp.start.max(start), sp.end.min(end));
            if s0 > at {
                out.push(TextRun {
                    len: s0 - at,
                    ..run.clone()
                });
            }
            out.push(TextRun {
                len: s1 - s0,
                color: colour(sp.role),
                ..run.clone()
            });
            at = s1;
        }
        if end > at {
            out.push(TextRun {
                len: end - at,
                ..run
            });
        }
        start = end;
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn paint_grid(
    snap: &Snapshot,
    palette: &Palette,
    bounds: Bounds<Pixels>,
    pad: (Pixels, Pixels),
    mono: gpui::Font,
    font_size: Pixels,
    cell_w: Pixels,
    line_h: Pixels,
    focused: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let origin = point(bounds.origin.x + pad.0, bounds.origin.y + pad.1);
    let selection_bg = lit(palette.selection);
    // Full-screen apps (vim, htop) draw their own colours: no highlighting there (TERM-015 acceptance 3).
    let highlight = HIGHLIGHT.load(std::sync::atomic::Ordering::Relaxed) && !snap.alt_screen;
    let rich = HIGHLIGHT_RICH.load(std::sync::atomic::Ordering::Relaxed);
    let roles = role_colours(palette);
    let mut spans = Vec::new();
    let default_fg = lit(palette.foreground);
    let link_colour = c(color::ACCENT);
    for (row, line) in snap.lines.iter().enumerate() {
        if line.text.is_empty() {
            continue;
        }
        let y = origin.y + line_h * row as f32;
        // TERM-010: a failed command's prompt row gets a small rounded square in the left padding (a shape, not only a
        // colour, and not a bar, so it can't be read as an environment band, UI_SPEC §5). Success shows nothing.
        if line.mark.prompt && line.mark.exit.is_some_and(|e| e.failed()) {
            let d = (pad.0 * 0.55).max(px(3.0)).min(px(6.0));
            let x = bounds.origin.x + (pad.0 - d) * 0.5;
            let cy = y + (line_h - d) * 0.5;
            window.paint_quad(
                fill(Bounds::new(point(x, cy), gsize(d, d)), c(color::ERROR)).corner_radii(d * 0.2),
            );
        }
        // Backgrounds and selection: walk runs in cell units (wide characters take two cells).
        let mut col = 0usize;
        let mut byte = 0usize;
        let mut runs = Vec::with_capacity(line.runs.len());
        for run in &line.runs {
            let text = &line.text[byte..byte + run.len];
            let cells: usize = text
                .chars()
                .map(|ch| UnicodeWidthChar::width(ch).unwrap_or(1).max(1))
                .sum::<usize>()
                - text
                    .chars()
                    .filter(|ch| UnicodeWidthChar::width(*ch) == Some(0))
                    .count();
            let bg = if run.selected {
                Some(selection_bg)
            } else {
                run.bg.map(lit)
            };
            if let Some(bg) = bg {
                let x = origin.x + cell_w * col as f32;
                window.paint_quad(fill(
                    Bounds::new(point(x, y), gsize(cell_w * cells as f32, line_h)),
                    bg,
                ));
            }
            let mut f = mono.clone();
            if run.bold {
                f.weight = FontWeight::BOLD;
            }
            if run.italic {
                f.style = FontStyle::Italic;
            }
            runs.push(TextRun {
                len: run.len,
                font: f,
                color: lit(run.fg),
                background_color: None,
                // An OSC 8 link is underlined in the link colour while it's hovered or keyboard-focused (TERM-008).
                underline: (run.underline || run.link_hover).then(|| UnderlineStyle {
                    thickness: px(1.0),
                    color: Some(if run.link_hover {
                        link_colour
                    } else {
                        lit(run.fg)
                    }),
                    wavy: false,
                }),
                strikethrough: None,
            });
            col += cells;
            byte += run.len;
        }
        if highlight {
            highlighter(rich).spans(&line.text, &mut spans);
            // A role the scheme can't show readably keeps the default colour (contrast guard).
            runs = apply_highlight(runs, &spans, default_fg, |role| {
                roles.get(role).map(lit).unwrap_or(default_fg)
            });
        }
        paint_text(
            &line.text, &runs, origin.x, y, cell_w, line_h, font_size, window, cx,
        );
    }

    // Cursor: filled block when focused (character redrawn in the "on fill" colour), hollow when not.
    if let Some(cur) = snap
        .cursor
        .filter(|c| c.visible && snap.display_offset == 0)
    {
        let x = origin.x + cell_w * f32::from(cur.col);
        let y = origin.y + line_h * f32::from(cur.row);
        let rect = Bounds::new(point(x, y), gsize(cell_w, line_h));
        if focused {
            window.paint_quad(fill(rect, lit(palette.cursor)));
            if let Some(ch) = char_at_cell(snap, cur.row, cur.col).filter(|ch| !ch.is_whitespace())
            {
                let run = TextRun {
                    len: ch.len_utf8(),
                    font: mono,
                    color: lit(palette.cursor_text),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let shaped = window.text_system().shape_line(
                    SharedString::from(ch.to_string()),
                    font_size,
                    &[run],
                    Some(cell_w),
                );
                let _ = shaped.paint(point(x, y), line_h, TextAlign::Left, None, window, cx);
            }
        } else {
            window.paint_quad(gpui::outline(
                rect,
                lit(palette.cursor),
                gpui::BorderStyle::Solid,
            ));
        }
    }
}

fn char_at_cell(snap: &Snapshot, row: u16, col: u16) -> Option<char> {
    let line = snap.lines.get(usize::from(row))?;
    let mut c = 0usize;
    for ch in line.text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(1);
        if w == 0 {
            continue;
        }
        if c == usize::from(col) {
            return Some(ch);
        }
        c += w;
        if c > usize::from(col) {
            return None;
        }
    }
    None
}

/// Draws IME pre-edit text over the cursor, underlined, on the raised surface colour.
#[allow(clippy::too_many_arguments)]
fn paint_marked(
    snap: &Snapshot,
    palette: &Palette,
    bounds: Bounds<Pixels>,
    pad: (Pixels, Pixels),
    mono: gpui::Font,
    font_size: Pixels,
    cell_w: Pixels,
    line_h: Pixels,
    text: &str,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(cur) = snap.cursor else { return };
    let x = bounds.origin.x + pad.0 + cell_w * f32::from(cur.col);
    let y = bounds.origin.y + pad.1 + line_h * f32::from(cur.row);
    let cells: usize = text
        .chars()
        .map(|ch| UnicodeWidthChar::width(ch).unwrap_or(1))
        .sum();
    window.paint_quad(fill(
        Bounds::new(point(x, y), gsize(cell_w * cells.max(1) as f32, line_h)),
        c(color::RAISED),
    ));
    let run = TextRun {
        len: text.len(),
        font: mono,
        color: lit(palette.foreground),
        background_color: None,
        underline: Some(UnderlineStyle {
            thickness: px(1.0),
            color: Some(lit(palette.cursor)),
            wavy: false,
        }),
        strikethrough: None,
    };
    let shaped = window.text_system().shape_line(
        SharedString::from(text.to_string()),
        font_size,
        &[run],
        None,
    );
    let _ = shaped.paint(point(x, y), line_h, TextAlign::Left, None, window, cx);
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// OS text input (insertText / IME composition). Committed text is written to the PTY; pre-edit text is only drawn.
impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        range: std::ops::Range<usize>,
        adjusted_range: &mut Option<std::ops::Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let marked = self.marked.clone().unwrap_or_default();
        let units: Vec<u16> = marked.encode_utf16().collect();
        let end = range.end.min(units.len());
        let start = range.start.min(end);
        adjusted_range.replace(start..end);
        Some(String::from_utf16_lossy(&units[start..end]))
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let len = self.marked.as_deref().map_or(0, utf16_len);
        Some(UTF16Selection {
            range: len..len,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<std::ops::Range<usize>> {
        self.marked.as_deref().map(|m| 0..utf16_len(m))
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.marked = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<std::ops::Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = None;
        if self.exited {
            // Plain letters can reach an ended pane only as committed text: route them to the reconnect bar,
            // unless key_down already handled this keystroke.
            if !std::mem::take(&mut self.bar_key_taken) {
                let t = text.trim();
                if t.chars().count() == 1 {
                    let lower = t.to_ascii_lowercase();
                    let p = self.link.key_with(&lower, lower != t);
                    self.apply_press(p, cx);
                }
            }
            cx.notify();
            return;
        }
        if text.is_empty()
            || self.pending_paste.is_some()
            || self.link_card.is_some()
            || self.link_focus.is_some()
        {
            cx.notify();
            return;
        }
        // Committed text from the keyboard / IME / dictation. Newlines become CR like a typed Enter.
        let bytes = text.replace("\r\n", "\r").replace('\n', "\r").into_bytes();
        self.session.scroll_to_bottom();
        self.session.selection_clear();
        self.typed(bytes, cx);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<std::ops::Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<std::ops::Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = (!new_text.is_empty()).then(|| new_text.to_string());
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: std::ops::Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // Where the IME candidate window should appear: just at the cursor cell.
        let (col, row) = self.last_cursor.unwrap_or((0, 0));
        let (cw, lh) = self.cell;
        Some(Bounds::new(
            point(
                element_bounds.origin.x + self.pad.0 + cw * f32::from(col),
                element_bounds.origin.y + self.pad.1 + lh * f32::from(row),
            ),
            gsize(cw, lh),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        !self.exited
    }
}

/// Clips styled runs to the byte range `start..end` of the line.
fn runs_for(runs: &[TextRun], start: usize, end: usize) -> Vec<TextRun> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    for r in runs {
        let (a, b) = (pos, pos + r.len);
        pos = b;
        let (s, e) = (a.max(start), b.min(end));
        if s < e {
            let mut clipped = r.clone();
            clipped.len = e - s;
            out.push(clipped);
        }
    }
    out
}

/// Paints one line on the cell grid. ASCII lines are shaped once with every glyph forced to one cell (fast path);
/// lines with wide characters are split so each wide glyph is centred in its two cells and never squeezes its neighbours.
#[allow(clippy::too_many_arguments)]
fn paint_text(
    text: &str,
    runs: &[TextRun],
    x0: Pixels,
    y: Pixels,
    cell_w: Pixels,
    line_h: Pixels,
    font_size: Pixels,
    window: &mut Window,
    cx: &mut App,
) {
    let paint = |start: usize,
                 end: usize,
                 col: usize,
                 force: Option<Pixels>,
                 center_cells: usize,
                 window: &mut Window,
                 cx: &mut App| {
        if start >= end {
            return;
        }
        let shaped = window.text_system().shape_line(
            SharedString::from(text[start..end].to_string()),
            font_size,
            &runs_for(runs, start, end),
            force,
        );
        let mut x = x0 + cell_w * col as f32;
        if center_cells > 0 {
            let slot = cell_w * center_cells as f32;
            if shaped.width < slot {
                x += (slot - shaped.width) / 2.0;
            }
        }
        let _ = shaped.paint(point(x, y), line_h, TextAlign::Left, None, window, cx);
    };
    if text.is_ascii() {
        paint(0, text.len(), 0, Some(cell_w), 0, window, cx);
        return;
    }
    let (mut col, mut seg_start, mut seg_col) = (0usize, 0usize, 0usize);
    let mut chars = text.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        match UnicodeWidthChar::width(ch).unwrap_or(1) {
            0 => {}
            2 => {
                paint(seg_start, i, seg_col, Some(cell_w), 0, window, cx);
                // Keep combining marks / variation selectors with their base glyph.
                let mut end = i + ch.len_utf8();
                while let Some(&(j, next)) = chars.peek() {
                    if UnicodeWidthChar::width(next) == Some(0) {
                        end = j + next.len_utf8();
                        chars.next();
                    } else {
                        break;
                    }
                }
                paint(i, end, col, None, 2, window, cx);
                col += 2;
                seg_start = end;
                seg_col = col;
            }
            _ => col += 1,
        }
    }
    paint(seg_start, text.len(), seg_col, Some(cell_w), 0, window, cx);
}

/// Side of a strip pane button (APP_REVIEW_R1 #5: 20–24 px targets).
const PANE_BUTTON: f32 = 20.0;

/// What the identity strip shows besides the pane buttons, for deciding whether they fit.
#[derive(Clone, Copy, Debug, Default)]
struct StripContent {
    text_chars: usize,
    env: bool,
    kind: bool,
    local: bool,
    telnet: bool,
    state: bool,
    /// `Some(failed)` while logging.
    log: Option<bool>,
    note_chars: usize,
    serial: bool,
    /// The "Send saved password" button's label length (0 when it isn't shown).
    saved_chars: usize,
}

/// A strip note's text size and line height: two lines of it fit the strip's height (BUG-087), so a note that wraps never
/// makes the strip, or the terminal under it, change size.
const NOTE_TEXT: f32 = 11.0;
const NOTE_LINES: usize = 2;
const NOTE_LINE: f32 = size::IDENTITY_STRIP / NOTE_LINES as f32;

/// How much faster than a note's text the strip's engine detail shrinks (flex-shrink weight): it is gone before the
/// note loses a character (BUG-084).
const STRIP_DETAIL_SHRINK: f32 = 1000.0;

/// Width the strip needs without the pane buttons, in logical px. Estimates from the 12 px UI and mono faces
/// (JetBrains Mono advances 0.6 em); a little generous so the buttons go before the text could be cut.
fn strip_needs(s: &StripContent) -> f32 {
    const CHAR: f32 = 7.3;
    const GAP: f32 = 8.0;
    let mut w = 16.0 + 14.0 + s.text_chars as f32 * CHAR;
    let mut items = 2.0;
    let mut add = |px_: f32| {
        w += px_;
        items += 1.0;
    };
    if s.env {
        add(64.0);
    }
    if s.kind {
        add(48.0);
    }
    if s.local {
        add(52.0);
    }
    if s.telnet {
        add(170.0);
    }
    if s.state {
        add(104.0);
    }
    match s.log {
        Some(false) => add(40.0),
        Some(true) => add(300.0),
        None => {}
    }
    if s.note_chars > 0 {
        add(s.note_chars as f32 * 6.8);
    }
    if s.serial {
        add(150.0);
    }
    if s.saved_chars > 0 {
        add(260.0 + s.saved_chars as f32 * 6.8);
    }
    w + items * GAP
}

/// Whether the split and close buttons fit beside everything else on a strip `width` px wide.
fn pane_buttons_fit(width: f32, s: &StripContent) -> bool {
    width >= strip_needs(s) + PANE_BUTTONS
}

/// Width of the split and close buttons with their gaps.
const PANE_BUTTONS: f32 = 3.0 * PANE_BUTTON + 2.0 * 2.0 + 8.0;

/// Average advance of the 11 px UI face (the PROD note's 53 characters take about 350 px), and what wrapping at a
/// word break can leave unused on the first line.
const NOTE_CHAR: f32 = 6.6;
const NOTE_WRAP_SLACK: f32 = 48.0;

/// Whether a note of `chars` characters fits on the two lines a strip `width` px wide leaves it (BUG-087). Uses
/// [`strip_needs`], which is generous, so a note close to the limit takes its short form rather than being cut.
fn note_fits(width: f32, s: &StripContent, buttons: bool, chars: usize) -> bool {
    let others = StripContent {
        note_chars: 0,
        ..*s
    };
    let room = width - strip_needs(&others) - if buttons { PANE_BUTTONS } else { 0.0 } - 8.0;
    chars as f32 * NOTE_CHAR + NOTE_WRAP_SLACK <= room * NOTE_LINES as f32
}

/// What the identity strip leads with, and its band (PREMIUM_R3 T1, T3).
#[derive(Debug, PartialEq)]
pub(crate) struct StripSpec {
    /// The environment plate, filled, first on the strip (remote panes of a classified session).
    pub env: Option<String>,
    pub band: StripBand,
}

#[derive(Debug, PartialEq)]
pub(crate) enum StripBand {
    /// The environment's band (colour and pattern, `workspace::band`).
    Env,
    Plain(u32),
}

pub(crate) fn strip_spec(identity: &Identity, environment: Option<&str>) -> StripSpec {
    let classified = environment.filter(|e| crate::workspace::env_style(Some(e)).is_some());
    match identity {
        // A local shell is never PROD: quiet band (R3 T3), no environment plate.
        Identity::Local { .. } => StripBand::Plain(color::BORDER).into_spec(None),
        // Telnet is unencrypted first; a classified Telnet session still shows its environment plate.
        Identity::Telnet { .. } => StripSpec {
            env: classified.map(str::to_string),
            band: if classified.is_some() {
                StripBand::Env
            } else {
                StripBand::Plain(color::WARN)
            },
        },
        _ => match classified {
            Some(e) => StripBand::Env.into_spec(Some(e.to_string())),
            None => StripBand::Plain(color::SEPARATOR_STRONG).into_spec(None),
        },
    }
}

/// The same rule for a remote pane that isn't a terminal (an RDP tab): `(environment plate, plain band colour)`;
/// a `None` band colour means the environment's own band.
pub(crate) fn strip_spec_remote(environment: Option<&str>) -> (Option<String>, Option<u32>) {
    let classified = environment.filter(|e| crate::workspace::env_style(Some(e)).is_some());
    match classified {
        Some(e) => (Some(e.to_string()), None),
        None => (None, Some(color::SEPARATOR_STRONG)),
    }
}

impl StripBand {
    fn into_spec(self, env: Option<String>) -> StripSpec {
        StripSpec { env, band: self }
    }
}

/// The web address under display column `col` of a terminal line, if any: `http://` or `https://` only (never
/// `file:`, `javascript:` or custom schemes), surrounding brackets, quotes and trailing punctuation trimmed, no
/// control characters, at most 2048 characters (TERM-107).
fn url_at(text: &str, col: usize) -> Option<String> {
    // Display column → byte offset (wide characters take two columns).
    let mut c = 0usize;
    let mut at = None;
    for (i, ch) in text.char_indices() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if col >= c && col < c + w.max(1) {
            at = Some(i);
            break;
        }
        c += w;
    }
    let at = at?;
    let is_sep = |ch: char| ch.is_whitespace() || matches!(ch, '"' | '\'' | '<' | '>' | '`' | '|');
    let start = text[..at].rfind(is_sep).map_or(0, |i| {
        i + text[i..].chars().next().map_or(1, char::len_utf8)
    });
    let end = text[at..].find(is_sep).map_or(text.len(), |i| at + i);
    let mut word = &text[start..end];
    word = word.trim_start_matches(['(', '[', '{']);
    // Trailing punctuation, and a closing bracket that has no opening one inside the address.
    loop {
        let trimmed = word.trim_end_matches(['.', ',', ';', ':', '!', '?']);
        let unbalanced = |open: char, close: char| {
            trimmed.ends_with(close)
                && trimmed.matches(open).count() < trimmed.matches(close).count()
        };
        let next = if unbalanced('(', ')') || unbalanced('[', ']') || unbalanced('{', '}') {
            &trimmed[..trimmed.len() - 1]
        } else {
            trimmed
        };
        if next.len() == word.len() {
            break;
        }
        word = next;
    }
    let lower = word.to_ascii_lowercase();
    let scheme_ok = lower.starts_with("https://") || lower.starts_with("http://");
    let rest = word.split_once("://").map_or("", |(_, r)| r);
    if !scheme_ok || rest.is_empty() || word.len() > 2048 || word.chars().any(char::is_control) {
        return None;
    }
    Some(word.to_string())
}

/// Whether a remote program's clipboard write (OSC 52) may reach the OS clipboard: only when it arrived within 3 s
/// after your own typing in that pane (not before it), and at most 1 MB.
fn osc52_allowed(
    typed_at: Option<std::time::Instant>,
    requested_at: std::time::Instant,
    len: usize,
) -> bool {
    typed_at
        .and_then(|t| requested_at.checked_duration_since(t))
        .is_some_and(|d| d <= std::time::Duration::from_secs(3))
        && len <= 1 << 20
}

/// A session's notice inbox and the callback that fills it from the session's I/O thread.
fn notice_inbox() -> (
    std::sync::Arc<NoticeInbox>,
    impl Fn(Notice) + Send + Sync + 'static,
) {
    let inbox = std::sync::Arc::new(NoticeInbox::default());
    let post = inbox.clone();
    (inbox, move |n| post.post(n))
}

/// The pane title after the program set `reported` (empty or blank = back to the default): `None` when that is the
/// title the pane already has.
fn next_title(current: &str, reported: String, default: impl FnOnce() -> String) -> Option<String> {
    let title = if reported.trim().is_empty() {
        default()
    } else {
        reported
    };
    (title != current).then_some(title)
}

/// The file a save writes: the chosen name with a `.html` / `.txt` (or `.log`) extension. When the extension had to
/// be added and a file with that new name exists, a number is added instead of replacing it: the save dialog only
/// confirmed replacing the name it showed.
pub(crate) fn saved_name(chosen: std::path::PathBuf, html: bool) -> std::path::PathBuf {
    let ext_ok = chosen
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            let ok: &[&str] = if html {
                &["html", "htm"]
            } else {
                &["txt", "log"]
            };
            ok.iter().any(|x| e.eq_ignore_ascii_case(x))
        });
    if ext_ok {
        return chosen;
    }
    let ext = if html { "html" } else { "txt" };
    let base = chosen
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".into());
    let mut p = chosen.with_file_name(format!("{base}.{ext}"));
    let mut n = 1;
    while std::fs::symlink_metadata(&p).is_ok() && n < 1000 {
        p = chosen.with_file_name(format!("{base}-{n}.{ext}"));
        n += 1;
    }
    p
}

#[cfg(test)]
mod tests {
    #[test]
    fn web_addresses_under_the_pointer_are_found_and_nothing_else_opens() {
        use super::url_at;
        let line =
            "see https://myxterm.org/news/rdp-in-a-tab. and (http://example.test/a_(b)) done";
        assert_eq!(
            url_at(line, 6).as_deref(),
            Some("https://myxterm.org/news/rdp-in-a-tab")
        );
        assert_eq!(
            url_at(line, 50).as_deref(),
            Some("http://example.test/a_(b)")
        );
        assert_eq!(url_at(line, 1), None, "plain word");
        for bad in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "ssh://host",
            "https://",
            "ftp://x.test",
        ] {
            assert_eq!(url_at(bad, 2), None, "{bad}");
        }
        // Wide characters before the address shift columns by two each.
        let wide = "日本 https://a.test/x";
        assert_eq!(url_at(wide, 6).as_deref(), Some("https://a.test/x"));
        assert_eq!(
            url_at("<https://a.test/q?x=1&y=2>", 3).as_deref(),
            Some("https://a.test/q?x=1&y=2")
        );
    }

    #[test]
    fn remote_clipboard_writes_need_recent_typing_and_a_size_cap() {
        use super::osc52_allowed;
        use std::time::{Duration, Instant};
        let typed = Instant::now();
        let after = |ms| typed + Duration::from_millis(ms);
        assert!(
            osc52_allowed(Some(typed), after(200), 10),
            "a yank right after a keystroke"
        );
        assert!(
            !osc52_allowed(None, after(200), 10),
            "nothing typed in this pane"
        );
        assert!(
            !osc52_allowed(Some(typed), after(30_000), 10),
            "a program writing on its own"
        );
        assert!(
            !osc52_allowed(Some(after(200)), typed, 10),
            "a request that was waiting before you typed"
        );
        assert!(
            !osc52_allowed(Some(typed), after(200), (1 << 20) + 1),
            "over 1 MB"
        );
    }

    /// Listeners (the window chrome) hear about a title only when it changed.
    #[test]
    fn a_repeated_title_is_not_a_change() {
        use super::next_title;
        let default = || "本地 shell".to_string();
        assert_eq!(
            next_title("本地 shell", "vim notes".into(), default).as_deref(),
            Some("vim notes")
        );
        assert_eq!(next_title("vim notes", "vim notes".into(), default), None);
        assert_eq!(
            next_title("vim notes", "  ".into(), default).as_deref(),
            Some("本地 shell"),
            "a blank title is the default one"
        );
        assert_eq!(next_title("本地 shell", String::new(), default), None);
    }

    /// Discussion #90 (TERM-124): the selection is copied on release only with the setting on, and only when a
    /// mouse selection was in progress.
    #[test]
    fn copy_on_select_copies_only_when_turned_on_and_selecting() {
        assert!(copy_on_release(true, true));
        assert!(!copy_on_release(true, false), "off by default: ⌘C copies");
        assert!(
            !copy_on_release(false, true),
            "a button release with no selection in progress"
        );
    }

    /// UI_SPEC §5: a mouse button pastes only when Settings gives it that job, and never in a PROD pane.
    #[test]
    fn mouse_paste_follows_the_setting_and_is_refused_in_prod() {
        use crate::app_settings::MousePaste::*;
        for prod in [false, true] {
            for right in [false, true] {
                assert_eq!(click_paste(Off, right, prod), ClickPaste::Ignore);
            }
        }
        assert_eq!(click_paste(RightClick, true, false), ClickPaste::Paste);
        assert_eq!(click_paste(RightClick, false, false), ClickPaste::Ignore);
        assert_eq!(click_paste(MiddleClick, false, false), ClickPaste::Paste);
        assert_eq!(click_paste(MiddleClick, true, false), ClickPaste::Ignore);
        assert_eq!(click_paste(Both, true, false), ClickPaste::Paste);
        assert_eq!(click_paste(Both, false, false), ClickPaste::Paste);
        // PROD: the button that would paste says why it doesn't; the other stays silent.
        assert_eq!(click_paste(RightClick, true, true), ClickPaste::RefusedProd);
        assert_eq!(click_paste(Both, false, true), ClickPaste::RefusedProd);
        assert_eq!(click_paste(RightClick, false, true), ClickPaste::Ignore);
    }

    /// REG-126 (BUG-072): a pane that is already open follows its saved session into PROD and out of it, and every
    /// guard of the pane answers from that one current state: the paste card, right-click paste, and the reconnect
    /// bar's second press. Covers both ways a session becomes PROD: an edit of the session, and its custom label
    /// being marked production-like.
    #[test]
    fn an_open_pane_follows_its_session_into_and_out_of_prod() {
        use super::{ClickPaste, click_paste};
        use crate::app_settings::MousePaste::RightClick;
        use crate::reconnect::{Ask, Link, Press};
        use crate::workspace::Safety;
        use myxterm_sessions::Entry;
        use myxterm_sessions::env_labels::{self, EnvColour, EnvLabel, EnvLabels};

        // What the pane does with one line ending in Enter, a right click and a press of Reconnect, all read from
        // the pane's link, as `paste_text`, `send_paste`, `mouse_paste` and the bar do.
        fn guards(link: &mut Link) -> (bool, ClickPaste, Press) {
            link.dropped(Some("connection lost".into()));
            // Each look starts unarmed (Esc), so a second press is never mistaken for the first.
            let _ = link.key("escape");
            let asks =
                crate::paste_guard::check("systemctl restart nginx\n").needs_confirm(link.prod());
            let click = click_paste(RightClick, true, link.prod());
            (asks, click, link.press(Ask::Reconnect))
        }
        // What the workspace does for every open pane when sessions or labels change (`rebind_open`).
        fn resync(bound: &mut Safety, link: &mut Link, entry: Option<&Entry>) -> bool {
            match bound.now(entry) {
                Some(next) => {
                    link.set_prod(next.prod);
                    *bound = next;
                    true
                }
                None => false,
            }
        }
        const OPEN: (bool, ClickPaste, Press) =
            (false, ClickPaste::Paste, Press::Run(Ask::Reconnect));
        const GUARDED: (bool, ClickPaste, Press) =
            (true, ClickPaste::RefusedProd, Press::Armed(Ask::Reconnect));

        let _labels = crate::workspace::labels_test_lock();
        let mut entry = Entry {
            id: "s-1".into(),
            name: "core-sw".into(),
            host: "core-sw.example".into(),
            environment: Some("lab".into()),
            ..Entry::default()
        };
        // The pane opens on a lab session.
        let mut bound = Safety::of(&entry);
        let mut link = Link::default();
        link.bind(Some(entry.id.clone()), bound.prod);
        assert_eq!(guards(&mut link), OPEN);
        assert!(
            !resync(&mut bound, &mut link, Some(&entry)),
            "nothing changed"
        );

        // The session is edited to PROD while the pane is open: every guard is on from the next action.
        entry.environment = Some("Production".into());
        assert!(resync(&mut bound, &mut link, Some(&entry)));
        assert_eq!(
            bound.env.as_deref(),
            Some("Production"),
            "the strip shows it"
        );
        assert_eq!(guards(&mut link), GUARDED);
        assert_eq!(
            link.key("enter"),
            Press::Ignored,
            "Enter is no choice on PROD"
        );
        assert_eq!(link.press(Ask::Reconnect), Press::Run(Ask::Reconnect));

        // Edited back: the pane stops guarding, and a press that was armed under the old rule is dropped.
        assert_eq!(link.press(Ask::Duplicate), Press::Armed(Ask::Duplicate));
        entry.environment = Some("lab".into());
        assert!(resync(&mut bound, &mut link, Some(&entry)));
        assert_eq!(link.armed(), None);
        assert_eq!(guards(&mut link), OPEN);

        // A custom label: not PROD until the label is marked production-like. The session itself didn't change.
        let name = "Zz Rebind Label";
        let label = |production_like| {
            EnvLabels::new(vec![EnvLabel {
                name: name.into(),
                colour: EnvColour::Orange,
                production_like,
            }])
            .expect("labels")
        };
        entry.environment = Some(name.into());
        env_labels::install(label(false));
        assert!(resync(&mut bound, &mut link, Some(&entry)));
        assert_eq!(guards(&mut link), OPEN);
        env_labels::install(label(true));
        assert!(resync(&mut bound, &mut link, Some(&entry)));
        assert_eq!(guards(&mut link), GUARDED);

        // The saved session can't be found (deleted, sessions unavailable): the pane keeps its guards...
        assert!(!resync(&mut bound, &mut link, None));
        assert_eq!(guards(&mut link), GUARDED);
        // ...and gets them if the label it carries becomes production-like only now.
        env_labels::install(label(false));
        assert!(resync(&mut bound, &mut link, Some(&entry)));
        assert_eq!(guards(&mut link), OPEN);
        env_labels::install(label(true));
        assert!(resync(&mut bound, &mut link, None));
        assert_eq!(guards(&mut link), GUARDED);
        // A missing record never removes a guard, even when the label is no longer production-like.
        env_labels::install(EnvLabels::default());
        assert!(!resync(&mut bound, &mut link, None));
        assert_eq!(guards(&mut link), GUARDED);
    }

    /// REG-126: the pane has one PROD state. Nothing in the pane decides PROD from its own copy of the environment
    /// (the right-click paste did, so it could disagree with the paste card), and `rebind_safety` is the one place
    /// that changes it after the pane opened.
    #[test]
    fn every_guard_of_the_pane_reads_the_link() {
        let src = include_str!("terminal_view.rs");
        let code = src.split("#[cfg(test)]\nmod tests").next().unwrap_or(src);
        assert_eq!(
            code.matches("is_prod_env").count(),
            0,
            "a guard decides PROD by itself instead of reading self.link.prod()"
        );
        let body = |name: &str| -> &str {
            let start = code
                .find(&format!("fn {name}("))
                .unwrap_or_else(|| panic!("fn {name}"));
            &code[start..start + code[start..].find("\n    }\n").expect("end")]
        };
        for guard in [
            "mouse_paste",
            "paste_text",
            "send_paste",
            "send_saved_password",
        ] {
            assert!(body(guard).contains("self.link.prod()"), "{guard}");
        }
        let rebind = body("rebind_safety");
        assert!(rebind.contains("self.link.set_prod(prod);"));
        assert!(rebind.contains("self.saved_password = None;"));
        assert_eq!(code.matches("self.link.set_prod(").count(), 1);
    }

    /// The mouse paste and the Paste action share one path, so the paste guard (TERM-009) covers both: the mouse
    /// handler never writes to the session itself.
    #[test]
    fn mouse_paste_goes_through_the_guarded_paste_path() {
        let src = include_str!("terminal_view.rs");
        let code = src.split("#[cfg(test)]\nmod tests").next().unwrap_or(src);
        let start = code.find("fn mouse_paste(").expect("mouse_paste");
        let body = &code[start..start + code[start..].find("\n    }\n").expect("end")];
        assert!(body.contains("self.paste_text("));
        assert!(!body.contains("self.session.paste(") && !body.contains("self.pasted("));
        assert!(!body.contains("self.session.write("));
        // PROD is refused before the clipboard is read.
        let refused = body
            .find("ClickPaste::RefusedProd =>")
            .expect("refusal arm");
        let read = body.find("read_from_clipboard").expect("clipboard read");
        assert!(refused < read);
    }

    /// The paint code draws palette and server colours with `lit`, never with the role resolver `c`
    /// (theme::literal_colours_ignore_roles explains the high-contrast bug this prevents).
    #[test]
    fn terminal_colours_never_go_through_the_role_resolver() {
        let src = include_str!("terminal_view.rs");
        let code = src.split("#[cfg(test)]\nmod tests").next().unwrap_or(src);
        for bad in ["c(palette.", "c(run.", "map(c)"] {
            let hits: Vec<usize> = code
                .lines()
                .enumerate()
                .filter(|(_, l)| l.contains(bad) && !l.contains(&format!("lit({})", &bad[2..])))
                .map(|(i, _)| i + 1)
                .collect();
            assert!(hits.is_empty(), "{bad} on lines {hits:?}: use theme::lit");
        }
    }

    use super::*;

    /// VAULT_R1 §5: Telnet and serial never send a saved password by themselves (no prompt matching). The only
    /// callers of `send_saved_password` are the action binding (a key press) and the strip button (a click); the
    /// output path (`handle`) never releases a credential.
    #[test]
    fn telnet_never_sends_the_saved_password_by_itself() {
        let src = include_str!("terminal_view.rs");
        let code = src.split("#[cfg(test)]\nmod tests").next().unwrap_or(src);
        let calls: Vec<&str> = code
            .match_indices("send_saved_password")
            .map(|(at, _)| {
                let line_start = code[..at].rfind('\n').map_or(0, |i| i + 1);
                let line_end = code[at..].find('\n').map_or(code.len(), |i| at + i);
                code[line_start..line_end].trim()
            })
            .collect();
        assert_eq!(
            calls,
            vec![
                "fn send_saved_password(",
                "this.send_saved_password(&SendSavedPassword, window, cx);",
                ".on_action(cx.listener(Self::send_saved_password))",
            ],
            "every use of send_saved_password"
        );
        assert_eq!(
            code.matches("release_to(").count(),
            1,
            "one release, in send_saved_password"
        );
        let handle = code
            .split("fn handle(")
            .nth(1)
            .and_then(|rest| rest.split("\n    fn ").next())
            .expect("the output handler");
        assert!(!handle.contains("saved_password") && !handle.contains("release"));
    }

    /// PR #50 live test: X11 notes are pane notes in a bar above the terminal, kept bounded and not repeated.
    #[test]
    fn pane_notes_are_bounded_and_not_repeated() {
        let note = |t: &str| Note {
            level: NoteLevel::Info,
            text: t.into(),
            action: None,
        };
        let mut v = Vec::new();
        push_note(&mut v, xquartz_note());
        push_note(&mut v, xquartz_note());
        assert_eq!(v.len(), 1, "the same note once");
        for i in 0..MAX_NOTES {
            push_note(&mut v, note(&format!("n{i}")));
        }
        assert_eq!(v.len(), MAX_NOTES);
        assert_eq!(v[0].text, "n0", "the oldest went first");
        assert_eq!(xquartz_note().action, Some(NoteAction::StartXQuartz));
        let ok = started_note(Ok(()));
        assert!(ok.action.is_none() && ok.text.contains("重新连接"));
        let err = started_note(Err(std::io::Error::other("nope")));
        assert!(err.level == NoteLevel::Warn && err.text.contains("nope"));
    }

    /// The bar sits between the identity strip and the terminal: never inside the terminal's box (an overlay there
    /// covered the first lines, and its × didn't take clicks).
    #[test]
    fn notes_render_outside_the_terminal_box() {
        let src = include_str!("terminal_view.rs");
        let code = src.split("#[cfg(test)]\nmod tests").next().unwrap_or(src);
        let strip = code
            .find(".child(self.identity_strip(focused, cx))")
            .expect("strip");
        let bar = code.find(".when_some(self.notes_bar(cx)").expect("bar");
        let term = code.find(".id(\"terminal\")").expect("terminal");
        assert!(strip < bar && bar < term);
    }

    #[test]
    fn highlight_recolours_only_default_text_and_keeps_byte_ranges() {
        use myxterm_highlight::{Role, Span};
        let font = gpui::font("JetBrains Mono");
        let fg = c(0xDDDDDD);
        let server = c(0x00AAFF);
        let run = |len: usize, color| TextRun {
            len,
            font: font.clone(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        // "backup failed: ls-blue" = 14 default bytes + 8 server-coloured bytes.
        let runs = vec![run(14, fg), run(8, server)];
        let spans = [
            Span {
                start: 7,
                end: 13,
                role: Role::Error,
            },
            Span {
                start: 15,
                end: 20,
                role: Role::Success,
            },
        ];
        let red = c(0xFF0000);
        let out = apply_highlight(runs, &spans, fg, |_| red);
        let lens: Vec<usize> = out.iter().map(|r| r.len).collect();
        assert_eq!(lens, [7, 6, 1, 8], "split at the span, rest untouched");
        assert_eq!(
            lens.iter().sum::<usize>(),
            22,
            "byte ranges cover the text exactly"
        );
        assert_eq!(out[1].color, red);
        assert_eq!(
            out[3].color, server,
            "a colour the server chose always wins"
        );
        assert_eq!(out[0].color, fg);
    }

    #[test]
    fn remote_panes_lead_with_their_environment_and_local_stays_quiet() {
        let ssh = Identity::Ssh(crate::connect::SshTarget {
            host: "192.0.2.5".into(),
            ..Default::default()
        });
        let prod = strip_spec(&ssh, Some("prod"));
        assert_eq!(
            prod.env.as_deref(),
            Some("prod"),
            "a PROD pane must carry the PROD plate"
        );
        assert_eq!(prod.band, StripBand::Env);
        let plain = strip_spec(&ssh, None);
        assert_eq!(
            plain,
            StripBand::Plain(color::SEPARATOR_STRONG).into_spec(None)
        );
        let local = strip_spec(
            &Identity::Local {
                shell: "zsh".into(),
            },
            Some("prod"),
        );
        assert_eq!(
            local.env, None,
            "a local shell is never marked as a remote environment"
        );
        assert_eq!(local.band, StripBand::Plain(color::BORDER));
        let telnet = Identity::Telnet {
            host: "192.0.2.11".into(),
            port: 23,
        };
        assert_eq!(
            strip_spec(&telnet, None).band,
            StripBand::Plain(color::WARN)
        );
        assert_eq!(strip_spec(&telnet, Some("lab")).env.as_deref(), Some("lab"));
    }

    #[test]
    fn default_scheme_sits_on_the_terminal_plane() {
        assert_eq!(Palette::default().background, color::TERMINAL);
    }

    #[test]
    fn grid_fits_inside_the_padding() {
        // 8 px each side, 6 px top and bottom at 1x.
        assert_eq!(
            grid_dims(16.0 + 80.0 * 8.0, 12.0 + 24.0 * 16.0, 8.0, 16.0, 1.0),
            (80, 24)
        );
        // One pixel short of a column or row loses it.
        assert_eq!(
            grid_dims(15.0 + 80.0 * 8.0, 11.0 + 24.0 * 16.0, 8.0, 16.0, 1.0),
            (79, 23)
        );
        // Fractional advance (Menlo 13 px ≈ 7.83 px) still gives the expected count.
        assert_eq!(
            grid_dims(16.0 + 100.0 * 7.83, 12.0 + 30.0 * 16.0, 7.83, 16.0, 2.0),
            (100, 30)
        );
        // Never below the minimum, whatever the pane size.
        assert_eq!(grid_dims(0.0, 0.0, 8.0, 16.0, 1.0), (2, 1));
        assert_eq!(grid_dims(-5.0, 3.0, 0.0, 0.0, 1.0), (2, 1));
    }

    #[test]
    fn padding_and_rows_land_on_device_pixels_at_common_scales() {
        for scale in [1.0_f32, 1.25, 1.5, 1.75, 2.0, 3.0] {
            let (x, y) = padding(scale);
            for v in [x, y, snap(16.0, scale), snap(15.0, scale)] {
                let device = v * scale;
                assert!((device - device.round()).abs() < 1e-4, "{v} at {scale}");
            }
            // Snapping moves the padding by at most half a device pixel.
            let half = 0.5 / scale + 1e-4;
            assert!(
                (x - PAD_X).abs() <= half && (y - PAD_Y).abs() <= half,
                "{x},{y} at {scale}"
            );
            let (cols, rows) = grid_dims(1000.0, 700.0, 7.83, snap(16.0, scale), scale);
            assert!(cols >= 125 && rows >= 42, "{cols}x{rows} at {scale}");
        }
    }

    #[test]
    fn grid_size_has_no_overlay_input() {
        // The find bar is an absolutely positioned child of the pane: the only inputs to the grid are the pane's
        // bounds, the cell size and the scale. The same pane gives the same grid, bar or no bar.
        let pane = (900.0, 600.0);
        let without = grid_dims(pane.0, pane.1, 7.83, 16.0, 2.0);
        let with_bar = grid_dims(pane.0, pane.1, 7.83, 16.0, 2.0);
        assert_eq!(without, with_bar);
    }

    #[test]
    fn clipboard_chords_on_windows_and_linux() {
        let off_mac = |k, ctrl, shift| clip_chord(k, ctrl, shift, false, false);
        assert_eq!(off_mac("c", true, true), Some(ClipChord::Copy));
        assert_eq!(off_mac("C", true, true), Some(ClipChord::Copy));
        assert_eq!(off_mac("insert", true, false), Some(ClipChord::Copy));
        assert_eq!(off_mac("v", true, true), Some(ClipChord::Paste));
        assert_eq!(off_mac("insert", false, true), Some(ClipChord::Paste));
        // Plain Ctrl+C / Ctrl+V belong to the shell (SIGINT, literal-next).
        assert_eq!(off_mac("c", true, false), None);
        assert_eq!(off_mac("v", true, false), None);
        assert_eq!(
            clip_chord("c", true, true, true, false),
            None,
            "Ctrl+Alt+Shift+C goes to the PTY"
        );
        // macOS uses the ⌘C / ⌘V key bindings instead.
        assert_eq!(clip_chord("c", true, true, false, true), None);
    }

    /// BUG-067: in key_down's order (clipboard chord, then `keys::route`), Windows AltGr+C / AltGr+V (Polish ć, and
    /// AltGr+Shift+C Ć) are typed, never copy or paste, and Ctrl+Shift+C / Ctrl+Shift+V still are.
    #[test]
    fn altgr_letters_are_text_and_ctrl_shift_c_still_copies() {
        let decide = |key: &str, ch: Option<&str>, ctrl, shift, alt| {
            clip_chord(key, ctrl, shift, alt, false)
                .map(Ok)
                .unwrap_or_else(|| {
                    Err(keys::route(
                        key,
                        ch,
                        Mods { ctrl, alt, shift },
                        false,
                        false,
                        true,
                    ))
                })
        };
        assert_eq!(decide("c", None, true, true, false), Ok(ClipChord::Copy));
        assert_eq!(decide("v", None, true, true, false), Ok(ClipChord::Paste));
        assert_eq!(
            decide("c", Some("ć"), true, false, true),
            Err(keys::Route::Text)
        );
        assert_eq!(
            decide("c", Some("Ć"), true, true, true),
            Err(keys::Route::Text)
        );
    }

    /// TERM-014 save output: an added extension never replaces a file the dialog didn't confirm.
    #[test]
    fn a_saved_name_gets_its_extension_without_replacing_anything() {
        let dir = std::env::temp_dir().join(format!("myxterm-saved-name-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        assert_eq!(saved_name(dir.join("a.txt"), false), dir.join("a.txt"));
        assert_eq!(saved_name(dir.join("a.LOG"), false), dir.join("a.LOG"));
        assert_eq!(saved_name(dir.join("a.htm"), true), dir.join("a.htm"));
        assert_eq!(saved_name(dir.join("a"), true), dir.join("a.html"));
        std::fs::write(dir.join("b.txt"), b"keep").expect("w");
        assert_eq!(saved_name(dir.join("b"), false), dir.join("b-1.txt"));
        assert_eq!(saved_name(dir.join("c.sh"), false), dir.join("c.sh.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Pane buttons and split resize (APP_REVIEW_R1 #4 #5).
#[cfg(test)]
mod pane_tests {
    use super::*;

    /// APP_REVIEW_R1 #5: in a narrow pane the split and close buttons go first; the identity text always stays.
    #[test]
    fn pane_buttons_collapse_before_the_identity_text() {
        // "admin@fw-edge-01 · built-in SSH (verified)", PROD.
        let prod_ssh = StripContent {
            text_chars: 42,
            env: true,
            kind: true,
            ..Default::default()
        };
        let needs = strip_needs(&prod_ssh);
        assert!(needs > 42.0 * 7.0, "the text is counted");
        assert!(pane_buttons_fit(1200.0, &prod_ssh));
        assert!(!pane_buttons_fit(needs + 20.0, &prod_ssh));
        assert!(pane_buttons_fit(
            needs + 3.0 * PANE_BUTTON + 12.0,
            &prod_ssh
        ));
        // A failed log with its buttons takes more room: the pane buttons yield to it.
        let failed = StripContent {
            log: Some(true),
            ..prod_ssh
        };
        assert!(strip_needs(&failed) > needs + 250.0);
        assert!(!pane_buttons_fit(needs + 100.0, &failed));
        // So does the telnet / serial "Send saved password" button.
        let saved = StripContent {
            saved_chars: 12,
            ..prod_ssh
        };
        assert!(strip_needs(&saved) > needs + 260.0);
        // Buttons are 20–24 px targets.
        assert!((20.0..=24.0).contains(&PANE_BUTTON));
    }

    /// The strip's pane buttons emit pane actions; the workspace runs them through the split and close paths.
    #[test]
    fn strip_buttons_are_pane_actions_with_tooltips() {
        let src = include_str!("terminal_view.rs");
        let src = src.split("#[cfg(test)]\nmod tests").next().unwrap_or(src);
        for (id, action, tip) in [
            ("pane-split-r", "PaneAction::SplitRight", "\"向右分屏\""),
            ("pane-split-d", "PaneAction::SplitDown", "\"向下分屏\""),
            ("pane-close", "PaneAction::Close", "\"关闭窗格\""),
        ] {
            let at = src.find(id).unwrap_or_else(|| panic!("{id} is drawn"));
            let rest = &src[at..at + 900.min(src.len() - at)];
            assert!(rest.contains(tip), "{id} has its tooltip");
            assert!(rest.contains(action), "{id} emits {action}");
        }
    }

    /// A split divider drag holds the grid (one window change per drag), and the column estimate for the 80-column
    /// note uses the same fit as the real layout.
    #[test]
    fn a_held_resize_skips_the_grid_fit() {
        let src = include_str!("terminal_view.rs");
        let src = src.split("#[cfg(test)]\nmod tests").next().unwrap_or(src);
        assert!(src.contains(
            "if new == self.session.size() || self.resize_held {\n            return None;"
        ));
        let at = src.find("pub fn cols_at(").expect("cols_at");
        let body = &src[at..at + 600];
        assert!(body.contains("self.pad.0") && body.contains("+ 1e-3).floor().clamp(2.0, 1000.0)"));
        let fit = src.find("fn grid_dims(").expect("grid_dims");
        assert!(src[fit..fit + 600].contains("+ 1e-3).floor().clamp(2.0, 1000.0)"));
    }
}

/// The pane as it is drawn: a real terminal view over an idle stream in GPUI's test window.
#[cfg(test)]
mod strip_ui_tests {
    use super::*;
    use gpui::{Bounds, Modifiers, Pixels, TestAppContext, VisualTestContext, point, size};

    /// The remote end of the test stream: nothing arrives until the test ends.
    struct Idle(std::sync::Mutex<Option<std::io::PipeWriter>>);
    impl myxterm_terminal::StreamControl for Idle {
        fn close(&self) {
            self.0.lock().map(|mut w| w.take()).ok();
        }
    }

    /// The window: a fixed-width column on the left (sidebar plus Files dock, as on a 1280 px screen) and the pane.
    /// The window as the workspace lays it out: the sidebar on the left, the pane, and the Files dock on the right
    /// (`files_auto::dock_width`), each a fixed column.
    struct Host {
        term: Entity<TerminalView>,
        left: f32,
        right: f32,
    }
    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .flex()
                .child(div().w(px(self.left)).flex_none())
                .child(div().flex_1().min_w_0().child(self.term.clone()))
                .child(
                    div()
                        .debug_selector(|| "files-dock".into())
                        .w(px(self.right))
                        .h_full()
                        .flex_none(),
                )
        }
    }

    /// A PROD SSH pane to `who` in a window `width` px wide with the sidebar and the Files dock open.
    fn prod_ssh_pane<'a>(
        cx: &'a mut TestAppContext,
        who: &str,
        width: f32,
    ) -> (Entity<TerminalView>, &'a mut VisualTestContext) {
        let (r, w) = std::io::pipe().expect("pipe");
        let control: std::sync::Arc<dyn myxterm_terminal::StreamControl> =
            std::sync::Arc::new(Idle(std::sync::Mutex::new(Some(w))));
        let spec = StreamSpec {
            connecting: None,
            connect: Box::new(move || {
                Ok(myxterm_terminal::Stream {
                    reader: Box::new(r),
                    writer: Box::new(std::io::sink()),
                    control,
                    banner: None,
                })
            }),
        };
        let target = crate::connect::parse(who).expect("target");
        // The workspace's columns at this width: sidebar 30 % up to 260 px, Files dock 45 % up to 380 px.
        let left = (width * 0.3).clamp(200.0, 260.0);
        let right = crate::files_auto::dock_width(width, true);
        let (host, cx) = cx.add_window_view(|_, cx| {
            let term = TerminalView::open_stream(spec, Identity::Ssh(target), cx).expect("view");
            term.update(cx, |t, cx| t.rebind_safety(true, Some("PROD".into()), cx));
            Host { term, left, right }
        });
        cx.simulate_resize(size(px(width), px(720.0)));
        cx.run_until_parked();
        let term = host.read_with(cx, |h, _| h.term.clone());
        (term, cx)
    }

    fn inside(inner: Bounds<Pixels>, outer: Bounds<Pixels>) -> bool {
        inner.left() >= outer.left()
            && inner.right() <= outer.right()
            && inner.top() >= outer.top()
            && inner.bottom() <= outer.bottom()
    }

    /// The strip as drawn now with the PROD note: the note, and who and where, inside the strip, the strip its usual
    /// height and left of the Files dock, nothing overlapping, and nothing of the note cut at the width it is drawn
    /// (BUG-087): the whole note on at most the two lines the strip holds, or its short form on one line and the key
    /// on the next. Returns the note's drawn height.
    fn check_strip(cx: &mut VisualTestContext, what: &str, mac: bool) -> Pixels {
        // Any input draws the window first: then the bounds are this frame's.
        cx.simulate_mouse_move(point(px(400.0), px(301.0)), None, Modifiers::none());
        let strip = cx.debug_bounds("strip-row").expect("strip");
        let dock = cx.debug_bounds("files-dock").expect("dock");
        let note = cx.debug_bounds("strip-note").expect("the note is drawn");
        let text = cx.debug_bounds("strip-text").expect("who and where");
        assert!(
            strip.right() <= dock.left(),
            "{what}: strip {strip:?} dock {dock:?}"
        );
        assert_eq!(
            strip.size.height,
            px(crate::theme::size::IDENTITY_STRIP),
            "{what}: the strip keeps its height"
        );
        assert!(inside(note, strip), "{what}: note {note:?} strip {strip:?}");
        assert!(inside(text, strip), "{what}: text {text:?} strip {strip:?}");
        assert!(note.left() >= text.right(), "{what}: nothing overlaps");
        // The text shaped as the strip shapes it, wrapped at `width` (less a pixel, for layout rounding): how many
        // lines it takes and its width on one line.
        let shape = |cx: &mut VisualTestContext, shown: &str, width: Option<Pixels>| {
            cx.update(|window, _| {
                let run = gpui::TextRun {
                    len: shown.len(),
                    font: window.text_style().font(),
                    color: gpui::Hsla::default(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let shaped = window
                    .text_system()
                    .shape_text(
                        shown.to_string().into(),
                        px(NOTE_TEXT),
                        &[run],
                        width.map(|w| w - px(1.0)),
                        None,
                    )
                    .expect("shaped");
                let lines = shaped
                    .iter()
                    .map(|l| l.wrap_boundaries().len() + 1)
                    .sum::<usize>();
                (lines, shaped[0].unwrapped_layout.width)
            })
        };
        let n = prod_paste_note(mac);
        match cx.debug_bounds("strip-note-key") {
            // The short form: its text whole on the first line, the key whole on the second.
            Some(key) => {
                let short = cx.debug_bounds("strip-note-short").expect("short form");
                assert!(inside(key, note), "{what}: key {key:?} note {note:?}");
                assert!(key.top() >= short.bottom(), "{what}: the key is under it");
                // Drawn on one line each, as wide as the text: nothing cut.
                let text = n.short.expect("a short form");
                let (_, natural) = shape(cx, text, None);
                assert!(short.size.width >= natural.floor(), "{what}: {text} whole");
                let (_, natural) = shape(cx, n.parts().1, None);
                assert!(key.size.width >= natural.floor(), "{what}: key whole");
            }
            // The whole note, on at most the two lines the strip holds.
            None => {
                let (needs, _) = shape(cx, &n.display(), Some(note.size.width));
                assert!(
                    needs <= NOTE_LINES,
                    "{what}: the note needs {needs} lines at {:?}",
                    note.size.width
                );
            }
        }
        note.size.height
    }

    /// REG-135 (BUG-081), B14, and REG-139 (BUG-084), B15: right- or middle-click in a PROD pane pastes nothing and
    /// says why in the identity strip. B14: the note ran past the pane's edge, under the Files dock. That fix was
    /// tested in a 640 px pane with a short host and passed, but B15 QA, with the Files dock open (a pane of about
    /// 67 columns), saw the note cut after "Ctrl+Shift" on Windows and without the final "V" on macOS: the note never
    /// gave way, so its end went past the strip. Now the strip's engine detail goes first, then the note's text
    /// (with an ellipsis); the note's end, the key to use, and who and where are never cut.
    #[gpui::test]
    fn the_prod_mouse_paste_note_is_inside_a_narrow_pane(cx: &mut TestAppContext) {
        set_mouse_paste(crate::app_settings::MousePaste::Both);
        let (term, cx) = prod_ssh_pane(cx, "ops@127.0.0.1", 1280.0);
        for button in [MouseButton::Right, MouseButton::Middle] {
            let at = point(px(400.0), px(300.0));
            cx.simulate_mouse_move(at, None, Modifiers::none());
            cx.simulate_mouse_down(at, button, Modifiers::none());
            cx.simulate_mouse_up(at, button, Modifiers::none());
            cx.run_until_parked();
            let note = term.read_with(cx, |t, _| t.break_note.clone());
            assert_eq!(
                note,
                Some(prod_paste_note(cfg!(target_os = "macos"))),
                "{button:?}"
            );
            check_strip(cx, &format!("{button:?}"), cfg!(target_os = "macos"));
        }
    }

    /// REG-139 (BUG-084) and REG-142 (BUG-087): the real layout (sidebar, pane, Files dock) at QA's width and
    /// narrower, both platforms' key texts, a short and a long host. B16 QA (about 67 columns, Files dock open) still
    /// saw the note's text cut ("Mouse paste is off in PR… use Ctrl+Shift+V"): now it wraps onto a second line
    /// inside the strip, whole; narrower (a long host at QA's width, or 1024 px) it takes its short form over the key,
    /// both whole. The strip and the terminal keep their size when it shows.
    #[gpui::test]
    fn the_prod_note_keeps_its_key_with_the_files_dock_open(cx: &mut TestAppContext) {
        // In a wide pane the note is one line.
        let (term, wide) = prod_ssh_pane(cx, "ops@127.0.0.1", 2400.0);
        for mac in [false, true] {
            term.update(wide, |t, cx| {
                t.break_note = Some(prod_paste_note(mac));
                cx.notify();
            });
            wide.run_until_parked();
            let height = check_strip(wide, &format!("wide, mac {mac}"), mac);
            assert_eq!(height, px(NOTE_LINE), "wide, mac {mac}: one line");
        }
        // QA's pane was about 67 columns with the Files dock open: a window about 1180 px wide. Narrower still, a
        // short host. (Who and where is never cut, so a pane too narrow for it and two lines of note can't show
        // both.)
        for (width, who, short) in [
            (1180.0, "ops@127.0.0.1", false),
            (1180.0, "admin@fw-edge-01.dc2.example.net", true),
            (1024.0, "ops@127.0.0.1", true),
        ] {
            let (term, cx) = prod_ssh_pane(cx, who, width);
            let grid = term.read_with(cx, |t, _| t.grid_size());
            assert!(grid.0 <= 70, "{width}: {} columns", grid.0);
            for mac in [false, true] {
                term.update(cx, |t, cx| {
                    t.break_note = Some(prod_paste_note(mac));
                    cx.notify();
                });
                cx.run_until_parked();
                let what = format!("{width} px, {who}, mac {mac}");
                check_strip(cx, &what, mac);
                assert_eq!(
                    cx.debug_bounds("strip-note-short").is_some(),
                    short,
                    "{what}: the short form"
                );
                assert_eq!(
                    term.read_with(cx, |t, _| t.grid_size()),
                    grid,
                    "{what}: the terminal keeps its size"
                );
            }
        }
    }

    /// BUG-087: the PROD note takes its short form only when two lines of what the strip leaves it are too few.
    #[test]
    fn the_prod_note_is_shortened_only_when_two_lines_are_too_few() {
        let prod_ssh = |host: &str| StripContent {
            text_chars: host.chars().count(),
            env: true,
            kind: true,
            ..StripContent::default()
        };
        let chars = prod_paste_note(false).text.chars().count();
        // QA's pane (about 540 px) with a short host: two lines; a long host there, or a 384 px pane: short form.
        assert!(note_fits(540.0, &prod_ssh("ops@127.0.0.1"), false, chars));
        let long = prod_ssh("admin@fw-edge-01.dc2.example.net");
        assert!(!note_fits(540.0, &long, false, chars));
        assert!(!note_fits(384.0, &prod_ssh("ops@127.0.0.1"), false, chars));
        // Room taken by the pane buttons counts.
        let short = prod_ssh("ops@127.0.0.1");
        let edge = (300..900)
            .map(|w| w as f32)
            .find(|w| note_fits(*w, &short, false, chars))
            .expect("fits somewhere");
        assert!(!note_fits(edge, &short, true, chars));
    }

    /// The part of the note that is never cut is the key, with "use".
    #[test]
    fn the_prod_note_keeps_the_key() {
        assert_eq!(
            prod_paste_note(false).parts(),
            ("Mouse paste is off in PROD sessions: ", "use Ctrl+Shift+V")
        );
        assert_eq!(
            prod_paste_note(true).parts(),
            ("Mouse paste is off in PROD sessions: ", "use ⌘V")
        );
        assert_eq!(
            StripNote::new("BREAK sent", false).parts(),
            ("BREAK sent", "")
        );
        // Drawn with no break opportunity inside the key part (BUG-087).
        assert_eq!(
            prod_paste_note(false).display(),
            "Mouse paste is off in PROD sessions: use\u{a0}Ctrl+Shift+V"
        );
        assert_eq!(StripNote::new("BREAK sent", false).display(), "BREAK sent");
    }
}

/// Keys typed while a built-in-engine pane connects (BUG-083): a real terminal view over a stream that records what
/// reaches the remote shell, and a sign-in pane driven as the engine's broker drives it.
#[cfg(test)]
mod type_ahead_tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use myxterm_ssh::{HopLabel, HostKey, Prompt, PromptKind};
    use myxterm_sshterm::{Ask, Card, Connected, Failure, RememberOffer, Request};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// What the remote shell received.
    #[derive(Clone, Default)]
    struct Wire(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Wire {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("wire").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Wire {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().expect("wire")).into_owned()
        }
    }

    struct Idle(Mutex<Option<std::io::PipeWriter>>);
    impl myxterm_terminal::StreamControl for Idle {
        fn close(&self) {
            self.0.lock().map(|mut w| w.take()).ok();
        }
    }

    struct Host {
        term: Entity<TerminalView>,
    }
    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(self.term.clone())
        }
    }

    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIM8/1OxuVJfoJwfOegTJmVYKog1p11Ojnp0PmCJDhdF";

    fn ask(kind: PromptKind) -> Ask {
        let key = HostKey::from_openssh(KEY).expect("test key");
        Ask::Ssh(Box::new(Prompt {
            hop: HopLabel {
                index: 0,
                count: 1,
                host: "127.0.0.1".into(),
                port: 22,
                user: "ops".into(),
            },
            kind,
            attempt: 1,
            host_key: key,
            host_key_status: None,
            host_key_first_use: true,
            after_partial_success: false,
        }))
    }

    /// A focused built-in-engine pane whose stream is open at once; the sign-in pane says when the shell is.
    fn pane(
        cx: &mut TestAppContext,
    ) -> (
        Entity<TerminalView>,
        Wire,
        tokio::sync::mpsc::Sender<Request>,
        &mut VisualTestContext,
    ) {
        let wire = Wire::default();
        let (r, w) = std::io::pipe().expect("pipe");
        let control: Arc<dyn myxterm_terminal::StreamControl> = Arc::new(Idle(Mutex::new(Some(w))));
        let writer = wire.clone();
        let spec = StreamSpec {
            connecting: None,
            connect: Box::new(move || {
                Ok(myxterm_terminal::Stream {
                    reader: Box::new(r),
                    writer: Box::new(writer),
                    control,
                    banner: None,
                })
            }),
        };
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let target = crate::connect::parse("ops@127.0.0.1").expect("target");
        let (host, cx) = cx.add_window_view(|window, cx| {
            let term = TerminalView::open_engine(spec, Identity::Ssh(target), rx, false, cx)
                .expect("view");
            window.focus(&term.focus_handle(cx), cx);
            Host { term }
        });
        cx.run_until_parked();
        let term = host.read_with(cx, |h, _| h.term.clone());
        (term, wire, tx, cx)
    }

    /// The session's writer thread is a real thread: give it time (to write, or to show nothing comes).
    fn settle(cx: &mut VisualTestContext) {
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(10));
            cx.run_until_parked();
        }
    }

    fn connected() -> Request {
        Request::Connected(Connected { hops: Vec::new() })
    }

    fn notes(term: &Entity<TerminalView>, cx: &mut VisualTestContext) -> Vec<String> {
        term.read_with(cx, |t, _| t.notes.iter().map(|n| n.text.clone()).collect())
    }

    /// Types into the pane as the keyboard does (committed text, then Return as a key).
    fn type_line(term: &Entity<TerminalView>, cx: &mut VisualTestContext, text: &str, enter: bool) {
        term.update(cx, |t, cx| {
            t.typed(text.as_bytes().to_vec(), cx);
            if enter {
                t.typed(b"\r".to_vec(), cx);
            }
        });
    }

    /// REG-138 (BUG-083), B15: double-click a session that signs in with a key, type `echo qa157` Return at once.
    /// The shell got `ho qa157`: everything typed before the engine reported the open shell was dropped. Now it is
    /// kept and sent, in order and once, when the shell is open; what is typed afterwards follows it.
    #[gpui::test]
    fn keys_typed_while_connecting_arrive_once_the_shell_is_open(cx: &mut TestAppContext) {
        let (term, wire, tx, cx) = pane(cx);
        cx.simulate_keystrokes("e c h o space q a 1 5 7 enter");
        settle(cx);
        assert_eq!(
            wire.text(),
            "",
            "nothing reaches the server before the shell is open"
        );
        let held = term.read_with(cx, |t, _| t.type_ahead.buf.clone());
        tx.try_send(connected()).expect("queue");
        settle(cx);
        assert_eq!(wire.text(), String::from_utf8_lossy(&held));
        assert!(
            wire.text().ends_with('\r') && !held.is_empty(),
            "the keys typed while connecting: {:?}",
            wire.text()
        );
        let before = wire.text();
        type_line(&term, cx, "ls", false);
        settle(cx);
        assert_eq!(
            wire.text(),
            format!("{before}ls"),
            "later keys follow, nothing twice"
        );
        assert!(notes(&term, cx).is_empty());
    }

    /// The same through the pane's own typing path, with the whole line (QA's `echo qa157`).
    #[gpui::test]
    fn a_whole_line_typed_while_connecting_is_sent_whole(cx: &mut TestAppContext) {
        let (term, wire, tx, cx) = pane(cx);
        type_line(&term, cx, "e", false);
        type_line(&term, cx, "cho qa157", true);
        settle(cx);
        assert_eq!(wire.text(), "");
        tx.try_send(connected()).expect("queue");
        settle(cx);
        assert_eq!(wire.text(), "echo qa157\r");
    }

    /// Kept type-ahead is bounded: past 4 KiB keys are counted, not kept, and the pane says so.
    #[test]
    fn type_ahead_is_bounded() {
        let mut t = TypeAhead::default();
        for _ in 0..TypeAhead::MAX {
            t.hold(b"a");
        }
        t.hold(b"b");
        t.hold(b"\x1b[A");
        let (kept, over) = t.take();
        assert_eq!(kept.len(), TypeAhead::MAX);
        assert!(kept.iter().all(|b| *b == b'a'));
        assert_eq!(over, 2, "a character and an arrow key");
        assert!(t.is_empty());
        t.hold("é".as_bytes());
        assert_eq!(t.discard(), 1);
        assert!(t.is_empty());
    }

    /// REG-138 (BUG-083), the safety half (UI_SPEC §5, BUG-066): if any card comes up while connecting, what was
    /// typed before it is dropped for good: it reaches neither the card nor, after the sign-in, the shell. Keys typed
    /// into the terminal while the card is up don't either. The pane says how many characters were not sent.
    #[gpui::test]
    fn keys_typed_around_a_card_never_reach_the_card_or_the_shell(cx: &mut TestAppContext) {
        for kind in [
            PromptKind::Password,
            PromptKind::HostKey {
                algorithm: "ssh-ed25519".into(),
                fingerprint: "SHA256:test".into(),
            },
        ] {
            let host_key = matches!(kind, PromptKind::HostKey { .. });
            let (term, wire, tx, cx) = pane(cx);
            type_line(&term, cx, "hunter2", true);
            let (card, reply) = Card::for_test(ask(kind), None, RememberOffer::None);
            tx.try_send(Request::Card(card)).expect("queue");
            settle(cx);
            let auth = term.read_with(cx, |t, _| t.auth.clone().expect("sign-in pane"));
            assert!(
                auth.read_with(cx, |a, _| a.needs_attention()),
                "the card is up"
            );
            // Typed into the terminal while the card waits.
            type_line(&term, cx, "yes", true);
            settle(cx);
            // Nothing typed reached the card: its fields are empty and it has no answer.
            let typed_into_card = auth.read_with(cx, |a, cx| a.card_has_text(cx));
            assert_eq!(typed_into_card, Some(false), "host key card: {host_key}");
            // The card goes (its answer is the card's own business), and the shell opens.
            drop(reply);
            tx.try_send(connected()).expect("queue");
            settle(cx);
            assert_eq!(
                wire.text(),
                "",
                "nothing typed around the card reaches the shell"
            );
            let n = notes(&term, cx);
            assert!(
                n.iter()
                    .any(|t| t.starts_with("8 typed characters were not sent")),
                "{n:?}"
            );
            // Once the shell is open, typing works as usual.
            type_line(&term, cx, "ls", false);
            settle(cx);
            assert_eq!(wire.text(), "ls");
        }
    }

    /// A failed attempt (connection refused, host key refused) drops what was typed; nothing is sent later.
    #[gpui::test]
    fn a_failed_attempt_drops_type_ahead(cx: &mut TestAppContext) {
        let (term, wire, tx, cx) = pane(cx);
        type_line(&term, cx, "uptime", false);
        tx.try_send(Request::Failed(Failure::Other {
            message: "connection refused".into(),
            category: "network",
        }))
        .expect("queue");
        settle(cx);
        tx.try_send(connected()).expect("queue");
        settle(cx);
        assert_eq!(wire.text(), "");
        let n = notes(&term, cx);
        assert!(
            n.iter()
                .any(|t| t.starts_with("6 typed characters were not sent")),
            "{n:?}"
        );
    }
}

/// Issue #175: the overlay scrollbar and Shift+PgUp / Shift+PgDn over the scrollback.
#[cfg(test)]
mod scrollbar_tests {
    use super::*;
    use gpui::{Modifiers, TestAppContext, VisualTestContext, point};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[test]
    fn no_scrollback_no_thumb() {
        assert_eq!(thumb_geometry(0, 30, 0, 600.0, SB_MIN_THUMB), None);
        assert!(!scrollbar_shown(false, 0, 0, &Scrollbar::default()));
    }

    #[test]
    fn thumb_is_the_visible_share_and_moves_with_the_offset() {
        // 30 rows over 90 lines of history: the thumb is a quarter of the track.
        let (top, h) = thumb_geometry(90, 30, 0, 600.0, SB_MIN_THUMB).expect("thumb");
        assert!((h - 150.0).abs() < 0.01, "{h}");
        assert!((top - 450.0).abs() < 0.01, "live: at the bottom ({top})");
        let (top, _) = thumb_geometry(90, 30, 90, 600.0, SB_MIN_THUMB).expect("thumb");
        assert!(top.abs() < 0.01, "oldest: at the top ({top})");
        let (top, _) = thumb_geometry(90, 30, 45, 600.0, SB_MIN_THUMB).expect("thumb");
        assert!((top - 225.0).abs() < 0.01, "half way ({top})");
    }

    #[test]
    fn a_full_scrollback_keeps_a_grabbable_thumb() {
        // 10 000 lines of history: the share would be under 2 px; the thumb keeps its minimum and stays in the track.
        for offset in [0, 5_000, 10_000, 99_999] {
            let (top, h) = thumb_geometry(10_000, 30, offset, 600.0, SB_MIN_THUMB).expect("thumb");
            assert_eq!(h, SB_MIN_THUMB);
            assert!(top >= 0.0 && top + h <= 600.0 + 0.01, "{offset}: {top}");
        }
        // A track shorter than the minimum: the thumb fills it.
        let (top, h) = thumb_geometry(100, 30, 0, 10.0, SB_MIN_THUMB).expect("thumb");
        assert_eq!((top, h), (0.0, 10.0));
    }

    #[test]
    fn dragging_the_thumb_maps_to_an_offset_and_clamps() {
        let (history, track) = (90, 600.0);
        let (_, h) = thumb_geometry(history, 30, 0, track, SB_MIN_THUMB).expect("thumb");
        assert_eq!(
            offset_for_thumb_top(history, 0.0, track, h),
            90,
            "top = oldest"
        );
        assert_eq!(
            offset_for_thumb_top(history, track - h, track, h),
            0,
            "bottom = live"
        );
        assert_eq!(offset_for_thumb_top(history, 225.0, track, h), 45);
        assert_eq!(
            offset_for_thumb_top(history, -500.0, track, h),
            90,
            "above the track"
        );
        assert_eq!(
            offset_for_thumb_top(history, 5_000.0, track, h),
            0,
            "below the track"
        );
        // The inverse of the geometry, for every offset.
        for offset in 0..=history {
            let (top, h) = thumb_geometry(history, 30, offset, track, SB_MIN_THUMB).expect("thumb");
            assert_eq!(offset_for_thumb_top(history, top, track, h), offset);
        }
        assert_eq!(offset_for_thumb_top(0, 10.0, track, h), 0);
        assert_eq!(offset_for_thumb_top(90, 0.0, 20.0, 24.0), 0, "no travel");
    }

    #[test]
    fn shown_only_on_the_primary_screen_and_while_relevant() {
        let idle = Scrollbar::default();
        assert!(
            !scrollbar_shown(false, 100, 0, &idle),
            "live and idle: hidden"
        );
        assert!(
            scrollbar_shown(false, 100, 5, &idle),
            "scrolled back: shown"
        );
        assert!(
            !scrollbar_shown(true, 100, 5, &idle),
            "never on the alt screen"
        );
        let hover = Scrollbar {
            hover: true,
            ..Default::default()
        };
        assert!(scrollbar_shown(false, 100, 0, &hover));
        let recent = Scrollbar {
            until: Some(std::time::Instant::now()),
            ..Default::default()
        };
        assert!(scrollbar_shown(false, 100, 0, &recent));
        assert!(!scrollbar_shown(true, 100, 0, &recent));
    }

    #[test]
    fn shift_page_keys_scroll_only_on_the_primary_screen() {
        let shift = Mods {
            shift: true,
            ..Default::default()
        };
        assert_eq!(scroll_key("pageup", shift, false, false, 30), Some(30));
        assert_eq!(scroll_key("pagedown", shift, false, false, 30), Some(-30));
        assert_eq!(
            scroll_key("pageup", shift, false, true, 30),
            None,
            "alt screen"
        );
        assert_eq!(
            scroll_key("pageup", Mods::default(), false, false, 30),
            None
        );
        let ctrl_shift = Mods {
            ctrl: true,
            ..shift
        };
        assert_eq!(
            scroll_key("pageup", ctrl_shift, false, false, 30),
            None,
            "Ctrl+Shift+PgUp is the prompt jump"
        );
        assert_eq!(
            scroll_key("pageup", shift, true, false, 30),
            None,
            "⌘ chords"
        );
        for key in ["home", "end", "up", "a"] {
            assert_eq!(scroll_key(key, shift, false, false, 30), None, "{key}");
        }
    }

    /// What the remote end received.
    #[derive(Clone, Default)]
    struct Wire(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Wire {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("wire").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct Host {
        term: Entity<TerminalView>,
    }
    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(self.term.clone())
        }
    }

    /// Keeps the remote end of the test stream open: nothing arrives from it.
    struct Idle(Mutex<Option<std::io::PipeWriter>>);
    impl myxterm_terminal::StreamControl for Idle {
        fn close(&self) {
            self.0.lock().map(|mut w| w.take()).ok();
        }
    }

    /// A focused stream pane showing `output` (seeded before the stream starts, so no reader thread runs into the
    /// test scheduler); what the pane sends lands in the wire.
    fn pane<'a>(
        cx: &'a mut TestAppContext,
        output: &[u8],
    ) -> (Entity<TerminalView>, Wire, &'a mut VisualTestContext) {
        let wire = Wire::default();
        let (r, w) = std::io::pipe().expect("pipe");
        let control: Arc<dyn myxterm_terminal::StreamControl> = Arc::new(Idle(Mutex::new(Some(w))));
        let writer = wire.clone();
        let spec = StreamSpec {
            connecting: None,
            connect: Box::new(move || {
                Ok(myxterm_terminal::Stream {
                    reader: Box::new(r),
                    writer: Box::new(writer),
                    control,
                    banner: None,
                })
            }),
        };
        let (host, cx) = cx.add_window_view(|window, cx| {
            let term = TerminalView::open_stream_seeded(
                spec,
                Identity::Telnet {
                    host: "127.0.0.1".into(),
                    port: 23,
                },
                output,
                cx,
            )
            .expect("view");
            window.focus(&term.focus_handle(cx), cx);
            Host { term }
        });
        cx.simulate_resize(gpui::size(px(800.0), px(600.0)));
        cx.run_until_parked();
        let term = host.read_with(cx, |h, _| h.term.clone());
        (term, wire, cx)
    }

    /// The session's reader and writer are real threads: give them time.
    fn settle(cx: &mut VisualTestContext) {
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(10));
            cx.run_until_parked();
        }
    }

    fn position(term: &Entity<TerminalView>, cx: &mut VisualTestContext) -> (usize, usize) {
        term.read_with(cx, |t, _| t.session.scroll_position())
    }

    fn lines(n: usize) -> Vec<u8> {
        (1..=n)
            .map(|i| format!("{i}\r\n"))
            .collect::<String>()
            .into_bytes()
    }

    /// Shift+PgUp / Shift+PgDn page the view on the primary screen and send nothing to the remote; typing still
    /// returns the view to the bottom.
    #[gpui::test]
    fn shift_page_up_scrolls_the_primary_screen(cx: &mut TestAppContext) {
        let (term, wire, cx) = pane(cx, &lines(500));
        let rows = term.read_with(cx, |t, _| usize::from(t.session.size().rows));
        let (offset, history) = position(&term, cx);
        assert_eq!(offset, 0);
        assert!(history > rows, "history {history}");
        cx.simulate_keystrokes("shift-pageup");
        settle(cx);
        assert_eq!(position(&term, cx).0, rows, "one page back");
        cx.simulate_keystrokes("shift-pageup");
        settle(cx);
        assert_eq!(position(&term, cx).0, 2 * rows);
        cx.simulate_keystrokes("shift-pagedown");
        settle(cx);
        assert_eq!(position(&term, cx).0, rows);
        assert!(wire.0.lock().expect("wire").is_empty(), "nothing sent");
        // The bar shows while scrolled back.
        let shown = term.read_with(cx, |t, _| {
            let (o, h) = t.session.scroll_position();
            scrollbar_shown(t.session.alt_screen(), h, o, &t.sb)
        });
        assert!(shown);
        // Typing returns to the live bottom, as before.
        cx.simulate_keystrokes("enter");
        settle(cx);
        assert_eq!(position(&term, cx).0, 0, "input goes back to the bottom");
        assert_eq!(
            String::from_utf8_lossy(&wire.0.lock().expect("wire")),
            "\r",
            "only the Enter"
        );
    }

    /// The alternate screen (vim, less, htop): Shift+PgUp reaches the program unchanged (xterm's ESC [5;2~), the
    /// view stays put and no scrollbar is drawn.
    #[gpui::test]
    fn shift_page_up_passes_through_on_the_alt_screen(cx: &mut TestAppContext) {
        let mut out = lines(500);
        out.extend_from_slice(b"\x1b[?1049h");
        let (term, wire, cx) = pane(cx, &out);
        assert!(term.read_with(cx, |t, _| t.session.alt_screen()));
        cx.simulate_keystrokes("shift-pageup");
        settle(cx);
        assert_eq!(position(&term, cx).0, 0, "the view stays");
        assert_eq!(
            String::from_utf8_lossy(&wire.0.lock().expect("wire")),
            "\x1b[5;2~",
            "the program gets the key"
        );
        let shown = term.read_with(cx, |t, _| {
            let (o, h) = t.session.scroll_position();
            scrollbar_shown(t.session.alt_screen(), h, o, &t.sb)
        });
        assert!(!shown, "no scrollbar over vim or htop");
    }

    /// QA W-S-1: a fresh Windows tab (ConPTY's start-up frame: ED 2 on a blank screen, then the prompt) showed a
    /// full-height thumb at the right edge. No history, no scrollbar, also after the pane resizes.
    #[gpui::test]
    fn a_fresh_tab_has_no_scrollbar(cx: &mut TestAppContext) {
        let start =
            b"\x1b[?9001h\x1b[?1004h\x1b[?25l\x1b[2J\x1b[m\x1b[HPS C:\\Users\\qa> \x1b[?25h";
        let (term, _wire, cx) = pane(cx, start);
        let b = term.read_with(cx, |t, _| t.bounds.expect("laid out"));
        cx.simulate_mouse_move(
            point(b.right() - px(4.0), b.center().y),
            None,
            Modifiers::none(),
        );
        settle(cx);
        let shown = |term: &Entity<TerminalView>, cx: &mut VisualTestContext| {
            term.read_with(cx, |t, _| {
                let (o, h) = t.session.scroll_position();
                (h, scrollbar_shown(t.session.alt_screen(), h, o, &t.sb))
            })
        };
        assert_eq!(shown(&term, cx), (0, false), "pointer at the edge");
        cx.simulate_resize(gpui::size(px(640.0), px(300.0)));
        settle(cx);
        assert_eq!(shown(&term, cx), (0, false), "after a shrink");
    }

    /// QA (build 6704788): press on the thumb, move in steps, release. Every step up scrolls back, every step down
    /// forward, the thumb follows the pointer, and the release ends the drag (a later move scrolls nothing).
    #[gpui::test]
    fn dragging_the_thumb_in_steps_scrolls_both_ways(cx: &mut TestAppContext) {
        let (term, _wire, cx) = pane(cx, &lines(500));
        let (b, rows) = term.read_with(cx, |t, _| {
            (t.bounds.expect("laid out"), t.session.size().rows)
        });
        let x = b.right() - px(4.0);
        cx.simulate_mouse_move(point(x, b.center().y), None, Modifiers::none());
        settle(cx);
        let (offset, history) = position(&term, cx);
        assert_eq!(offset, 0);
        let (top, track) = term.read_with(cx, |t, _| t.sb_track().expect("track"));
        let (t_top, h) = thumb_geometry(history, rows, offset, track, SB_MIN_THUMB).expect("thumb");
        let mut y = top + t_top + h / 2.0;
        cx.simulate_mouse_down(point(x, px(y)), MouseButton::Left, Modifiers::none());
        assert!(
            term.read_with(cx, |t, _| t.sb.drag.is_some()),
            "the press grabs the thumb"
        );
        let mut last = 0;
        for step in 0..5 {
            y -= 20.0;
            cx.simulate_mouse_move(point(x, px(y)), MouseButton::Left, Modifiers::none());
            let now = position(&term, cx).0;
            assert!(now > last, "step {step} up: {last} -> {now}");
            last = now;
        }
        for step in 0..3 {
            y += 20.0;
            cx.simulate_mouse_move(point(x, px(y)), MouseButton::Left, Modifiers::none());
            let now = position(&term, cx).0;
            assert!(now < last, "step {step} down: {last} -> {now}");
            last = now;
        }
        cx.simulate_mouse_up(point(x, px(y)), MouseButton::Left, Modifiers::none());
        assert!(term.read_with(cx, |t, _| t.sb.drag.is_none()), "released");
        cx.simulate_mouse_move(point(x, px(y - 100.0)), None, Modifiers::none());
        assert_eq!(position(&term, cx).0, last, "no drag after the release");
    }

    /// QA (build 6704788): a held drag where the pointer moves are reported without the button (macOS posts
    /// `mouseMoved`, not `mouseDragged`, for input injected that way; remote-input paths can do the same). The thumb
    /// must still follow until the button is released; the release still ends it.
    #[gpui::test]
    fn the_thumb_follows_moves_that_do_not_report_the_button(cx: &mut TestAppContext) {
        let (term, _wire, cx) = pane(cx, &lines(500));
        let (b, rows) = term.read_with(cx, |t, _| {
            (t.bounds.expect("laid out"), t.session.size().rows)
        });
        let x = b.right() - px(4.0);
        cx.simulate_mouse_move(point(x, b.center().y), None, Modifiers::none());
        let (offset, history) = position(&term, cx);
        let (top, track) = term.read_with(cx, |t, _| t.sb_track().expect("track"));
        let (t_top, h) = thumb_geometry(history, rows, offset, track, SB_MIN_THUMB).expect("thumb");
        let mut y = top + t_top + h / 2.0;
        cx.simulate_mouse_down(point(x, px(y)), MouseButton::Left, Modifiers::none());
        let mut last = 0;
        for step in 0..4 {
            y -= 25.0;
            cx.simulate_mouse_move(point(x, px(y)), None, Modifiers::none());
            let now = position(&term, cx).0;
            assert!(now > last, "step {step} up: {last} -> {now}");
            last = now;
        }
        y += 25.0;
        cx.simulate_mouse_move(point(x, px(y)), None, Modifiers::none());
        let now = position(&term, cx).0;
        assert!(now < last, "down: {last} -> {now}");
        last = now;
        cx.simulate_mouse_up(point(x, px(y)), MouseButton::Left, Modifiers::none());
        assert!(term.read_with(cx, |t, _| t.sb.drag.is_none()), "released");
        cx.simulate_mouse_move(point(x, px(y - 100.0)), None, Modifiers::none());
        assert_eq!(position(&term, cx).0, last, "no drag after the release");
    }

    /// Dragging the thumb to the top of the track shows the oldest line; a click on the track pages toward it; the
    /// grid keeps its columns and rows while the bar shows and widens.
    #[gpui::test]
    fn the_thumb_drags_and_the_track_pages(cx: &mut TestAppContext) {
        let (term, _wire, cx) = pane(cx, &lines(500));
        let (b, grid, rows) = term.read_with(cx, |t, _| {
            let s = t.session.size();
            (t.bounds.expect("laid out"), (s.cols, s.rows), s.rows)
        });
        let x = b.right() - px(4.0);
        // Pointer near the edge: the bar shows (and nothing about the grid changes).
        cx.simulate_mouse_move(point(x, b.center().y), None, Modifiers::none());
        settle(cx);
        assert!(term.read_with(cx, |t, _| t.sb.hover));
        // A click on the track above the thumb (live: the thumb is at the bottom) pages back.
        cx.simulate_click(point(x, b.top() + px(10.0)), Modifiers::none());
        settle(cx);
        assert_eq!(position(&term, cx).0, usize::from(rows));
        // Drag the thumb to the very top: the oldest line.
        let (offset, history) = position(&term, cx);
        let (top, track) = term.read_with(cx, |t, _| t.sb_track().expect("track"));
        let (t_top, h) = thumb_geometry(history, rows, offset, track, SB_MIN_THUMB).expect("thumb");
        let grab = point(x, px(top + t_top + h / 2.0));
        cx.simulate_mouse_down(grab, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(
            point(x, b.top() - px(200.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.simulate_mouse_up(
            point(x, b.top() - px(200.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        settle(cx);
        assert_eq!(position(&term, cx).0, history, "dragged to the top");
        assert!(term.read_with(cx, |t, _| t.sb.drag.is_none()), "released");
        assert!(
            term.read_with(cx, |t, _| t.session.selection_text().is_none()),
            "the bar's press starts no selection"
        );
        // Back to the bottom by dragging down past the track.
        let (offset, history) = position(&term, cx);
        let (t_top, h) = thumb_geometry(history, rows, offset, track, SB_MIN_THUMB).expect("thumb");
        cx.simulate_mouse_down(
            point(x, px(top + t_top + h / 2.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.simulate_mouse_move(
            point(x, b.bottom() + px(200.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.simulate_mouse_up(
            point(x, b.bottom() + px(200.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        settle(cx);
        assert_eq!(position(&term, cx).0, 0);
        let after = term.read_with(cx, |t, _| {
            let s = t.session.size();
            (s.cols, s.rows)
        });
        assert_eq!(after, grid, "the overlay never resizes the terminal");
    }
}
