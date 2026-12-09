//! Files panel (SFTP) for one SSH tab, bound to that tab's host and identity (UI_SPEC §3.5, §5): the binding header
//! always names the host it is bound to, it never follows a nested `ssh` silently, and it shares the terminal's sign-in
//! (no second prompt). Visual language: DES-004 §3.3 (binding header, breadcrumbs, toolbar, columns, 24 px rows).
//!
//! The connection, its transfer queue and its conflict questions live in [`FileConn`] (shared with a Commander tab
//! on the same SSH tab, FTP_COMMANDER_R1 M2); the list is the shared [`FileList`] (M3).
//!
//! Performance: the list is virtualized (`uniform_list`); sorting and filtering run only when a listing, the sort or the
//! hidden-files toggle changes; nothing animates or polls, so an idle panel costs nothing. All SFTP work runs on the
//! engine's own thread (`myxterm-files`); the UI thread only receives events. Focus moves only on a user action.

use crate::assets::icon;
use crate::connect::SshTarget;
use crate::file_conn::{ConflictCard, Conn, ConnEvent, FileConn, Outcome, TransferModel};
use crate::file_list::{
    Columns, FileList, ListHost, MONO_CHAR_PX, Side, UI_CHAR_PX, crumbs, display_name, fit_crumbs,
    human_size, middle_ellipsis, modified_label, now_secs, path_ellipsis, perms_label, tail_cols,
};
use crate::theme::{self, c, color, size};
use crate::workspace::{keycap, plate};
use gpui::{
    AnyView, App, ClipboardItem, Context, Entity, ExternalPaths, FocusHandle, FontWeight,
    KeyDownEvent, Modifiers, MouseButton, MouseDownEvent, PathPromptOptions, SharedString,
    Subscription, Window, canvas, div, prelude::*, px, relative,
};
use myxterm_files::{ConflictChoice, Mode, Op, join_remote, parent_remote};
use myxterm_terminal::{WorkingDir, same_host};
use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use unicode_width::UnicodeWidthStr;

const HEADER_H: f32 = 36.0;
const BAR_H: f32 = 28.0;
const FOOTER_H: f32 = 24.0;
/// The dock's default width until the first layout measures it.
const DEFAULT_W: f32 = 340.0;

/// Files-list shortcuts per platform (macOS ⌘; Windows/Linux Ctrl, and Alt+arrows for folder moves like Explorer).
/// Matched against [`combo`]; the lead switches these to `platform::key` at merge.
pub(crate) mod keys {
    const MAC: bool = cfg!(target_os = "macos");
    pub const PARENT: &str = if MAC { "cmd-up" } else { "alt-up" };
    pub const OPEN: &str = if MAC { "cmd-down" } else { "alt-down" };
    pub const REFRESH: &str = if MAC { "cmd-r" } else { "ctrl-r" };
    pub const EDIT_PATH: &str = if MAC { "cmd-l" } else { "ctrl-l" };
    pub const NEW_FOLDER: &str = if MAC { "cmd-shift-n" } else { "ctrl-shift-n" };
    pub const TOGGLE_HIDDEN: &str = if MAC { "cmd-shift-." } else { "ctrl-shift-." };
    pub const PERMISSIONS: &str = if MAC { "cmd-i" } else { "ctrl-i" };
    pub const DELETE: &str = if MAC { "cmd-backspace" } else { "delete" };
    pub const SELECT_ALL: &str = if MAC { "cmd-a" } else { "ctrl-a" };
    /// Clipboard keys inside a text field (BUG-057). Off macOS also the app's Ctrl+Shift chords and the
    /// Ctrl/Shift+Insert, Shift+Delete conventions.
    pub const FIELD_COPY: &[&str] = if MAC {
        &["cmd-c"]
    } else {
        &["ctrl-c", "ctrl-shift-c", "ctrl-insert"]
    };
    pub const FIELD_CUT: &[&str] = if MAC {
        &["cmd-x"]
    } else {
        &["ctrl-x", "shift-delete"]
    };
    pub const FIELD_PASTE: &[&str] = if MAC {
        &["cmd-v"]
    } else {
        &["ctrl-v", "ctrl-shift-v", "shift-insert"]
    };
    pub const REFRESH_CAPS: &[&str] = if MAC { &["⌘", "R"] } else { &["Ctrl", "R"] };
    pub const PARENT_CAPS: &[&str] = if MAC {
        &["⌘", "↑"]
    } else {
        &["Alt", "↑"]
    };
    pub const EDIT_PATH_CAPS: &[&str] = if MAC { &["⌘", "L"] } else { &["Ctrl", "L"] };
    pub const NEW_FOLDER_CAPS: &[&str] = if MAC {
        &["⇧", "⌘", "N"]
    } else {
        &["Ctrl", "Shift", "N"]
    };
    pub const TOGGLE_HIDDEN_CAPS: &[&str] = if MAC {
        &["⇧", "⌘", "."]
    } else {
        &["Ctrl", "Shift", "."]
    };
    /// Word-wise caret moves and deletes in text fields: ⌥ on macOS, Ctrl elsewhere.
    pub fn word(m: &gpui::Modifiers) -> bool {
        if MAC { m.alt } else { m.control }
    }
    /// Line-wise (to start / end) caret moves and deletes: ⌘ on macOS only.
    pub fn line(m: &gpui::Modifiers) -> bool {
        MAC && m.platform
    }
}

/// A keystroke as `ctrl-alt-shift-cmd-key` (only the modifiers that are down), for matching [`keys`].
pub(crate) fn combo(k: &gpui::Keystroke) -> String {
    let m = &k.modifiers;
    // ⇧. arrives as ">" on some layouts: fold it back so one binding string matches.
    let (key, shift) = match k.key.as_str() {
        ">" => (".", true),
        other => (other, m.shift),
    };
    let mut s = String::with_capacity(24);
    for (on, name) in [
        (m.control, "ctrl-"),
        (m.alt, "alt-"),
        (m.platform, "cmd-"),
        (shift, "shift-"),
    ] {
        if on {
            s.push_str(name);
        }
    }
    // Canonical order used by the constants: cmd/ctrl/alt first, then shift.
    s.push_str(key);
    s
}

/// What the in-flight listing request was for, so its answer is handled right.
#[derive(Debug, Clone, PartialEq)]
enum Pending {
    Browse,
    /// Same folder again: keep the selection.
    Refresh,
    /// A symlink was opened: a folder is entered, a file is downloaded.
    OpenLink,
}

/// The editing state of a [`Field`]: text, caret, and "everything selected" (Select All), the only selection it has.
/// Kept apart from the focus handle so the keys can be tested without a window.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct LineEdit {
    pub(crate) text: String,
    pub(crate) caret: usize,
    /// The whole text is selected (Select All): typing or pasting replaces it, Backspace/Delete clear it, Copy and Cut
    /// take it, a caret move ends it.
    all: bool,
}

/// A minimal single-line text field (path bar, new-folder name, rename): caret, editing keys, Select All, clipboard.
/// Every key it uses stops at the field, so the list or panel around it never acts on it (BUG-057).
pub(crate) struct Field {
    pub(crate) edit: LineEdit,
    pub(crate) focus: FocusHandle,
}

impl std::ops::Deref for Field {
    type Target = LineEdit;
    fn deref(&self) -> &LineEdit {
        &self.edit
    }
}

impl std::ops::DerefMut for Field {
    fn deref_mut(&mut self) -> &mut LineEdit {
        &mut self.edit
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum FieldKey {
    Edited,
    Submit,
    Cancel,
    Ignored,
}

/// A clipboard key in a field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Clip {
    Copy,
    Cut,
    Paste,
}

/// The clipboard command of a keystroke in a field ([`combo`] form), if any.
pub(crate) fn clip_for(combo: &str) -> Option<Clip> {
    if keys::FIELD_COPY.contains(&combo) {
        Some(Clip::Copy)
    } else if keys::FIELD_CUT.contains(&combo) {
        Some(Clip::Cut)
    } else if keys::FIELD_PASTE.contains(&combo) {
        Some(Clip::Paste)
    } else {
        None
    }
}

impl LineEdit {
    pub(crate) fn new(text: String) -> LineEdit {
        let caret = text.len();
        LineEdit {
            text,
            caret,
            all: false,
        }
    }

    /// Replaces the text (caret at the end, nothing selected).
    pub(crate) fn set_text(&mut self, text: String) {
        *self = LineEdit::new(text);
    }

    /// Everything is selected (and there is something to select).
    pub(crate) fn all_selected(&self) -> bool {
        self.all && !self.text.is_empty()
    }

    fn prev(&self) -> usize {
        self.text[..self.caret]
            .chars()
            .next_back()
            .map_or(0, |ch| self.caret - ch.len_utf8())
    }

    fn next(&self) -> usize {
        self.text[self.caret..]
            .chars()
            .next()
            .map_or(self.text.len(), |ch| self.caret + ch.len_utf8())
    }

    /// Start of the previous word (path separators, spaces and punctuation end a word).
    fn prev_word(&self) -> usize {
        let sep = |ch: char| !ch.is_alphanumeric();
        let before = &self.text[..self.caret];
        let trimmed = before.trim_end_matches(sep);
        trimmed
            .char_indices()
            .rev()
            .find(|&(_, ch)| sep(ch))
            .map_or(0, |(i, ch)| i + ch.len_utf8())
    }

    /// End of the next word.
    fn next_word(&self) -> usize {
        let sep = |ch: char| !ch.is_alphanumeric();
        let after = &self.text[self.caret..];
        let skipped = after.len() - after.trim_start_matches(sep).len();
        after[skipped..]
            .char_indices()
            .find(|&(_, ch)| sep(ch))
            .map_or(self.text.len(), |(i, _)| self.caret + skipped + i)
    }

    /// Drops a selected text (Select All) before an edit replaces it. True if something was selected.
    fn take_all(&mut self) -> bool {
        let had = self.all_selected();
        if had {
            self.text.clear();
            self.caret = 0;
        }
        self.all = false;
        had
    }

    /// Inserts at the caret, replacing everything if it is selected. Control characters are dropped.
    pub(crate) fn insert(&mut self, s: &str) {
        self.take_all();
        let clean: String = s.chars().filter(|ch| !ch.is_control()).collect();
        self.text.insert_str(self.caret, &clean);
        self.caret += clean.len();
    }

    /// Copy (`cut` false) or Cut: the selected text, if any. A field without a selection copies nothing.
    pub(crate) fn take_selection(&mut self, cut: bool) -> Option<String> {
        if !self.all_selected() {
            return None;
        }
        let text = self.text.clone();
        if cut {
            self.take_all();
        }
        Some(text)
    }

    /// One keystroke (clipboard keys excluded: [`Field::edit_key`] handles those with the clipboard).
    pub(crate) fn key(&mut self, k: &gpui::Keystroke) -> FieldKey {
        let m = &k.modifiers;
        if combo(k) == keys::SELECT_ALL {
            self.all = true;
            self.caret = self.text.len();
            return FieldKey::Edited;
        }
        let selected = self.all_selected();
        match k.key.as_str() {
            "enter" => return FieldKey::Submit,
            "escape" => return FieldKey::Cancel,
            // A caret move ends the selection at its start or end, like every text field.
            "left" | "home" | "up" if selected => self.caret = 0,
            "right" | "end" | "down" if selected => self.caret = self.text.len(),
            "backspace" | "delete" if selected => {
                self.take_all();
            }
            "left" if keys::line(m) => self.caret = 0,
            "right" if keys::line(m) => self.caret = self.text.len(),
            "left" if keys::word(m) => self.caret = self.prev_word(),
            "right" if keys::word(m) => self.caret = self.next_word(),
            "left" => self.caret = self.prev(),
            "right" => self.caret = self.next(),
            "home" | "up" => self.caret = 0,
            "end" | "down" => self.caret = self.text.len(),
            "backspace" if keys::line(m) => {
                self.text.replace_range(..self.caret, "");
                self.caret = 0;
            }
            "backspace" if keys::word(m) => {
                let p = self.prev_word();
                self.text.replace_range(p..self.caret, "");
                self.caret = p;
            }
            "backspace" => {
                let p = self.prev();
                self.text.replace_range(p..self.caret, "");
                self.caret = p;
            }
            "delete" => {
                let n = self.next();
                self.text.replace_range(self.caret..n, "");
            }
            _ if !m.platform && !m.control => match k.key_char.as_deref() {
                Some(ch) if !ch.chars().any(char::is_control) => self.insert(ch),
                _ => return FieldKey::Ignored,
            },
            _ => return FieldKey::Ignored,
        }
        self.all = false;
        FieldKey::Edited
    }

    /// The text with a caret glyph, windowed so the caret stays visible within `cols` columns. With everything
    /// selected there is no caret: the caller draws the text highlighted ([`LineEdit::all_selected`]).
    pub(crate) fn display(&self, focused: bool, cols: usize) -> String {
        if focused && self.all_selected() {
            let cols = cols.max(4);
            return if self.text.width() < cols {
                self.text.clone()
            } else {
                format!("…{}", tail_cols(&self.text, cols - 2))
            };
        }
        caret_display(&self.text, self.caret, focused, cols)
    }
}

impl Field {
    pub(crate) fn new(text: String, focus: FocusHandle) -> Field {
        Field {
            edit: LineEdit::new(text),
            focus,
        }
    }

    /// Editing keys without the clipboard (see [`Field::edit_key`]).
    pub(crate) fn key(&mut self, ev: &KeyDownEvent) -> FieldKey {
        self.edit.key(&ev.keystroke)
    }

    /// Every editing key of the field, clipboard included: Copy/Cut/Paste here, the rest through [`LineEdit::key`].
    /// Callers stop the event unless this returns [`FieldKey::Ignored`], so the panel never sees these keys.
    pub(crate) fn edit_key(&mut self, ev: &KeyDownEvent, cx: &mut App) -> FieldKey {
        match clip_for(&combo(&ev.keystroke)) {
            Some(Clip::Paste) => {
                if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
                    self.insert(text.lines().next().unwrap_or_default());
                }
                FieldKey::Edited
            }
            Some(op) => {
                if let Some(text) = self.take_selection(op == Clip::Cut) {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                FieldKey::Edited
            }
            None => self.key(ev),
        }
    }

    /// The field's text element: highlighted while everything is selected.
    pub(crate) fn text_element(&self, focused: bool, cols: usize) -> gpui::AnyElement {
        let text = self.display(focused, cols);
        if focused && self.all_selected() {
            div().bg(c(color::SELECTED)).child(text).into_any_element()
        } else {
            text.into_any_element()
        }
    }
}

/// `text` with a caret glyph at byte `caret`; when the text before the caret doesn't fit in `cols`, its tail is shown
/// after an ellipsis so the caret stays visible.
fn caret_display(text: &str, caret: usize, focused: bool, cols: usize) -> String {
    if !focused {
        return text.to_string();
    }
    let (before, after) = text.split_at(caret.min(text.len()));
    let cols = cols.max(4);
    if before.width() + 1 < cols {
        return format!("{before}▏{after}");
    }
    format!("…{}▏", tail_cols(before, cols - 2))
}

pub struct FilesPanel {
    /// The connection this panel shows (shared with a Commander on the same tab).
    fc: Entity<FileConn>,
    /// Mirrors of the connection's state, refreshed on [`ConnEvent::State`].
    conn: Conn,
    ever_ready: bool,
    home: String,
    label: String,
    environment: Option<String>,
    list: FileList,
    generation: u64,
    loading: bool,
    pending: Pending,
    requested: String,
    /// A failed listing: (path, message). The previous listing stays in the list.
    error: Option<(String, String)>,
    /// A non-blocking message (a failed new folder, "this is a file"), dismissable.
    notice: Option<String>,
    reselect: Option<String>,
    list_focus: FocusHandle,
    path_field: Option<Field>,
    new_folder: Option<Field>,
    /// SCP mode (SFTP-002): the typed path on the device (a file to download, or the folder to upload into).
    scp_field: Option<Field>,
    /// Names of the bound host: the session's host and what `hostname` prints there (OSC 7 matching, SFTP-003).
    bound_hosts: Vec<String>,
    /// The host as the session names it (alias, name or IP).
    target_host: String,
    /// Follow the terminal's folder (OSC 7) while the terminal is on the bound host. Off by default.
    follow: bool,
    /// The pane's last OSC 7 report.
    term_cwd: Option<WorkingDir>,
    /// Inline rename (F2): the entry being renamed and the field.
    rename: Option<(String, Field)>,
    /// Delete confirmation for the selected entry.
    confirm_delete: Option<DeleteConfirm>,
    /// Permissions dialog for the selected entry.
    chmod: Option<Chmod>,
    /// chmod waiting for confirmation (old → new mode).
    confirm_chmod: Option<ChmodConfirm>,
    /// Request generation of the pending delete count (separate from listing generations: minor 13).
    count_gen: u64,
    /// Keyboard state of the card that owns the keyboard (conflict, delete, chmod).
    nav: CardNav,
    width: Rc<Cell<f32>>,
    _subs: Vec<Subscription>,
}

/// "Delete … ?" for one entry. Folders are deleted only after the count is known and the button names it.
#[derive(Debug, Clone, PartialEq)]
struct DeleteConfirm {
    name: String,
    is_dir: bool,
    generation: u64,
    /// `None` while counting; `(items, truncated)` once known.
    count: Option<(u64, bool)>,
}

/// "Change permissions of … from 644 to 755?" (design review R1 B3: chmod is confirmed like delete).
#[derive(Debug, Clone, PartialEq)]
struct ChmodConfirm {
    name: String,
    old: u32,
    new: u32,
}

/// A button on a confirmation or conflict card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CardAction {
    Skip,
    Rename,
    NewerOnly,
    Overwrite,
    Delete,
    ChmodApply,
    Cancel,
    /// Commander: copy / move to the other panel (FTP_COMMANDER_R1 Q4).
    Copy,
    Move,
    /// Commander, local panel: move to the OS trash; `Delete` there is permanent (no trash on that volume).
    Trash,
}

impl CardAction {
    /// Replaces or removes something: on PROD it needs a second, deliberate press. Copy is listed too, because a
    /// copy onto PROD writes there (the Commander decides per card whether PROD is involved).
    pub(crate) fn destructive(self) -> bool {
        matches!(
            self,
            CardAction::Overwrite
                | CardAction::Delete
                | CardAction::ChmodApply
                | CardAction::Copy
                | CardAction::Move
                | CardAction::Trash
        )
    }
}

/// Which card currently owns the keyboard (one at a time: a pending delete or chmod first, then the oldest conflict).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CardId {
    Conflict(u64),
    Delete(u64),
    Chmod,
}

/// The card's buttons in Tab order; the first is the safe one (Escape presses it too).
fn card_actions(id: CardId) -> &'static [CardAction] {
    match id {
        CardId::Conflict(_) => CONFLICT_ACTIONS,
        CardId::Delete(_) => &[CardAction::Cancel, CardAction::Delete],
        CardId::Chmod => &[CardAction::Cancel, CardAction::ChmodApply],
    }
}

/// Esc pressed in the Files list: the card on screen (if any) gets its safe first button: Skip, Cancel (S8.05).
fn list_escape(top: Option<CardId>) -> Option<CardAction> {
    top.map(|id| card_actions(id)[0])
}

/// A conflict card's buttons in Tab order (the dock and the Commander show the same card).
pub(crate) const CONFLICT_ACTIONS: &[CardAction] = &[
    CardAction::Skip,
    CardAction::Rename,
    CardAction::NewerOnly,
    CardAction::Overwrite,
];

/// The answer a conflict card button gives.
pub(crate) fn conflict_choice(a: CardAction) -> ConflictChoice {
    match a {
        CardAction::Rename => ConflictChoice::Rename,
        CardAction::NewerOnly => ConflictChoice::NewerOnly,
        CardAction::Overwrite => ConflictChoice::Overwrite,
        _ => ConflictChoice::Skip,
    }
}

/// The safe default is selected so Enter never destroys anything; on PROD nothing is selected (no Enter default).
pub(crate) fn default_selection(prod: bool) -> Option<usize> {
    (!prod).then_some(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NavKey {
    Move(isize),
    Press,
    Cancel,
    ToggleAll,
    Ignored,
}

/// Keys on a focused card: Tab / Shift-Tab / arrows move between buttons, Enter or Space press the selected one,
/// Escape takes the safe way out, A toggles "apply to all".
pub(crate) fn nav_key(key: &str, shift: bool) -> NavKey {
    match key {
        "tab" if shift => NavKey::Move(-1),
        "tab" | "right" | "down" => NavKey::Move(1),
        "left" | "up" => NavKey::Move(-1),
        "enter" | "space" => NavKey::Press,
        "escape" => NavKey::Cancel,
        "a" => NavKey::ToggleAll,
        _ => NavKey::Ignored,
    }
}

/// The key hint under a card. The keys work only while the keyboard is on the card or the Files list (a card never
/// takes it from the terminal), so otherwise the hint says how to get them (S8.05).
pub(crate) fn card_hint_text(prod: bool, keys_here: bool) -> &'static str {
    match (keys_here, prod) {
        (false, _) => "点击提示卡片或文件列表后可使用键盘操作；按 Esc 取消。",
        (true, true) => {
            "按 Tab 选择，按 Enter 或空格执行；生产环境中的破坏性操作需要再次确认。按 Esc 取消。"
        }
        (true, false) => "按 Tab 或方向键选择，按 Enter 或空格执行，按 Esc 取消。",
    }
}

/// Moves a selection over `n` buttons, wrapping; from "nothing selected" forward lands on the first, back on the last.
pub(crate) fn move_selection(selected: Option<usize>, delta: isize, n: usize) -> Option<usize> {
    if n == 0 {
        return None;
    }
    let n = n as isize;
    let next = match selected {
        Some(i) => (i as isize + delta).rem_euclid(n),
        None if delta > 0 => 0,
        None => n - 1,
    };
    Some(next as usize)
}

/// What pressing `action` does: on PROD a destructive button arms first and acts on the second press (B3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PressOutcome {
    Arm,
    Execute,
}

pub(crate) fn press_outcome(
    action: CardAction,
    prod: bool,
    armed: Option<CardAction>,
) -> PressOutcome {
    if action.destructive() && prod && armed != Some(action) {
        PressOutcome::Arm
    } else {
        PressOutcome::Execute
    }
}

/// Keyboard state of the card that owns the keyboard.
struct CardNav {
    id: Option<CardId>,
    selected: Option<usize>,
    armed: Option<CardAction>,
    focus: FocusHandle,
    /// Move focus into the card at the next render, but only if the panel already has it (never steal focus).
    want_focus: bool,
    /// At the last render the keyboard was on the card or the Files list, so Esc / Enter reach the card (its key
    /// hint says so only then; otherwise it says to click the card).
    keys_here: bool,
}

/// The permissions dialog: the bits as checkboxes plus an octal field, kept in sync.
struct Chmod {
    name: String,
    /// The mode when the dialog opened (shown as "old → new" in the confirmation).
    old: u32,
    mode: u32,
    field: Field,
}

/// What the Files panel asks the workspace to do.
pub enum FilesEvent {
    /// Open a new pane on the bound host in this folder (SFTP-105). The path is data: it is quoted, never interpreted.
    OpenTerminalHere(String),
    /// [`FilesPanel::sftp`] changed (the dock follows it: files_auto).
    SftpChanged,
    /// "Open in Commander" was pressed in the dock header.
    OpenCommander,
}

impl gpui::EventEmitter<FilesEvent> for FilesPanel {}

/// Whether the terminal's reported folder can be used by this panel.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TermFolder<'a> {
    Unknown,
    /// On the bound host.
    Here(&'a str),
    /// The shell says it's on another host (nested ssh, su to a container …): never followed.
    Elsewhere(&'a str),
}

/// What OSC 7 reports are matched against once the server said its own name: that name, plus the address the user
/// connected to if it is an IP literal (a typed alias is dropped: it may be a short name a nested host also has).
fn bound_after_hostname(target_host: &str, hostname: String) -> Vec<String> {
    let mut v = vec![hostname];
    if target_host.parse::<std::net::IpAddr>().is_ok() && !v.contains(&target_host.to_string()) {
        v.push(target_host.to_string());
    }
    v
}

fn term_folder<'a>(cwd: Option<&'a WorkingDir>, bound: &[String]) -> TermFolder<'a> {
    let Some(wd) = cwd else {
        return TermFolder::Unknown;
    };
    let bound: Vec<&str> = bound.iter().map(String::as_str).collect();
    if same_host(&wd.host, &bound) {
        TermFolder::Here(&wd.path)
    } else {
        TermFolder::Elsewhere(&wd.host)
    }
}

/// `0o755` → `"755"`; a typed octal string → mode bits (at most 4 digits, `0o7777`).
fn parse_octal(s: &str) -> Option<u32> {
    let s = s.trim();
    if s.is_empty() || s.len() > 4 {
        return None;
    }
    u32::from_str_radix(s, 8).ok().filter(|m| *m <= 0o7777)
}

impl ListHost for FilesPanel {
    fn file_list(&self, _: Side) -> &FileList {
        &self.list
    }

    fn file_list_mut(&mut self, _: Side) -> &mut FileList {
        &mut self.list
    }

    fn row_pressed(
        &mut self,
        _: Side,
        vi: usize,
        click_count: usize,
        _: Modifiers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.list_focus, cx);
        self.path_field = None;
        self.list.selected = Some(vi);
        if click_count >= 2 {
            self.open(vi, cx);
        }
        cx.notify();
    }

    fn external_drop(
        &mut self,
        _: Side,
        dir_name: String,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if let Some(dir) = join_remote(&self.list.path, &dir_name) {
            self.upload_paths(paths, dir, cx);
            cx.notify();
        }
    }

    fn accepts_external(&self, _: Side) -> bool {
        self.conn == Conn::Ready
    }
}

impl FilesPanel {
    /// A panel showing `fc`, the connection of the SSH pane `target` (created by the workspace and shared with any
    /// Commander on the same tab).
    pub fn new(fc: Entity<FileConn>, target: &SshTarget, cx: &mut Context<Self>) -> FilesPanel {
        let subs = vec![
            cx.subscribe(&fc, |p: &mut FilesPanel, _, ev: &ConnEvent, cx| {
                p.on_conn(ev, cx)
            }),
            cx.observe(&fc, |_, _, cx| cx.notify()),
        ];
        let (label, remote_host) = {
            let f = fc.read(cx);
            (f.label.clone(), f.remote_host.clone())
        };
        let mut panel = FilesPanel {
            fc,
            conn: Conn::Starting,
            ever_ready: false,
            home: String::new(),
            label,
            environment: None,
            list: FileList::new(),
            generation: 0,
            loading: false,
            pending: Pending::Browse,
            requested: String::new(),
            error: None,
            notice: None,
            reselect: None,
            list_focus: cx.focus_handle(),
            path_field: None,
            new_folder: None,
            scp_field: None,
            bound_hosts: vec![target.host.clone()],
            target_host: target.host.clone(),
            follow: false,
            term_cwd: None,
            rename: None,
            confirm_delete: None,
            chmod: None,
            confirm_chmod: None,
            count_gen: 0,
            nav: CardNav {
                id: None,
                selected: None,
                armed: None,
                focus: cx.focus_handle(),
                want_focus: false,
                keys_here: false,
            },
            width: Rc::new(Cell::new(DEFAULT_W)),
            _subs: subs,
        };
        if let Some(name) = remote_host {
            panel.bound_hosts = bound_after_hostname(&panel.target_host, name);
        }
        panel.sync_state(cx);
        panel
    }

    /// Re-reads the connection's state; a connection that just became ready lists its start folder.
    fn sync_state(&mut self, cx: &mut Context<Self>) {
        let before = self.sftp();
        let (conn, home, ever_ready, environment) = {
            let f = self.fc.read(cx);
            (
                f.conn.clone(),
                f.home.clone(),
                f.ever_ready,
                f.environment.clone(),
            )
        };
        let was_ready = self.conn == Conn::Ready;
        self.conn = conn;
        self.home = home.clone();
        self.ever_ready = ever_ready;
        self.environment = environment;
        match &self.conn {
            Conn::Ready if !was_ready => {
                self.loading = false;
                let start = match term_folder(self.term_cwd.as_ref(), &self.bound_hosts) {
                    TermFolder::Here(p) if self.follow => p.to_string(),
                    _ if self.list.path.is_empty() => home,
                    _ => self.list.path.clone(), // reconnected: stay where the user was
                };
                self.navigate(start, Pending::Browse, cx);
            }
            Conn::Ready => {}
            Conn::Starting | Conn::Waiting => self.loading = false,
            _ => {
                self.loading = false;
                self.path_field = None;
                self.new_folder = None;
                self.rename = None;
                self.confirm_delete = None;
                self.chmod = None;
            }
        }
        if matches!(self.conn, Conn::Scp(_)) && self.scp_field.is_none() {
            self.scp_field = Some(Field::new(String::new(), cx.focus_handle()));
        }
        if self.sftp() != before {
            cx.emit(FilesEvent::SftpChanged);
        }
    }

    /// Restarts the connection after a disconnect (shared: a Commander on the same tab reconnects too).
    fn reconnect(&mut self, cx: &mut Context<Self>) {
        self.fc.update(cx, |c, cx| c.connect(cx));
    }

    /// This panel's SFTP for the dock rule (files_auto). Once SFTP was up, any later state counts as `Lost`, so a
    /// disconnect or a Reconnect never makes the dock vanish under the user.
    pub fn sftp(&self) -> crate::files_auto::Sftp {
        use crate::files_auto::Sftp;
        match &self.conn {
            Conn::Ready => Sftp::Up,
            _ if self.ever_ready => Sftp::Lost,
            Conn::Starting | Conn::Waiting => Sftp::Pending,
            // SCP mode is for when the user opens Files on a network device: the dock never opens by itself for it.
            Conn::NoSftp(_) | Conn::Scp(_) => Sftp::Missing,
            Conn::Unavailable(_) | Conn::Unsupported(_) => Sftp::Failed,
        }
    }

    fn on_conn(&mut self, e: &ConnEvent, cx: &mut Context<Self>) {
        match e.clone() {
            ConnEvent::State => self.sync_state(cx),
            ConnEvent::RemoteHost(name) => {
                self.bound_hosts = bound_after_hostname(&self.target_host, name);
                // A report that didn't match the session's host name may match the server's own name.
                if self.follow {
                    self.go_to_terminal_folder(cx);
                }
            }
            ConnEvent::Counted {
                generation,
                items,
                truncated,
            } => {
                if let Some(c) = self.confirm_delete.as_mut()
                    && c.generation == generation
                {
                    c.count = Some((items, truncated));
                }
            }
            ConnEvent::Listing {
                generation,
                path,
                entries,
            } if generation == self.generation => {
                let changed_dir = path != self.list.path;
                if changed_dir {
                    self.rename = None;
                    self.confirm_delete = None;
                    self.chmod = None;
                }
                self.loading = false;
                self.error = None;
                let select = self.reselect.take();
                self.list.set_listing(path, entries, select);
            }
            ConnEvent::Error {
                generation,
                message,
            } if generation == self.generation => {
                self.loading = false;
                self.reselect = None;
                self.error = Some((self.requested.clone(), message));
            }
            ConnEvent::NotADirectory {
                generation,
                path,
                size,
            } if generation == self.generation => {
                self.loading = false;
                if self.pending == Pending::OpenLink {
                    let name = path.rsplit('/').next().unwrap_or_default().to_string();
                    self.start_download(path, name, size, cx);
                } else {
                    self.notice = Some(format!("{path} 是文件，不能作为文件夹打开"));
                }
            }
            ConnEvent::OperationFailed {
                generation,
                message,
            } if generation == self.generation => self.notice = Some(message),
            // Stale responses after fast navigation, and answers to the other view, are ignored (REG-004).
            ConnEvent::Listing { .. }
            | ConnEvent::Error { .. }
            | ConnEvent::NotADirectory { .. }
            | ConnEvent::OperationFailed { .. } => {}
            ConnEvent::TransferEnded(ended) => {
                let refresh =
                    ended.upload && ended.ok && ended.last_into_dir && ended.dir == self.list.path;
                if refresh && self.conn == Conn::Ready && !self.loading {
                    self.navigate(self.list.path.clone(), Pending::Refresh, cx);
                }
            }
        }
        cx.notify();
    }

    fn navigate(&mut self, path: String, pending: Pending, cx: &mut Context<Self>) {
        if self.conn != Conn::Ready {
            return;
        }
        let generation = self.fc.update(cx, |c, _| {
            let g = c.generation();
            c.list(path.clone(), g).then_some(g)
        });
        let Some(generation) = generation else { return };
        self.generation = generation;
        self.loading = true;
        self.notice = None;
        self.pending = pending;
        self.requested = path;
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let path = if self.list.path.is_empty() {
            self.home.clone()
        } else {
            self.list.path.clone()
        };
        self.navigate(path, Pending::Refresh, cx);
    }

    fn go_up(&mut self, cx: &mut Context<Self>) {
        if self.list.path.is_empty() || self.list.path == "/" {
            return;
        }
        // Select the folder we came from, like every file manager.
        self.reselect = self.list.path.rsplit('/').next().map(str::to_string);
        self.navigate(parent_remote(&self.list.path), Pending::Browse, cx);
    }

    fn open(&mut self, i: usize, cx: &mut Context<Self>) {
        if self.list.is_parent_row(i) {
            // `..`: the same as the Up button and Backspace.
            self.go_up(cx);
            return;
        }
        let Some(e) = self.list.entry_at(i).cloned() else {
            return;
        };
        let Some(full) = join_remote(&self.list.path, &e.name) else {
            return;
        };
        if e.is_dir {
            self.navigate(full, Pending::Browse, cx);
        } else if e.is_symlink {
            self.navigate(full, Pending::OpenLink, cx);
        } else {
            self.start_download(full, e.name, e.size, cx);
        }
    }

    fn download_selected(&mut self, cx: &mut Context<Self>) {
        let Some(e) = self.list.selected_entry().cloned() else {
            return;
        };
        if e.is_dir {
            return;
        }
        if let Some(full) = join_remote(&self.list.path, &e.name) {
            if e.is_symlink {
                self.navigate(full, Pending::OpenLink, cx);
            } else {
                self.start_download(full, e.name, e.size, cx);
            }
        }
    }

    fn start_download(&mut self, remote: String, name: String, size: u64, cx: &mut Context<Self>) {
        self.fc.update(cx, |c, cx| {
            c.download(vec![(remote, name, size)], downloads_dir(), Mode::Copy, cx)
        });
    }

    fn upload_paths(&mut self, paths: Vec<PathBuf>, remote_dir: String, cx: &mut Context<Self>) {
        if !matches!(self.conn, Conn::Ready | Conn::Scp(_))
            || remote_dir.is_empty()
            || paths.is_empty()
        {
            return;
        }
        // One drop or one dialog = one batch: "apply to all" covers exactly these files.
        self.fc
            .update(cx, |c, cx| c.upload(paths, remote_dir, Mode::Copy, cx));
    }

    /// Answers the conflict card for `id` (the question disappears from every view of this connection).
    fn resolve_conflict(&mut self, id: u64, choice: ConflictChoice, cx: &mut Context<Self>) {
        self.fc.update(cx, |c, cx| c.resolve(id, choice, cx));
    }

    fn is_prod(&self) -> bool {
        self.environment
            .as_deref()
            .is_some_and(myxterm_sessions::is_prod_env)
    }

    /// The card that owns the keyboard: a pending delete or chmod first, then the oldest conflict.
    fn top_card(&self, cx: &App) -> Option<CardId> {
        if let Some(d) = &self.confirm_delete {
            return Some(CardId::Delete(d.generation));
        }
        if self.confirm_chmod.is_some() {
            return Some(CardId::Chmod);
        }
        self.fc
            .read(cx)
            .transfers
            .conflicts
            .first()
            .map(|c| CardId::Conflict(c.id))
    }

    /// Called at render: a new card gets the safe default (none on PROD) and, if the panel has focus, the focus.
    fn sync_card(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let top = self.top_card(cx);
        if self.nav.id != top {
            let had_card_focus = self.nav.focus.is_focused(window);
            self.nav.id = top;
            self.nav.selected = default_selection(self.is_prod());
            self.nav.armed = None;
            self.nav.want_focus = top.is_some();
            if top.is_none() && had_card_focus {
                window.focus(&self.list_focus, cx);
            }
        }
        if self.nav.want_focus {
            self.nav.want_focus = false;
            // Never steal focus from the terminal: only move it when the panel already has it.
            let panel_has_focus = self.list_focus.is_focused(window)
                || self
                    .chmod
                    .as_ref()
                    .is_some_and(|c| c.field.focus.is_focused(window))
                || self.nav.focus.is_focused(window);
            if panel_has_focus {
                window.focus(&self.nav.focus, cx);
            }
        }
        self.nav.keys_here = self.nav.id.is_some()
            && (self.nav.focus.is_focused(window) || self.list_focus.is_focused(window));
    }

    fn card_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.nav.id else { return };
        let actions = card_actions(id);
        let k = &ev.keystroke;
        match nav_key(k.key.as_str(), k.modifiers.shift) {
            NavKey::Ignored => return,
            NavKey::Move(d) => {
                self.nav.selected = move_selection(self.nav.selected, d, actions.len());
                self.nav.armed = None;
            }
            NavKey::Press => {
                if let Some(&action) = self.nav.selected.and_then(|i| actions.get(i)) {
                    self.press(action, window, cx);
                }
            }
            NavKey::Cancel => self.press(actions[0], window, cx),
            NavKey::ToggleAll => {
                if matches!(id, CardId::Conflict(_)) {
                    self.fc.update(cx, |c, cx| c.toggle_apply_all(cx));
                }
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Presses a card button (click or keyboard). Destructive ones on PROD arm first (B3).
    fn press(&mut self, action: CardAction, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.nav.id else { return };
        // A folder delete can't be pressed until its count is known (and isn't over the cap).
        if action == CardAction::Delete
            && !self
                .confirm_delete
                .as_ref()
                .is_some_and(|d| matches!(d.count, Some((_, false))))
        {
            return;
        }
        if press_outcome(action, self.is_prod(), self.nav.armed) == PressOutcome::Arm {
            self.nav.armed = Some(action);
            self.nav.selected = card_actions(id).iter().position(|&a| a == action);
            return;
        }
        let refocus = self.nav.focus.is_focused(window);
        match (id, action) {
            (CardId::Conflict(cid), a) => self.resolve_conflict(cid, conflict_choice(a), cx),
            (CardId::Delete(_), CardAction::Delete) => self.delete_confirmed(cx),
            (CardId::Delete(_), _) => self.confirm_delete = None,
            (CardId::Chmod, CardAction::ChmodApply) => {
                if let Some(c) = self.confirm_chmod.take() {
                    self.reselect = Some(c.name.clone());
                    self.operate(
                        Op::Chmod {
                            name: c.name,
                            mode: c.new,
                        },
                        cx,
                    );
                }
            }
            (CardId::Chmod, _) => self.confirm_chmod = None,
        }
        self.nav.armed = None;
        if refocus {
            window.focus(&self.list_focus, cx);
        }
    }

    // ---- Follow the terminal folder (SFTP-003) ----

    /// The pane's shell reported a folder (OSC 7). Followed only when "Follow terminal folder" is on and the report
    /// names the bound host; otherwise it is only remembered (and a different host is shown, never followed).
    pub fn set_terminal_cwd(&mut self, wd: WorkingDir, cx: &mut Context<Self>) {
        if self.term_cwd.as_ref() == Some(&wd) {
            return;
        }
        self.term_cwd = Some(wd);
        if self.follow {
            self.go_to_terminal_folder(cx);
        }
        cx.notify();
    }

    fn go_to_terminal_folder(&mut self, cx: &mut Context<Self>) {
        if let TermFolder::Here(p) = term_folder(self.term_cwd.as_ref(), &self.bound_hosts)
            && p != self.list.path
            && self.conn == Conn::Ready
        {
            let p = p.to_string();
            self.navigate(p, Pending::Browse, cx);
        }
    }

    fn toggle_follow(&mut self, cx: &mut Context<Self>) {
        self.follow = !self.follow;
        if self.follow {
            self.go_to_terminal_folder(cx);
        }
    }

    // ---- File operations (SFTP-004) ----

    fn operate(&mut self, op: Op, cx: &mut Context<Self>) {
        if self.conn != Conn::Ready {
            return;
        }
        let path = self.list.path.clone();
        let generation = self.fc.update(cx, |c, _| {
            let g = c.generation();
            c.operate(path, op, g);
            g
        });
        self.generation = generation;
        self.loading = true;
        self.notice = None;
        self.pending = Pending::Refresh;
        self.requested = self.list.path.clone();
    }

    fn begin_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.conn != Conn::Ready || self.loading {
            return;
        }
        let Some(name) = self.list.selected_entry().map(|e| e.name.clone()) else {
            return;
        };
        let mut field = Field::new(name.clone(), cx.focus_handle());
        // Select the stem like every file manager: the caret goes before the extension.
        if let Some((stem, _)) = name.rsplit_once('.')
            && !stem.is_empty()
        {
            field.caret = stem.len();
        }
        window.focus(&field.focus, cx);
        self.rename = Some((name, field));
        cx.notify();
    }

    fn rename_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some((from, field)) = self.rename.as_mut() else {
            return;
        };
        match field.edit_key(ev, cx) {
            FieldKey::Ignored => return,
            FieldKey::Edited => {}
            FieldKey::Cancel => {
                self.rename = None;
                window.focus(&self.list_focus, cx);
            }
            FieldKey::Submit => {
                let to = field.text.trim().to_string();
                let from = from.clone();
                if to.is_empty() || to == from {
                    self.rename = None;
                    window.focus(&self.list_focus, cx);
                } else if join_remote(&self.list.path, &to).is_none() {
                    self.notice = Some(format!(
                        "名称“{to}”无效，不允许包含“/”，也不能使用“.”或“..”"
                    ));
                } else {
                    self.reselect = Some(to.clone());
                    self.operate(Op::Rename { from, to }, cx);
                    self.rename = None;
                    window.focus(&self.list_focus, cx);
                }
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn begin_delete(&mut self, cx: &mut Context<Self>) {
        let Some(e) = self.list.selected_entry().cloned() else {
            return;
        };
        if self.conn != Conn::Ready {
            return;
        }
        let path = self.list.path.clone();
        let name = e.name.clone();
        let is_dir = e.is_dir;
        let generation = self.fc.update(cx, |c, _| {
            let g = c.generation();
            // Folders: count first, so the button can say exactly what goes.
            if is_dir {
                c.count(path, vec![name], g);
            }
            g
        });
        self.count_gen = generation;
        self.confirm_delete = Some(DeleteConfirm {
            name: e.name,
            is_dir: e.is_dir,
            generation,
            count: (!e.is_dir).then_some((1, false)),
        });
    }

    fn delete_confirmed(&mut self, cx: &mut Context<Self>) {
        let Some(c) = self.confirm_delete.take() else {
            return;
        };
        match c.count {
            Some((_, false)) => self.operate(
                Op::Delete {
                    names: vec![c.name],
                    recursive: c.is_dir,
                },
                cx,
            ),
            _ => self.confirm_delete = Some(c), // still counting, or too big: nothing happens
        }
    }

    fn begin_chmod(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(e) = self.list.selected_entry().cloned() else {
            return;
        };
        if self.conn != Conn::Ready {
            return;
        }
        let mode = e.permissions.unwrap_or(0o644) & 0o7777;
        let field = Field::new(format!("{mode:o}"), cx.focus_handle());
        window.focus(&field.focus, cx);
        self.chmod = Some(Chmod {
            name: e.name,
            old: mode,
            mode,
            field,
        });
        cx.notify();
    }

    fn toggle_bit(&mut self, bit: u32) {
        if let Some(c) = self.chmod.as_mut() {
            c.mode ^= bit;
            c.field.set_text(format!("{:o}", c.mode));
        }
    }

    fn chmod_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.chmod.as_mut() else { return };
        match c.field.edit_key(ev, cx) {
            FieldKey::Ignored => return,
            FieldKey::Edited => {
                if let Some(m) = parse_octal(&c.field.text) {
                    c.mode = m;
                }
            }
            FieldKey::Cancel => {
                self.chmod = None;
                window.focus(&self.list_focus, cx);
            }
            FieldKey::Submit => self.apply_chmod(window, cx),
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn apply_chmod(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.chmod.as_ref() else { return };
        match parse_octal(&c.field.text) {
            Some(mode) if mode == c.old => {
                self.chmod = None;
                window.focus(&self.list_focus, cx);
            }
            // B3: nothing changes until the old → new confirmation is pressed.
            Some(mode) => {
                self.confirm_chmod = Some(ChmodConfirm {
                    name: c.name.clone(),
                    old: c.old,
                    new: mode,
                });
                self.chmod = None;
                window.focus(&self.nav.focus, cx);
            }
            None => self.notice = Some("权限需填写 3 或 4 位八进制数字，例如 644 或 0755".into()),
        }
    }

    /// The folder to open a terminal in: the selected folder, else the current one.
    fn terminal_target(&self) -> Option<String> {
        match self.list.selected_entry() {
            Some(e) if e.is_dir => join_remote(&self.list.path, &e.name),
            _ => (!self.list.path.is_empty()).then(|| self.list.path.clone()),
        }
    }

    fn open_terminal_here(&mut self, cx: &mut Context<Self>) {
        if self.conn != Conn::Ready {
            return;
        }
        if let Some(dir) = self.terminal_target() {
            cx.emit(FilesEvent::OpenTerminalHere(dir));
        }
    }

    fn copy_path(&self, cx: &mut Context<Self>) {
        let path = match self.list.selected_entry() {
            Some(e) => join_remote(&self.list.path, &e.name),
            None => (!self.list.path.is_empty()).then(|| self.list.path.clone()),
        };
        if let Some(path) = path {
            cx.write_to_clipboard(ClipboardItem::new_string(path));
        }
    }

    fn toggle_checksum(&mut self, cx: &mut Context<Self>) {
        self.fc.update(cx, |c, cx| c.toggle_checksum(cx));
    }

    fn upload_dialog(&mut self, cx: &mut Context<Self>) {
        if self.conn != Conn::Ready {
            return;
        }
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("上传".into()),
        });
        let remote_dir = self.list.path.clone();
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let _ = this.update(cx, |p, cx| {
                p.upload_paths(paths, remote_dir, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn cancel_transfer(&mut self, id: u64, cx: &mut Context<Self>) {
        self.fc.update(cx, |c, _| c.cancel(id));
    }

    fn begin_path_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.conn != Conn::Ready {
            return;
        }
        let field = Field::new(self.list.path.clone(), cx.focus_handle());
        window.focus(&field.focus, cx);
        self.path_field = Some(field);
        cx.notify();
    }

    fn begin_new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.conn != Conn::Ready || self.loading {
            return;
        }
        let field = Field::new(String::new(), cx.focus_handle());
        window.focus(&field.focus, cx);
        self.new_folder = Some(field);
        cx.notify();
    }

    fn path_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.path_field.as_mut() else {
            return;
        };
        match field.edit_key(ev, cx) {
            FieldKey::Ignored => return,
            FieldKey::Edited => {}
            FieldKey::Cancel => {
                self.path_field = None;
                window.focus(&self.list_focus, cx);
            }
            FieldKey::Submit => {
                let typed = field.text.trim().to_string();
                self.path_field = None;
                window.focus(&self.list_focus, cx);
                if let Some(target) = resolve_typed_path(&typed, &self.list.path, &self.home) {
                    self.navigate(target, Pending::Browse, cx);
                }
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn folder_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.new_folder.as_mut() else {
            return;
        };
        match field.edit_key(ev, cx) {
            FieldKey::Ignored => return,
            FieldKey::Edited => {}
            FieldKey::Cancel => {
                self.new_folder = None;
                window.focus(&self.list_focus, cx);
            }
            FieldKey::Submit => {
                let name = field.text.trim().to_string();
                if name.is_empty() {
                    self.new_folder = None;
                    window.focus(&self.list_focus, cx);
                } else if join_remote(&self.list.path, &name).is_none() {
                    self.notice = Some(format!(
                        "文件夹名称“{name}”无效，不允许包含“/”，也不能使用“.”或“..”"
                    ));
                } else if self.conn == Conn::Ready {
                    let dir = self.list.path.clone();
                    let new = name.clone();
                    self.generation = self.fc.update(cx, |c, _| {
                        let g = c.generation();
                        c.mkdir(dir, new, g);
                        g
                    });
                    self.loading = true;
                    self.notice = None;
                    self.pending = Pending::Refresh;
                    self.requested = self.list.path.clone();
                    self.reselect = Some(name);
                    self.new_folder = None;
                    window.focus(&self.list_focus, cx);
                }
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn list_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let page = 10;
        let cur = self.list.selected;
        match combo(&ev.keystroke).as_str() {
            k if k == keys::PARENT => self.go_up(cx),
            k if k == keys::OPEN || k == "enter" => {
                if let Some(i) = cur {
                    self.open(i, cx);
                }
            }
            k if k == keys::REFRESH || k == "f5" => self.refresh(cx),
            k if k == keys::EDIT_PATH => self.begin_path_edit(window, cx),
            k if k == keys::NEW_FOLDER => self.begin_new_folder(window, cx),
            k if k == keys::TOGGLE_HIDDEN => self.list.toggle_hidden(),
            k if k == keys::PERMISSIONS => self.begin_chmod(window, cx),
            k if k == keys::DELETE => self.begin_delete(cx),
            "f2" => self.begin_rename(window, cx),
            "down" => self.list.select(cur.map_or(0, |i| i + 1)),
            "up" => self.list.select(cur.map_or(0, |i| i.saturating_sub(1))),
            "pagedown" => self.list.select(cur.map_or(0, |i| i + page)),
            "pageup" => self.list.select(cur.map_or(0, |i| i.saturating_sub(page))),
            "home" => self.list.select(0),
            "end" => self.list.select(usize::MAX),
            "backspace" => self.go_up(cx),
            // A pending card (delete, chmod, conflict) is answered first with its safe button, even though the
            // keyboard is on the list and not on the card (S8.05); Enter never confirms it. Otherwise Esc clears the
            // selection.
            "escape" => match list_escape(self.nav.id) {
                Some(safe) => self.press(safe, window, cx),
                None if self.confirm_delete.is_some() => self.confirm_delete = None,
                None => self.list.selected = None,
            },
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }
}

/// The user's Downloads folder (`%USERPROFILE%\Downloads` on Windows, `~/Downloads` elsewhere). Local paths are only
/// ever built with `Path::join`, never by string concatenation; remote paths stay POSIX.
fn downloads_dir() -> PathBuf {
    crate::platform::home_dir()
        .map(|h| h.join("Downloads"))
        .unwrap_or_else(std::env::temp_dir)
}

/// A path typed in the path bar: absolute, `~`-relative (the remote home) or relative to the current folder.
fn resolve_typed_path(typed: &str, current: &str, home: &str) -> Option<String> {
    if typed.is_empty() || typed.contains('\0') {
        return None;
    }
    Some(if typed.starts_with('/') {
        typed.to_string()
    } else if typed == "~" {
        home.to_string()
    } else if let Some(rest) = typed.strip_prefix("~/") {
        format!("{}/{rest}", home.trim_end_matches('/'))
    } else {
        format!("{}/{typed}", current.trim_end_matches('/'))
    })
}

/// Text of a conflict card: what is where, so the user sees exactly what would be replaced.
pub(crate) struct ConflictLines {
    pub(crate) headline: String,
    pub(crate) existing: String,
    pub(crate) incoming: String,
}

pub(crate) fn conflict_lines(card: &ConflictCard, host: &str, now: u64) -> ConflictLines {
    let side = |label: &str, (size, mtime): (u64, Option<u32>)| {
        let when = if mtime.is_some() {
            modified_label(mtime, now)
        } else {
            "日期未知".into()
        };
        format!("{label}: {} · {when}", human_size(size))
    };
    // Remote names are data: control and bidi characters are shown, never interpreted (display_name).
    let name = display_name(&card.name);
    if card.upload {
        ConflictLines {
            headline: format!("{host} 上已存在“{name}”"),
            existing: side(&format!("位于 {host}"), card.remote),
            incoming: side("正在从本机上传", card.local),
        }
    } else {
        // S8.05: a download names the host it comes from, not only "your computer".
        ConflictLines {
            headline: format!("来自 {host} 的“{name}”在本机上已存在"),
            existing: side("位于本机", card.local),
            incoming: side(&format!("正在从 {host} 下载"), card.remote),
        }
    }
}

/// The conflict card's destination line: the full path when it fits in `cols`, otherwise its folder part shortened
/// in the middle so the file name stays whole (S8.05: the user must see where the file goes). The full path is in
/// the line's tooltip.
pub(crate) fn conflict_target_line(card: &ConflictCard, cols: usize) -> String {
    path_ellipsis(&display_name(&card.target), cols)
}

/// Columns of 11 px mono text on the dock's conflict card at dock width `w` (card margins and padding: 28 px).
fn card_path_cols(w: f32) -> usize {
    ((w - 28.0) / (MONO_CHAR_PX * 11.0 / 12.0)).max(16.0) as usize
}

// ---------- Shared chrome (mirrors workspace.rs: plate, band, env colour; one definition each per DES-004) ----------

/// Environment colour and whether the band is solid (PROD, production-like labels), dashed (staging) or dotted
/// (lab, custom labels, other): the workspace's one rule, so the Files header and the strip always agree.
fn env_style(env: &str) -> (u32, f32, f32) {
    use crate::workspace::Pattern;
    match crate::workspace::env_style(Some(env)) {
        Some((col, Pattern::Solid)) => (col, 0.0, 0.0),
        Some((col, Pattern::Hatched)) => (col, 6.0, 3.0),
        Some((col, Pattern::Dotted)) => (col, 3.0, 3.0),
        None => (color::TEXT_TERTIARY, 3.0, 3.0),
    }
}

fn env_label(env: &str) -> String {
    crate::workspace::env_label(env)
}

/// The 3 px vertical environment band on the binding header's left edge (DES-004 §4.2).
fn band(env: &str) -> gpui::Div {
    let (col, on, off) = env_style(env);
    let base = div()
        .w(px(size::BAND))
        .h_full()
        .flex_none()
        .overflow_hidden();
    if on == 0.0 {
        return base.bg(c(col));
    }
    let mut d = base.flex().flex_col().gap(px(off));
    for _ in 0..8 {
        d = d.child(div().w_full().h(px(on)).flex_none().bg(c(col)));
    }
    d
}

/// Tooltip: one line of text plus optional keycaps, on the raised plane.
pub(crate) struct Tip {
    text: SharedString,
    keys: &'static [&'static str],
}

impl Render for Tip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(8.0))
            .py(px(4.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .rounded(px(size::R_SM))
            .bg(c(color::RAISED))
            .border_1()
            .border_color(c(color::BORDER))
            .font_family(theme::UI_FONT)
            .text_size(px(size::UI_SECONDARY))
            .text_color(c(color::TEXT))
            .child(self.text.clone())
            .child(
                div()
                    .flex()
                    .gap(px(2.0))
                    .children(self.keys.iter().map(|k| keycap(k))),
            )
    }
}

pub(crate) fn tip(
    text: impl Into<SharedString>,
    keys: &'static [&'static str],
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text = text.into();
    move |_, cx| {
        let text = text.clone();
        cx.new(|_| Tip { text, keys }).into()
    }
}

fn tool_button(
    id: &'static str,
    icon_name: &'static str,
    enabled: bool,
    on: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .size(px(24.0))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(size::R_SM))
        .when(on, |d| d.bg(c(color::HOVER)))
        .when(enabled, |d| {
            d.cursor_pointer().hover(|s| s.bg(c(color::HOVER)))
        })
        .when(!enabled, |d| d.opacity(0.4))
        .child(icon(
            icon_name,
            16.0,
            if on {
                color::TEXT
            } else {
                color::TEXT_SECONDARY
            },
        ))
}

fn text_button(id: &'static str, label: &'static str, primary: bool) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(24.0))
        .px(px(10.0))
        .flex_none()
        .flex()
        .items_center()
        .rounded(px(size::R_SM))
        .cursor_pointer()
        .text_size(px(size::UI_SECONDARY))
        .when(primary, |d| {
            d.bg(c(color::ACCENT))
                .text_color(c(color::ON_FILL))
                .font_weight(FontWeight::SEMIBOLD)
        })
        .when(!primary, |d| {
            d.border_1()
                .border_color(c(color::BORDER))
                .text_color(c(color::TEXT))
                .hover(|s| s.bg(c(color::HOVER)))
        })
        .child(label)
}

// ---------- Rendering ----------

impl FilesPanel {
    fn binding_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ready = self.conn == Conn::Ready;
        div()
            .id("files-binding")
            .h(px(HEADER_H))
            .flex_none()
            .flex()
            .items_center()
            .bg(c(color::SURFACE))
            .border_b_1()
            .border_color(c(color::SEPARATOR))
            .tooltip(tip(
                "Bound to this tab's SSH connection. It follows only folder reports that name this host exactly; a nested host with the same name can't be told apart",
                &[],
            ))
            .when_some(self.environment.as_deref(), |d, env| d.child(band(env)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(icon("server", 16.0, color::TEXT_SECONDARY))
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_family(theme::MONO_FONT)
                            .text_size(px(size::UI_TEXT))
                            .text_color(c(color::TEXT))
                            .child(self.label.clone()),
                    )
                    .when_some(self.environment.as_deref(), |d, env| {
                        d.child(plate(env_label(env), env_style(env).0, true))
                    })
                    .child(div().flex_1())
                    .child(plate("SFTP".into(), color::TEXT_TERTIARY, false))
                    .child(
                        // FTP_COMMANDER_R1 Q4: the Commander opens from the dock of the tab it is bound to.
                        tool_button("files-commander", "columns", ready, false)
                            .tooltip(tip(
                                "在双栏文件管理器中并排浏览本机与远程主机，复用当前连接",
                                &[],
                            ))
                            .when(ready, |d| {
                                d.on_click(cx.listener(|_, _, _, cx| {
                                    cx.emit(FilesEvent::OpenCommander)
                                }))
                            }),
                    ),
            )
    }

    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ready = self.conn == Conn::Ready;
        let checksum = self.fc.read(cx).checksum;
        let can_up = ready && !self.list.path.is_empty() && self.list.path != "/";
        let can_download = ready && self.list.selected_entry().is_some_and(|e| !e.is_dir);
        div()
            .h(px(BAR_H))
            .flex_none()
            .px(px(6.0))
            .flex()
            .items_center()
            .gap(px(2.0))
            .border_b_1()
            .border_color(c(color::SEPARATOR))
            .child(
                tool_button("files-up", "arrow-up", can_up, false)
                    .tooltip(tip("上一级目录", keys::PARENT_CAPS))
                    .when(can_up, |d| {
                        d.on_click(cx.listener(|p, _, _, cx| {
                            p.go_up(cx);
                            cx.notify();
                        }))
                    }),
            )
            .child(
                tool_button("files-refresh", "refresh", ready, false)
                    .tooltip(tip("刷新", keys::REFRESH_CAPS))
                    .when(ready, |d| {
                        d.on_click(cx.listener(|p, _, _, cx| {
                            p.refresh(cx);
                            cx.notify();
                        }))
                    }),
            )
            .child(
                div()
                    .w(px(1.0))
                    .h(px(14.0))
                    .mx(px(4.0))
                    .bg(c(color::SEPARATOR)),
            )
            .child(
                tool_button("files-mkdir", "folder-plus", ready, false)
                    .tooltip(tip("新建文件夹", keys::NEW_FOLDER_CAPS))
                    .when(ready, |d| {
                        d.on_click(cx.listener(|p, _, window, cx| p.begin_new_folder(window, cx)))
                    }),
            )
            .child(
                tool_button("files-upload", "upload", ready, false)
                    .tooltip(tip("上传文件…（也可将文件拖入列表）", &[]))
                    .when(ready, |d| {
                        d.on_click(cx.listener(|p, _, window, cx| {
                            // A transfer started here may ask a question: the keyboard comes to this panel, like a
                            // row click, so the question can take it (S8.05).
                            window.focus(&p.list_focus, cx);
                            p.upload_dialog(cx)
                        }))
                    }),
            )
            .child(
                tool_button("files-download", "download", can_download, false)
                    .tooltip(tip("下载到本机“下载”文件夹", &["↵"]))
                    .when(can_download, |d| {
                        d.on_click(cx.listener(|p, _, window, cx| {
                            window.focus(&p.list_focus, cx);
                            p.download_selected(cx);
                            cx.notify();
                        }))
                    }),
            )
            .child(
                div()
                    .w(px(1.0))
                    .h(px(14.0))
                    .mx(px(4.0))
                    .bg(c(color::SEPARATOR)),
            )
            .child(
                tool_button("files-term-here", "split-right", ready, false)
                    .tooltip(tip(
                        "在此打开终端（在此主机的所选或当前文件夹中新建窗格）",
                        &[],
                    ))
                    .when(ready, |d| {
                        d.on_click(cx.listener(|p, _, _, cx| p.open_terminal_here(cx)))
                    }),
            )
            .child(
                tool_button("files-follow", "link", true, self.follow)
                    .tooltip(tip(
                        if self.follow {
                            "正在跟随终端目录（点击停止）"
                        } else {
                            "跟随终端目录（Shell 需支持 OSC 7，仅限当前主机）"
                        },
                        &[],
                    ))
                    .on_click(cx.listener(|p, _, _, cx| {
                        p.toggle_follow(cx);
                        cx.notify();
                    })),
            )
            .child({
                let here = ready
                    && matches!(
                        term_folder(self.term_cwd.as_ref(), &self.bound_hosts),
                        TermFolder::Here(_)
                    );
                tool_button("files-goto-term", "terminal", here, false)
                    .tooltip(tip(
                        match term_folder(self.term_cwd.as_ref(), &self.bound_hosts) {
                            TermFolder::Here(p) => format!("转到终端目录：{p}"),
                            TermFolder::Elsewhere(_) => "终端当前位于另一台主机".to_string(),
                            TermFolder::Unknown => {
                                "转到终端目录（Shell 尚未上报目录，详见 docs/user/OSC7.md）"
                                    .to_string()
                            }
                        },
                        &[],
                    ))
                    .when(here, |d| {
                        d.on_click(cx.listener(|p, _, _, cx| {
                            p.go_to_terminal_folder(cx);
                            cx.notify();
                        }))
                    })
            })
            .child(div().flex_1())
            .child(
                tool_button("files-checksum", "check", true, checksum)
                    .tooltip(tip(
                        if checksum {
                            "使用 SHA-256 校验传输（点击改为仅校验大小和日期）"
                        } else {
                            "同时使用 SHA-256 校验传输（服务器需提供 Shell）"
                        },
                        &[],
                    ))
                    .on_click(cx.listener(|p, _, _, cx| {
                        p.toggle_checksum(cx);
                        cx.notify();
                    })),
            )
            .child(
                tool_button(
                    "files-hidden",
                    if self.list.show_hidden {
                        "eye"
                    } else {
                        "eye-off"
                    },
                    true,
                    self.list.show_hidden,
                )
                .tooltip(tip(
                    if self.list.show_hidden {
                        "不显示隐藏文件"
                    } else {
                        "显示隐藏文件"
                    },
                    keys::TOGGLE_HIDDEN_CAPS,
                ))
                .on_click(cx.listener(|p, _, _, cx| {
                    p.list.toggle_hidden();
                    cx.notify();
                })),
            )
    }

    fn path_row(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let inner = (self.width.get() - 16.0).max(80.0);
        let row = div()
            .id("files-path")
            .relative()
            .h(px(BAR_H))
            .flex_none()
            .px(px(8.0))
            .flex()
            .items_center()
            .gap(px(2.0))
            .border_b_1()
            .border_color(c(color::SEPARATOR))
            .font_family(theme::MONO_FONT)
            .text_size(px(size::UI_SECONDARY));
        let row = if let Some(field) = &self.path_field {
            let focused = field.focus.is_focused(window);
            row.child(
                div()
                    .id("files-path-field")
                    .track_focus(&field.focus)
                    // Its editing keys (Select All, clipboard, arrows) belong to the field, not the panel (BUG-057).
                    .key_context("TextInput")
                    .on_key_down(cx.listener(Self::path_key))
                    .on_action(cx.listener(|p, _: &crate::Paste, _, cx| {
                        if let (Some(f), Some(text)) = (
                            p.path_field.as_mut(),
                            cx.read_from_clipboard().and_then(|i| i.text()),
                        ) {
                            f.insert(text.lines().next().unwrap_or_default());
                            cx.notify();
                        }
                    }))
                    .flex_1()
                    .min_w_0()
                    .h(px(22.0))
                    .px(px(6.0))
                    .flex()
                    .items_center()
                    .rounded(px(size::R_SM))
                    .bg(c(color::APP))
                    .border_1()
                    .border_color(c(if focused {
                        color::ACCENT
                    } else {
                        color::SEPARATOR_STRONG
                    }))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_color(c(color::TEXT))
                    .child(field.text_element(focused, ((inner - 14.0) / MONO_CHAR_PX) as usize)),
            )
            .child(
                div()
                    .flex_none()
                    .pl(px(4.0))
                    .flex()
                    .gap(px(2.0))
                    .child(keycap("↵"))
                    .child(keycap("esc")),
            )
        } else if self.list.path.is_empty() {
            row.child(div().text_color(c(color::TEXT_TERTIARY)).child("—"))
        } else {
            let all = crumbs(&self.list.path);
            let (start, collapsed) = fit_crumbs(&all, inner - 24.0);
            let last = all.len() - 1;
            let mut row = row
                .cursor_text()
                .tooltip(tip("编辑路径", keys::EDIT_PATH_CAPS))
                .on_click(cx.listener(|p, _, window, cx| p.begin_path_edit(window, cx)));
            let mut shown: Vec<usize> = vec![0];
            shown.extend(start..all.len());
            for (n, &i) in shown.iter().enumerate() {
                if n == 1 && collapsed {
                    row = row.child(
                        div()
                            .id("crumb-more")
                            .px(px(4.0))
                            .rounded(px(size::R_SM))
                            .cursor_pointer()
                            .text_color(c(color::TEXT_TERTIARY))
                            .hover(|s| s.bg(c(color::HOVER)))
                            .on_click(cx.listener(|p, _, window, cx| {
                                cx.stop_propagation();
                                p.begin_path_edit(window, cx);
                            }))
                            .child("…"),
                    );
                }
                if i > 0 {
                    row = row.child(icon("chevron-right", 12.0, color::TEXT_TERTIARY));
                }
                let (label, target) = all[i].clone();
                let is_last = i == last;
                let label = if is_last {
                    let room = ((inner - 60.0) / MONO_CHAR_PX).max(6.0) as usize;
                    middle_ellipsis(&label, room).unwrap_or(label)
                } else {
                    label
                };
                row = row.child(
                    div()
                        .id(("crumb", i))
                        .flex_none()
                        .px(px(4.0))
                        .rounded(px(size::R_SM))
                        .whitespace_nowrap()
                        .cursor_pointer()
                        .hover(|s| s.bg(c(color::HOVER)))
                        .text_color(c(if is_last {
                            color::TEXT
                        } else {
                            color::TEXT_SECONDARY
                        }))
                        .when(is_last, |d| d.font_weight(FontWeight::SEMIBOLD))
                        .on_click(cx.listener(move |p, _, _, cx| {
                            cx.stop_propagation();
                            p.navigate(target.clone(), Pending::Browse, cx);
                            cx.notify();
                        }))
                        .child(label),
                );
            }
            row
        };
        // Loading: a thin static line along the bottom edge (no animation, so nothing redraws while waiting).
        row.when(
            self.loading || matches!(self.conn, Conn::Starting | Conn::Waiting),
            |d| {
                d.child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom(px(-1.0))
                        .h(px(2.0))
                        .bg(c(color::ACCENT).opacity(0.7)),
                )
            },
        )
    }

    fn notice_row(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let text = self.notice.clone()?;
        Some(
            div()
                .flex_none()
                .px(px(8.0))
                .py(px(5.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .bg(c(color::RAISED))
                .border_b_1()
                .border_color(c(color::SEPARATOR))
                .text_size(px(size::UI_SECONDARY))
                .text_color(c(color::TEXT_SECONDARY))
                .child(icon("status-error", 14.0, color::WARN))
                .child(div().flex_1().min_w_0().child(text))
                .child(
                    div()
                        .id("notice-close")
                        .size(px(20.0))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(size::R_SM))
                        .cursor_pointer()
                        .hover(|s| s.bg(c(color::HOVER)))
                        .on_click(cx.listener(|p, _, _, cx| {
                            p.notice = None;
                            cx.notify();
                        }))
                        .child(icon("close", 12.0, color::TEXT_TERTIARY)),
                ),
        )
    }

    /// Shown while the terminal's shell reports another host (nested ssh …): the panel stays bound and never follows.
    fn hop_row(&self) -> Option<impl IntoElement> {
        let TermFolder::Elsewhere(host) = term_folder(self.term_cwd.as_ref(), &self.bound_hosts)
        else {
            return None;
        };
        let host = if host.is_empty() {
            "未命名主机".to_string()
        } else {
            host.to_string()
        };
        Some(
            div()
                .flex_none()
                .px(px(8.0))
                .py(px(4.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .bg(c(color::RAISED))
                .border_b_1()
                .border_color(c(color::SEPARATOR))
                .text_size(px(11.0))
                .text_color(c(color::TEXT_SECONDARY))
                .child(icon("info", 14.0, color::WARN))
                .child(div().flex_1().min_w_0().child(format!(
                    "终端当前位于其他主机（{host}），文件面板仍连接 {}",
                    self.label
                ))),
        )
    }

    /// A one-line field row (rename, permissions) in the style of the new-folder row.
    fn field_row(
        id: &'static str,
        field: &Field,
        focused: bool,
        cols: usize,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .track_focus(&field.focus)
            // Its editing keys (Select All, clipboard, arrows) belong to the field, not the panel (BUG-057).
            .key_context("TextInput")
            .flex_1()
            .min_w_0()
            .h(px(22.0))
            .px(px(6.0))
            .flex()
            .items_center()
            .rounded(px(size::R_SM))
            .bg(c(color::APP))
            .border_1()
            .border_color(c(if focused {
                color::ACCENT
            } else {
                color::SEPARATOR_STRONG
            }))
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(px(size::UI_SECONDARY))
            .text_color(c(color::TEXT))
            .child(field.text_element(focused, cols))
    }

    fn rename_row(&self, window: &Window, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (_, field) = self.rename.as_ref()?;
        let focused = field.focus.is_focused(window);
        let cols = ((self.width.get() - 120.0) / UI_CHAR_PX).max(8.0) as usize;
        Some(
            div()
                .h(px(BAR_H))
                .flex_none()
                .mx_1()
                .px(px(8.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .border_b_1()
                .border_color(c(color::SEPARATOR))
                .child(icon("file", 16.0, color::TEXT_SECONDARY))
                .child(
                    Self::field_row("files-rename", field, focused, cols)
                        .on_key_down(cx.listener(Self::rename_key))
                        .on_action(cx.listener(|p, _: &crate::Paste, _, cx| {
                            if let (Some((_, f)), Some(text)) = (
                                p.rename.as_mut(),
                                cx.read_from_clipboard().and_then(|i| i.text()),
                            ) {
                                f.insert(text.lines().next().unwrap_or_default());
                                cx.notify();
                            }
                        })),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .gap(px(2.0))
                        .child(keycap("↵"))
                        .child(keycap("esc")),
                ),
        )
    }

    /// One card button: the selected one has a focus ring; a destructive one armed on PROD says what the second press
    /// will do (B3, M7: everything here works from the keyboard too).
    fn card_button(
        &self,
        index: usize,
        action: CardAction,
        label: String,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let selected = self.nav.selected == Some(index);
        let armed = self.nav.armed == Some(action);
        let danger = action.destructive();
        let label = if armed {
            format!("请再次点击，确认在生产环境执行：{label}")
        } else {
            label
        };
        div()
            .id(("card-button", index))
            .h(px(24.0))
            .px(px(10.0))
            .flex_none()
            .flex()
            .items_center()
            .rounded(px(size::R_SM))
            .text_size(px(size::UI_SECONDARY))
            .border_1()
            .border_color(c(if danger {
                color::ERROR
            } else {
                color::SEPARATOR_STRONG
            }))
            .text_color(c(if danger { color::ERROR } else { color::TEXT }))
            .when(armed, |d| {
                d.bg(c(color::ERROR))
                    .text_color(c(color::ON_FILL))
                    .font_weight(FontWeight::SEMIBOLD)
            })
            .when(selected, |d| d.border_2().border_color(c(color::ACCENT)))
            .when(!enabled, |d| d.opacity(0.4))
            .when(enabled, |d| {
                d.cursor_pointer()
                    .hover(|s| s.bg(c(color::HOVER)))
                    .on_click(cx.listener(move |p, _, window, cx| {
                        p.nav.selected = Some(index);
                        p.press(action, window, cx);
                        cx.notify();
                    }))
            })
            .child(label)
    }

    /// The frame shared by confirmation cards: focusable, keyboard-driven, PROD plate when bound to PROD.
    fn card_frame(
        &self,
        id: &'static str,
        border: u32,
        owns: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .when(owns, |d| {
                d.track_focus(&self.nav.focus)
                    .on_key_down(cx.listener(Self::card_key))
            })
            .flex_none()
            .mx_1()
            .px(px(8.0))
            .py(px(6.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .bg(c(color::RAISED))
            .border_1()
            .border_color(c(border).opacity(0.6))
            .rounded(px(size::R_SM))
            .text_size(px(size::UI_SECONDARY))
            .text_color(c(color::TEXT))
    }

    fn card_header(&self, icon_name: &'static str, col: u32, text: String) -> gpui::Div {
        div()
            .flex()
            .gap(px(6.0))
            .items_center()
            .child(icon(icon_name, 14.0, col))
            .when(self.is_prod(), |d| {
                d.child(plate("PROD".into(), color::PROD, true))
            })
            .child(div().flex_1().min_w_0().child(text))
    }

    fn card_hint(&self) -> gpui::Div {
        div()
            .text_size(px(11.0))
            .text_color(c(color::TEXT_TERTIARY))
            .child(card_hint_text(self.is_prod(), self.nav.keys_here))
    }

    fn delete_row(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let d = self.confirm_delete.as_ref()?;
        let full = join_remote(&self.list.path, &d.name).unwrap_or_else(|| d.name.clone());
        let (question, button, ready): (String, String, bool) = match (d.is_dir, d.count) {
            (false, _) => (
                format!("删除 {} 上的文件 {full}？此操作无法撤销。", self.label),
                "删除".into(),
                true,
            ),
            (true, None) => (format!("正在统计 {full} 的内容…"), "删除".into(), false),
            (true, Some((_, true))) => (
                format!(
                    "{full} 包含超过 {} 个项目，请改用终端删除。",
                    myxterm_files::MAX_DELETE_ENTRIES
                ),
                "项目过多".into(),
                false,
            ),
            (true, Some((n, false))) => (
                format!(
                    "删除 {} 上的文件夹 {full} 及其全部内容（递归共 {n} 个项目{}）？此操作无法撤销。",
                    self.label,
                    if n == 1 { "" } else { "s" }
                ),
                format!("删除，包括 {n} 个项目{}", if n == 1 { "" } else { "s" }),
                true,
            ),
        };
        Some(
            self.card_frame(
                "files-delete-card",
                color::ERROR,
                matches!(self.nav.id, Some(CardId::Delete(_))),
                cx,
            )
            .child(self.card_header("status-error", color::ERROR, question))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(6.0))
                    .child(self.card_button(0, CardAction::Cancel, "取消".into(), true, cx))
                    .child(self.card_button(1, CardAction::Delete, button, ready, cx)),
            )
            .child(self.card_hint()),
        )
    }

    fn chmod_confirm_row(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let ch = self.confirm_chmod.as_ref()?;
        let full = join_remote(&self.list.path, &ch.name).unwrap_or_else(|| ch.name.clone());
        let special = ch.new & 0o7000 != 0 && ch.new & 0o7000 != ch.old & 0o7000;
        let question = format!(
            "将 {} 上 {full} 的权限从 {:o}（{}）更改为 {:o}（{}）？{}",
            self.label,
            ch.old,
            perms_label(Some(ch.old)),
            ch.new,
            perms_label(Some(ch.new)),
            if special {
                " 此操作会设置 setuid、setgid 或 sticky 位。"
            } else {
                ""
            }
        );
        Some(
            self.card_frame(
                "files-chmod-card",
                color::WARN,
                self.nav.id == Some(CardId::Chmod),
                cx,
            )
            .child(self.card_header("lock", color::WARN, question))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(6.0))
                    .child(self.card_button(0, CardAction::Cancel, "取消".into(), true, cx))
                    .child(self.card_button(
                        1,
                        CardAction::ChmodApply,
                        format!("更改为 {:o}", ch.new),
                        true,
                        cx,
                    )),
            )
            .child(self.card_hint()),
        )
    }

    fn chmod_row(&self, window: &Window, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let ch = self.chmod.as_ref()?;
        let focused = ch.field.focus.is_focused(window);
        let mut grid = div().flex().flex_col().gap(px(2.0));
        for (row, who) in ["所有者", "用户组", "其他用户"].iter().enumerate() {
            let mut line = div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(div().w(px(48.0)).child(*who));
            for (col, what) in ["read", "write", "run"].iter().enumerate() {
                let bit = 1u32 << (8 - (row * 3 + col));
                let on = ch.mode & bit != 0;
                line = line.child(
                    div()
                        .id(("chmod-bit", row * 3 + col))
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .cursor_pointer()
                        .on_click(cx.listener(move |p, _, _, cx| {
                            p.toggle_bit(bit);
                            cx.notify();
                        }))
                        .child(
                            div()
                                .size(px(12.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(2.0))
                                .border_1()
                                .border_color(c(if on {
                                    color::ACCENT
                                } else {
                                    color::SEPARATOR_STRONG
                                }))
                                .when(on, |d| {
                                    d.bg(c(color::ACCENT)).child(icon(
                                        "check",
                                        10.0,
                                        color::ON_FILL,
                                    ))
                                }),
                        )
                        .child(*what),
                );
            }
            grid = grid.child(line);
        }
        Some(
            div()
                .flex_none()
                .mx_1()
                .px(px(8.0))
                .py(px(6.0))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .border_b_1()
                .border_color(c(color::SEPARATOR))
                .text_size(px(11.0))
                .text_color(c(color::TEXT_SECONDARY))
                .child(format!(
                    "{} 的权限（{}）",
                    ch.name,
                    perms_label(Some(ch.mode))
                ))
                .child(grid)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child("八进制")
                        .child(
                            Self::field_row("files-chmod", &ch.field, focused, 6)
                                .max_w(px(80.0))
                                .font_family(theme::MONO_FONT)
                                .on_key_down(cx.listener(Self::chmod_key)),
                        )
                        .child(text_button("files-chmod-apply", "应用", true).on_click(
                            cx.listener(|p, _, window, cx| {
                                p.apply_chmod(window, cx);
                                cx.notify();
                            }),
                        ))
                        .child(text_button("files-chmod-cancel", "取消", false).on_click(
                            cx.listener(|p, _, window, cx| {
                                p.chmod = None;
                                window.focus(&p.list_focus, cx);
                                cx.notify();
                            }),
                        )),
                ),
        )
    }

    fn new_folder_row(&self, window: &Window, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let field = self.new_folder.as_ref()?;
        let focused = field.focus.is_focused(window);
        let cols = ((self.width.get() - 120.0) / UI_CHAR_PX).max(8.0) as usize;
        Some(
            div()
                .h(px(BAR_H))
                .flex_none()
                .mx_1()
                .px(px(8.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .border_b_1()
                .border_color(c(color::SEPARATOR))
                .child(icon("folder-plus", 16.0, color::TEXT_SECONDARY))
                .child(
                    div()
                        .id("files-new-folder")
                        .track_focus(&field.focus)
                        // Its editing keys (Select All, clipboard, arrows) belong to the field, not the panel (BUG-057).
                        .key_context("TextInput")
                        .on_key_down(cx.listener(Self::folder_key))
                        .on_action(cx.listener(|p, _: &crate::Paste, _, cx| {
                            if let (Some(f), Some(text)) = (
                                p.new_folder.as_mut(),
                                cx.read_from_clipboard().and_then(|i| i.text()),
                            ) {
                                f.insert(text.lines().next().unwrap_or_default());
                                cx.notify();
                            }
                        }))
                        .flex_1()
                        .min_w_0()
                        .h(px(22.0))
                        .px(px(6.0))
                        .flex()
                        .items_center()
                        .rounded(px(size::R_SM))
                        .bg(c(color::APP))
                        .border_1()
                        .border_color(c(if focused {
                            color::ACCENT
                        } else {
                            color::SEPARATOR_STRONG
                        }))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(if field.text.is_empty() && !focused {
                            color::TEXT_TERTIARY
                        } else {
                            color::TEXT
                        }))
                        .child(if field.text.is_empty() && !focused {
                            "文件夹名称".into_any_element()
                        } else {
                            field.text_element(focused, cols)
                        }),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .gap(px(2.0))
                        .child(keycap("↵"))
                        .child(keycap("esc")),
                ),
        )
    }

    /// A centred message for the empty / error / disconnected / waiting states.
    fn state_message(
        icon_name: &'static str,
        icon_col: u32,
        title: String,
        lines: Vec<(String, bool)>,
    ) -> gpui::Div {
        let mut d = div()
            .px(px(20.0))
            .pt(px(28.0))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(6.0))
            .text_size(px(size::UI_SECONDARY))
            .child(icon(icon_name, 24.0, icon_col))
            .child(
                div()
                    .pt(px(2.0))
                    .text_size(px(size::UI_TEXT))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c(color::TEXT))
                    .child(title),
            );
        for (line, mono) in lines {
            d = d.child(
                div()
                    .max_w_full()
                    .text_center()
                    .text_color(c(if mono {
                        color::TEXT_TERTIARY
                    } else {
                        color::TEXT_SECONDARY
                    }))
                    .when(mono, |d| {
                        d.font_family(theme::MONO_FONT).text_size(px(11.0))
                    })
                    .child(line),
            );
        }
        d
    }

    /// SCP mode: the typed path, Download / Upload, and the oldest "replace in place?" question.
    fn scp_body(
        &self,
        reason: &str,
        field_focused: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let ask = self.fc.read(cx).in_place.shown().cloned();
        let waiting = self.fc.read(cx).in_place.len();
        let cols = ((self.width.get().min(420.0) - 60.0) / MONO_CHAR_PX).max(8.0) as usize;
        let mut d = Self::state_message(
            "info",
            color::TEXT_TERTIARY,
            "SCP 模式不支持浏览目录".into(),
            vec![
                (
                    "此设备不支持 SFTP，无法列出文件夹；可通过 SCP 逐个传输文件。"
                        .into(),
                    false,
                ),
                (
                    "输入设备上的路径。“下载”将文件保存到本机“下载”文件夹；“上传”将所选文件发送到指定文件夹。"
                        .into(),
                    false,
                ),
                ("终端连接不受影响。".into(), false),
                (reason.to_string(), true),
            ],
        );
        if let Some(field) = &self.scp_field {
            let empty = field.text.is_empty();
            d = d.child(
                div().pt(px(8.0)).w_full().max_w(px(420.0)).child(
                    div()
                        .id("files-scp-path")
                        .track_focus(&field.focus)
                        // Its editing keys (Select All, clipboard, arrows) belong to the field, not the panel (BUG-057).
                        .key_context("TextInput")
                        .on_key_down(cx.listener(Self::scp_key))
                        .on_action(cx.listener(|p, _: &crate::Paste, _, cx| {
                            if let (Some(f), Some(text)) = (
                                p.scp_field.as_mut(),
                                cx.read_from_clipboard().and_then(|i| i.text()),
                            ) {
                                f.insert(text.lines().next().unwrap_or_default());
                                cx.notify();
                            }
                        }))
                        .on_click(cx.listener(|p, _, window, cx| {
                            if let Some(f) = &p.scp_field {
                                window.focus(&f.focus, cx);
                            }
                            cx.stop_propagation();
                        }))
                        .h(px(24.0))
                        .px(px(6.0))
                        .flex()
                        .items_center()
                        .rounded(px(size::R_SM))
                        .bg(c(color::APP))
                        .border_1()
                        .border_color(c(if field_focused {
                            color::ACCENT
                        } else {
                            color::SEPARATOR_STRONG
                        }))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .font_family(theme::MONO_FONT)
                        .text_size(px(size::UI_SECONDARY))
                        .cursor_text()
                        .map(|d| {
                            if empty && !field_focused {
                                d.text_color(c(color::TEXT_TERTIARY))
                                    .child("/path/on/device or flash:/image.bin")
                            } else {
                                d.text_color(c(color::TEXT))
                                    .child(field.text_element(field_focused, cols))
                            }
                        }),
                ),
            );
        }
        d = d.child(
            div()
                .pt(px(6.0))
                .flex()
                .gap(px(6.0))
                .child(
                    text_button("files-scp-download", "下载", true)
                        .tooltip(tip("将指定文件下载到本机“下载”文件夹", &["↵"]))
                        .on_click(cx.listener(|p, _, _, cx| p.scp_download(cx))),
                )
                .child(
                    text_button("files-scp-upload", "上传文件…", false)
                        .tooltip(tip("将所选文件发送到指定文件夹", &[]))
                        .on_click(cx.listener(|p, _, _, cx| p.scp_upload(cx))),
                ),
        );
        if let Some(ask) = ask {
            let ask_id = ask.id;
            // No default button (UI_SPEC §5): replacing in place destroys the old file if the upload is interrupted.
            let mut lines = vec![(ask.target.clone(), true), (ask.reason.clone(), false)];
            if waiting > 1 {
                lines.push((format!("另有 {} 个上传任务等待处理。", waiting - 1), false));
            }
            d = d.child(
                div()
                    .mt(px(12.0))
                    .p(px(10.0))
                    .w_full()
                    .max_w(px(420.0))
                    .rounded(px(size::R_SM))
                    .border_1()
                    .border_color(c(color::WARN))
                    .bg(c(color::RAISED))
                    .flex()
                    .flex_col()
                    .items_center()
                    .child(
                        Self::state_message(
                            "warning",
                            color::WARN,
                            format!("替换 {}（位于 {}）？", ask.name, self.label),
                            lines,
                        )
                        .pt(px(0.0)),
                    )
                    .child(
                        div()
                            .pt(px(8.0))
                            .flex()
                            .gap(px(6.0))
                            .child(
                                text_button("files-scp-replace", "直接替换", false).on_click(
                                    cx.listener(move |p, _, _, cx| {
                                        p.fc.update(cx, |c, cx| c.replace_in_place(ask_id, cx));
                                    }),
                                ),
                            )
                            .child(
                                text_button("files-scp-keep", "保留现有文件", false).on_click(
                                    cx.listener(move |p, _, _, cx| {
                                        p.fc.update(cx, |c, cx| c.keep_in_place(ask_id, cx));
                                    }),
                                ),
                            ),
                    ),
            );
        }
        d.into_any_element()
    }

    fn scp_typed(&self) -> String {
        self.scp_field
            .as_ref()
            .map(|f| f.text.trim().to_string())
            .unwrap_or_default()
    }

    /// SCP mode: downloads the typed remote file into Downloads.
    fn scp_download(&mut self, cx: &mut Context<Self>) {
        let remote = self.scp_typed();
        if remote.is_empty() || remote.ends_with('/') || remote.ends_with(':') {
            self.notice = Some("输入设备上要下载的文件路径。".into());
            cx.notify();
            return;
        }
        let name = remote
            .rsplit(['/', ':'])
            .next()
            .unwrap_or(&remote)
            .to_string();
        self.notice = None;
        self.start_download(remote, name, 0, cx);
        cx.notify();
    }

    /// SCP mode: picks local files and uploads them into the typed remote folder.
    fn scp_upload(&mut self, cx: &mut Context<Self>) {
        let remote_dir = self.scp_typed();
        if remote_dir.is_empty() {
            self.notice = Some("输入设备上用于接收上传的文件夹，例如 /tmp 或 flash:。".into());
            cx.notify();
            return;
        }
        self.notice = None;
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("上传".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let _ = this.update(cx, |p, cx| {
                p.upload_paths(paths, remote_dir, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn scp_key(&mut self, ev: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.scp_field.as_mut() else {
            return;
        };
        match field.edit_key(ev, cx) {
            FieldKey::Ignored => return,
            FieldKey::Edited => {}
            FieldKey::Cancel => field.set_text(String::new()),
            FieldKey::Submit => self.scp_download(cx),
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn body(&self, focused: bool, scp_focused: bool, cx: &mut Context<Self>) -> gpui::AnyElement {
        match &self.conn {
            Conn::Scp(reason) => self.scp_body(reason, scp_focused, cx),
            Conn::Starting | Conn::Waiting => Self::state_message(
                "server",
                color::TEXT_TERTIARY,
                "等待终端完成登录".into(),
                vec![("文件面板复用当前连接，无需再次登录。".into(), false)],
            )
            .into_any_element(),
            Conn::Unavailable(reason) => {
                let can_retry = self.fc.read(cx).can_reconnect();
                Self::state_message(
                    "disconnected",
                    color::TEXT_TERTIARY,
                    "文件连接已断开".into(),
                    vec![
                        (reason.clone(), false),
                        ("终端连接不受影响。".into(), false),
                    ],
                )
                .when(can_retry, |d| {
                    d.child(
                        div().pt(px(8.0)).child(
                            text_button("files-reconnect", "重新连接", true)
                                .tooltip(tip("复用终端的登录状态，无需再次登录", &[]))
                                .on_click(cx.listener(|p, _, _, cx| {
                                    p.reconnect(cx);
                                    cx.notify();
                                })),
                        ),
                    )
                })
                .into_any_element()
            }
            Conn::NoSftp(_) => Self::state_message(
                "info",
                color::TEXT_TERTIARY,
                "此设备不支持 SFTP".into(),
                vec![
                    (
                        "此设备不提供文件传输服务，交换机、路由器及防火墙等设备通常如此。".into(),
                        false,
                    ),
                    ("终端仍可正常使用。".into(), false),
                ],
            )
            .child(
                div().pt(px(8.0)).child(
                    text_button("files-retry", "重试", false)
                        .tooltip(tip("使用当前连接重新请求服务器的 SFTP 服务", &[]))
                        .on_click(cx.listener(|p, _, _, cx| {
                            p.reconnect(cx);
                            cx.notify();
                        })),
                ),
            )
            .into_any_element(),
            Conn::Unsupported(reason) => Self::state_message(
                "info",
                color::TEXT_TERTIARY,
                "此标签页暂时无法使用文件功能".into(),
                vec![(reason.clone(), false)],
            )
            .into_any_element(),
            Conn::Ready => {
                if let Some((path, message)) = &self.error {
                    let denied = message.to_lowercase().contains("permission");
                    let has_listing = !self.list.path.is_empty();
                    let retry = path.clone();
                    let parent = parent_remote(path);
                    Self::state_message(
                        if denied { "lock" } else { "status-error" },
                        if denied { color::WARN } else { color::ERROR },
                        if denied {
                            "Permission denied".into()
                        } else {
                            "无法打开此文件夹".into()
                        },
                        vec![(path.clone(), true), (message.clone(), false)],
                    )
                    .child(
                        div()
                            .pt(px(8.0))
                            .flex()
                            .gap(px(8.0))
                            .child(
                                text_button("files-retry", "重试", true).on_click(cx.listener(
                                    move |p, _, _, cx| {
                                        p.navigate(retry.clone(), Pending::Browse, cx);
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(if has_listing {
                                text_button("files-back", "返回", false).on_click(cx.listener(
                                    |p, _, _, cx| {
                                        p.error = None;
                                        cx.notify();
                                    },
                                ))
                            } else {
                                text_button("files-parent", "打开上级目录", false).on_click(
                                    cx.listener(move |p, _, _, cx| {
                                        p.navigate(parent.clone(), Pending::Browse, cx);
                                        cx.notify();
                                    }),
                                )
                            }),
                    )
                    .into_any_element()
                } else if self.list.view.is_empty() && !self.list.path.is_empty() && !self.loading {
                    let mut lines = vec![("将文件拖到此处以上传。".to_string(), false)];
                    if self.list.hidden_count > 0 && !self.list.show_hidden {
                        lines.insert(
                            0,
                            (
                                format!(
                                    "{} 个隐藏项目{}",
                                    self.list.hidden_count,
                                    if self.list.hidden_count == 1 { "" } else { "s" }
                                ),
                                false,
                            ),
                        );
                    }
                    let show = self.list.hidden_count > 0 && !self.list.show_hidden;
                    let message = Self::state_message(
                        "folder",
                        color::TEXT_TERTIARY,
                        "此文件夹为空".into(),
                        lines,
                    )
                    .when(show, |d| {
                        d.child(div().pt(px(8.0)).child(
                            text_button("files-show-hidden", "显示隐藏文件", false).on_click(
                                cx.listener(|p, _, _, cx| {
                                    p.list.toggle_hidden();
                                    cx.notify();
                                }),
                            ),
                        ))
                    })
                    .into_any_element();
                    self.list.empty_with_parent_row(
                        "files-list",
                        Side::Remote,
                        focused,
                        self.width.get(),
                        message,
                        cx,
                    )
                } else {
                    self.list.list_element(
                        "files-list",
                        Side::Remote,
                        focused,
                        self.width.get(),
                        cx,
                    )
                }
            }
        }
    }

    fn footer(&self) -> impl IntoElement {
        let ready = self.conn == Conn::Ready && !self.list.path.is_empty();
        let n = self.list.view.len();
        let left = if !ready {
            String::new()
        } else if self.list.hidden_count > 0 && !self.list.show_hidden {
            format!("{n} 个项目 · 隐藏 {} 个", self.list.hidden_count)
        } else {
            format!("{n} 个项目")
        };
        let right = if self.loading {
            "正在加载…".to_string()
        } else {
            self.list
                .selected_entry()
                .filter(|e| !e.is_dir)
                .map(|e| human_size(e.size))
                .unwrap_or_default()
        };
        div()
            .h(px(FOOTER_H))
            .flex_none()
            .px(px(10.0))
            .flex()
            .items_center()
            .justify_between()
            .border_t_1()
            .border_color(c(color::SEPARATOR))
            .text_size(px(11.0))
            .text_color(c(color::TEXT_TERTIARY))
            .child(left)
            .child(div().font_family(theme::MONO_FONT).child(right))
    }

    /// The inline question for the oldest conflict: what exists where (size and date on both sides), the four answers
    /// and "apply to all" for the rest of the batch. Nothing is replaced until a button is pressed.
    fn conflict_card(
        &self,
        tm: &TransferModel,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let card: &ConflictCard = tm.conflicts.first()?;
        let id = card.id;
        let rest = tm.batch_rest(card);
        let lines = conflict_lines(card, &self.label, now_secs());
        let renamed = myxterm_files::numbered(&card.name, 1);
        let owns = self.nav.id == Some(CardId::Conflict(id));
        let mut d = div()
            .id("conflict-card")
            .when(owns, |d| {
                d.track_focus(&self.nav.focus)
                    .on_key_down(cx.listener(Self::card_key))
            })
            .mx(px(6.0))
            .my(px(4.0))
            .px(px(8.0))
            .py(px(6.0))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .rounded(px(size::R_SM))
            .bg(c(color::RAISED))
            .border_1()
            .border_color(c(color::WARN).opacity(0.6))
            .text_size(px(size::UI_SECONDARY))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(icon("status-error", 14.0, color::WARN))
                    .when(self.is_prod(), |d| {
                        d.child(plate("PROD".into(), color::PROD, true))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(c(color::TEXT))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(lines.headline),
                    ),
            )
            .child(
                // Where it goes, whole or shortened in the folder part only (the name always shows; a name wider
                // than the dock wraps rather than hides). The full path is in the tooltip.
                div()
                    .id("conflict-target")
                    .font_family(theme::MONO_FONT)
                    .text_size(px(11.0))
                    .text_color(c(color::TEXT_TERTIARY))
                    .tooltip(tip(display_name(&card.target).into_owned(), &[]))
                    .child(conflict_target_line(card, card_path_cols(self.width.get()))),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(c(color::TEXT_SECONDARY))
                    .child(lines.existing),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(c(color::TEXT_SECONDARY))
                    .child(lines.incoming),
            )
            .child(
                div()
                    .pt(px(2.0))
                    .flex()
                    .flex_wrap()
                    .gap(px(6.0))
                    .child(
                        self.card_button(0, CardAction::Skip, "跳过".into(), owns, cx)
                            .tooltip(tip("保留现有文件，不进行写入（Esc）", &[])),
                    )
                    .child(
                        self.card_button(1, CardAction::Rename, "重命名".into(), owns, cx)
                            .tooltip(tip(
                                format!("保留两者，将新文件保存为“{renamed}”或下一个可用名称"),
                                &[],
                            )),
                    )
                    .child(
                        self.card_button(2, CardAction::NewerOnly, "仅更新的文件".into(), owns, cx)
                            .tooltip(tip("仅在新文件较新时替换，否则跳过", &[])),
                    )
                    .child(
                        self.card_button(3, CardAction::Overwrite, "覆盖".into(), owns, cx)
                            .tooltip(tip(
                                format!(
                                    "替换 {}（仅替换此处显示的版本）",
                                    display_name(&card.target)
                                ),
                                &[],
                            )),
                    ),
            )
            .when(owns, |d| d.child(self.card_hint()));
        if rest > 0 {
            let on = tm.apply_all;
            d = d.child(
                div()
                    .id("conflict-apply-all")
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .cursor_pointer()
                    .text_size(px(11.0))
                    .text_color(c(color::TEXT_SECONDARY))
                    .on_click(cx.listener(|p, _, _, cx| {
                        p.fc.update(cx, |c, cx| c.toggle_apply_all(cx));
                    }))
                    .child(
                        div()
                            .size(px(12.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(2.0))
                            .border_1()
                            .border_color(c(if on {
                                color::ACCENT
                            } else {
                                color::SEPARATOR_STRONG
                            }))
                            .when(on, |d| d.bg(c(color::ACCENT)))
                            .when(on, |d| d.child(icon("check", 10.0, color::ON_FILL))),
                    )
                    .child(if self.is_prod() {
                        format!("应用于本批次其余 {rest} 项（A）；生产环境仍会逐次确认覆盖")
                    } else {
                        format!("应用于本批次其余 {rest} 项（A；新批次会再次确认）")
                    }),
            );
        }
        if tm.conflicts.len() > 1 {
            d = d.child(
                div()
                    .text_size(px(11.0))
                    .text_color(c(color::TEXT_TERTIARY))
                    .child(format!("另有 {} 项等待处理", tm.conflicts.len() - 1)),
            );
        }
        Some(d)
    }

    fn transfers(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        // A snapshot of the shared queue (bounded: queue cap, 50 history rows), so listeners can borrow `cx`.
        let tm = self.fc.read(cx).transfers.clone();
        if tm.active.is_empty() && tm.history.is_empty() {
            return None;
        }
        let mut list = div().flex().flex_col();
        if let Some(card) = self.conflict_card(&tm, cx) {
            list = list.child(card);
        }
        for t in &tm.active {
            let id = t.id;
            let frac = if t.total > 0 {
                (t.done as f32 / t.total as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let bytes = match t.folder {
                Some((done, seen)) => format!("{done} / {seen}+ 个文件"),
                None if t.done == 0 && t.total == 0 => "queued".to_string(),
                None => format!("{} / {}", human_size(t.done), human_size(t.total)),
            };
            list = list.child(
                div()
                    .px(px(10.0))
                    .py(px(4.0))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(icon(
                                if t.upload { "arrow-up" } else { "arrow-down" },
                                14.0,
                                color::TEXT_SECONDARY,
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(size::UI_SECONDARY))
                                    .text_color(c(color::TEXT))
                                    .child(t.name.clone()),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .font_family(theme::MONO_FONT)
                                    .text_size(px(11.0))
                                    .text_color(c(color::TEXT_SECONDARY))
                                    .child(bytes),
                            )
                            .child(
                                div()
                                    .id(("cancel-transfer", id as usize))
                                    .size(px(20.0))
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(size::R_SM))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(c(color::HOVER)))
                                    .tooltip(tip("取消传输", &[]))
                                    .on_click(cx.listener(move |p, _, _, cx| {
                                        p.cancel_transfer(id, cx);
                                        cx.notify();
                                    }))
                                    .child(icon("close", 12.0, color::TEXT_SECONDARY)),
                            ),
                    )
                    .child(
                        div()
                            .h(px(2.0))
                            .w_full()
                            .rounded(px(1.0))
                            .bg(c(color::SEPARATOR))
                            .child(
                                div()
                                    .h_full()
                                    .w(relative(frac))
                                    .rounded(px(1.0))
                                    .bg(c(color::ACCENT)),
                            ),
                    ),
            );
        }
        for (i, f) in tm.history.iter().enumerate() {
            let (icon_name, icon_col, detail) = match &f.outcome {
                Outcome::Done(at, check) => ("status-ok", color::OK, format!("{check} · {at}")),
                Outcome::Folder(at, line, complete) => (
                    if *complete {
                        "status-ok"
                    } else {
                        "status-error"
                    },
                    if *complete { color::OK } else { color::WARN },
                    format!("{line} · {at}"),
                ),
                Outcome::Failed(m) => ("status-error", color::ERROR, m.clone()),
                Outcome::Skipped(why) => ("info", color::TEXT_TERTIARY, format!("已跳过：{why}")),
                Outcome::Cancelled => ("close", color::TEXT_TERTIARY, "cancelled".to_string()),
            };
            let reveal = match &f.outcome {
                Outcome::Done(at, _) | Outcome::Folder(at, ..) if !f.upload => {
                    Some(PathBuf::from(at))
                }
                _ => None,
            };
            let full = format!("{}: {detail}", f.name);
            list = list.child(
                div()
                    .id(("transfer-done", i))
                    .h(px(22.0))
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(11.0))
                    .tooltip(tip(
                        if reveal.is_some() {
                            format!("{full} — 点击以在文件管理器中打开")
                        } else {
                            full
                        },
                        &[],
                    ))
                    .when_some(reveal, |d, path| {
                        d.cursor_pointer()
                            .hover(|s| s.bg(c(color::HOVER)))
                            .on_click(cx.listener(move |_, _, _, cx| cx.reveal_path(&path)))
                    })
                    .child(icon(icon_name, 14.0, icon_col))
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(140.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_color(c(color::TEXT_SECONDARY))
                            .child(f.name.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_color(c(color::TEXT_TERTIARY))
                            .child(detail),
                    ),
            );
        }
        let active = tm.active.len();
        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .border_t_1()
                .border_color(c(color::SEPARATOR))
                .bg(c(color::SURFACE))
                .child(
                    div()
                        .h(px(FOOTER_H))
                        .px(px(10.0))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(px(10.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c(color::TEXT_TERTIARY))
                        .child("TRANSFERS")
                        .when(active > 0, |d| d.child(format!("正在传输 {active} 项")))
                        .child(div().flex_1())
                        .when(!tm.history.is_empty(), |d| {
                            d.child(
                                div()
                                    .id("transfers-clear")
                                    .px(px(6.0))
                                    .rounded(px(size::R_SM))
                                    .cursor_pointer()
                                    .font_weight(FontWeight::NORMAL)
                                    .text_size(px(11.0))
                                    .hover(|s| s.bg(c(color::HOVER)).text_color(c(color::TEXT)))
                                    .on_click(cx.listener(|p, _, _, cx| {
                                        p.fc.update(cx, |c, cx| c.clear_history(cx));
                                    }))
                                    .child("清空"),
                            )
                        }),
                )
                .child(
                    div()
                        .id("transfers-list")
                        .max_h(px(150.0))
                        .overflow_y_scroll()
                        .pb(px(4.0))
                        .child(list),
                ),
        )
    }
}

impl Render for FilesPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_card(window, cx);
        let ready = self.conn == Conn::Ready;
        let width = self.width.clone();
        let entity = cx.entity().downgrade();
        let list_focused = self.list_focus.is_focused(window);
        let scp_focused = self
            .scp_field
            .as_ref()
            .is_some_and(|f| f.focus.is_focused(window));
        let current = self.list.path.clone();
        let show_list_chrome = ready && self.error.is_none();
        div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(c(color::SURFACE))
            .font_family(theme::UI_FONT)
            .text_size(px(size::UI_TEXT))
            // Measures the dock once per layout change (no per-frame work when the width is stable).
            .child(
                div().absolute().top_0().left_0().size_full().child(
                    canvas(
                        move |bounds, _, cx| {
                            let w = f32::from(bounds.size.width);
                            if (w - width.get()).abs() > 0.5 {
                                width.set(w);
                                let _ = entity.update(cx, |_, cx| cx.notify());
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .size_full(),
                ),
            )
            .child(self.binding_header(cx))
            .child(self.toolbar(cx))
            .child(self.path_row(window, cx))
            .children(self.notice_row(cx))
            .children(self.new_folder_row(window, cx))
            .children(self.rename_row(window, cx))
            .children(self.delete_row(cx))
            .children(self.chmod_confirm_row(cx))
            .children(self.chmod_row(window, cx))
            .children(self.hop_row())
            .when(show_list_chrome, |d| {
                d.child(self.list.column_headers(
                    Side::Remote,
                    Columns::for_width(self.width.get()),
                    cx,
                ))
            })
            .child(
                div()
                    .id("files-list-area")
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .pt(px(2.0))
                    .track_focus(&self.list_focus)
                    .key_context("FilesList")
                    .on_key_down(cx.listener(Self::list_key))
                    .on_action(cx.listener(|p, _: &crate::Copy, _, cx| p.copy_path(cx)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|p, _: &MouseDownEvent, window, cx| {
                            window.focus(&p.list_focus, cx);
                            cx.notify();
                        }),
                    )
                    .when(ready, |d| {
                        d.drag_over::<ExternalPaths>(|s, _, _, _| {
                            s.border_1()
                                .border_dashed()
                                .border_color(c(color::ACCENT))
                                .bg(c(color::SELECTED).opacity(0.35))
                        })
                        .on_drop(cx.listener(
                            move |p, paths: &ExternalPaths, window, cx| {
                                // A drop is the user's action here: its questions may take the keyboard (S8.05).
                                window.focus(&p.list_focus, cx);
                                p.upload_paths(paths.paths().to_vec(), current.clone(), cx);
                                cx.notify();
                            },
                        ))
                    })
                    .when(list_focused, |d| {
                        d.border_t_1().border_color(c(color::ACCENT).opacity(0.5))
                    })
                    // A stale listing stays readable while the next one loads.
                    .when(self.loading, |d| d.opacity(0.6))
                    .child(self.body(list_focused, scp_focused, cx)),
            )
            .child(self.footer())
            .children(self.transfers(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_list::{Sort, SortKey, build_view, civil_from_days};
    use myxterm_files::FileEntry;

    /// A keystroke from its `combo` form ("ctrl-a", "cmd-shift-left", "x"); a plain printable key types itself.
    fn stroke(combo: &str) -> gpui::Keystroke {
        let mut modifiers = Modifiers::default();
        let mut parts: Vec<&str> = combo.split('-').collect();
        let key = parts.pop().unwrap_or_default();
        for m in parts {
            match m {
                "ctrl" => modifiers.control = true,
                "alt" => modifiers.alt = true,
                "cmd" => modifiers.platform = true,
                "shift" => modifiers.shift = true,
                other => panic!("modifier {other}"),
            }
        }
        let typed = key.chars().count() == 1 && !modifiers.control && !modifiers.platform;
        gpui::Keystroke {
            modifiers,
            key: key.into(),
            key_char: typed.then(|| key.to_string()),
        }
    }

    /// BUG-057: F2, then Select All (⌘A / Ctrl+A), then typing replaces the old name instead of appending to it.
    #[test]
    fn select_all_then_typing_replaces_the_name() {
        let mut f = LineEdit::new("report.txt".into());
        f.caret = "report".len(); // F2 puts the caret before the extension
        assert_eq!(f.key(&stroke(keys::SELECT_ALL)), FieldKey::Edited);
        assert!(f.all_selected());
        assert_eq!(
            f.display(true, 40),
            "report.txt",
            "no caret while all is selected"
        );
        f.key(&stroke("n"));
        f.key(&stroke("e"));
        f.key(&stroke("w"));
        assert_eq!(f.text, "new");
        assert!(!f.all_selected());

        // Backspace / Delete clear a selection; a paste replaces it.
        for clear in ["backspace", "delete"] {
            let mut f = LineEdit::new("old-name".into());
            f.key(&stroke(keys::SELECT_ALL));
            f.key(&stroke(clear));
            assert_eq!((f.text.as_str(), f.caret), ("", 0), "{clear}");
        }
        let mut f = LineEdit::new("old-name".into());
        f.key(&stroke(keys::SELECT_ALL));
        f.insert("pasted");
        assert_eq!(f.text, "pasted");
    }

    #[test]
    fn caret_keys_end_the_selection_at_its_edges() {
        for (key, caret) in [
            ("left", 0),
            ("home", 0),
            ("up", 0),
            ("right", 8),
            ("end", 8),
        ] {
            let mut f = LineEdit::new("old-name".into());
            f.key(&stroke(keys::SELECT_ALL));
            assert_eq!(f.key(&stroke(key)), FieldKey::Edited);
            assert!(!f.all_selected(), "{key}");
            assert_eq!(f.caret, caret, "{key}");
            f.key(&stroke("x"));
            assert_eq!(f.text.len(), 9, "{key}: typing inserts, nothing replaced");
        }
        // Enter and Escape still submit and cancel with everything selected.
        let mut f = LineEdit::new("a".into());
        f.key(&stroke(keys::SELECT_ALL));
        assert_eq!(f.key(&stroke("enter")), FieldKey::Submit);
        assert_eq!(f.key(&stroke("escape")), FieldKey::Cancel);
    }

    #[test]
    fn copy_and_cut_take_the_selection_only() {
        let mut f = LineEdit::new("name.log".into());
        assert_eq!(
            f.take_selection(false),
            None,
            "nothing selected, nothing copied"
        );
        f.key(&stroke(keys::SELECT_ALL));
        assert_eq!(f.take_selection(false).as_deref(), Some("name.log"));
        assert_eq!(f.text, "name.log", "copy keeps the text");
        assert_eq!(f.take_selection(true).as_deref(), Some("name.log"));
        assert_eq!(f.text, "", "cut removes it");
        let mut empty = LineEdit::new(String::new());
        empty.key(&stroke(keys::SELECT_ALL));
        assert!(!empty.all_selected());
        assert_eq!(empty.take_selection(false), None);
    }

    /// The clipboard keys of a field per platform; the panel's own list keys never collide with them.
    #[test]
    fn field_clipboard_keys() {
        let (copy, cut, paste) = if cfg!(target_os = "macos") {
            ("cmd-c", "cmd-x", "cmd-v")
        } else {
            ("ctrl-c", "ctrl-x", "ctrl-v")
        };
        assert_eq!(clip_for(copy), Some(Clip::Copy));
        assert_eq!(clip_for(cut), Some(Clip::Cut));
        assert_eq!(clip_for(paste), Some(Clip::Paste));
        assert_eq!(clip_for(&combo(&stroke(paste))), Some(Clip::Paste));
        if !cfg!(target_os = "macos") {
            assert_eq!(clip_for("shift-insert"), Some(Clip::Paste));
            assert_eq!(clip_for("ctrl-insert"), Some(Clip::Copy));
            assert_eq!(clip_for("shift-delete"), Some(Clip::Cut));
        }
        assert_eq!(clip_for(keys::SELECT_ALL), None);
        assert_eq!(clip_for("x"), None);
        // A clipboard chord never types its letter into the field.
        let mut f = LineEdit::new("a".into());
        assert_eq!(f.key(&stroke(copy)), FieldKey::Ignored);
        assert_eq!(f.text, "a");
    }

    fn entry(name: &str, is_dir: bool, size: u64, mtime: u32) -> FileEntry {
        FileEntry {
            name: name.into(),
            is_dir,
            is_symlink: false,
            size,
            mtime: Some(mtime),
            permissions: Some(0o644),
        }
    }

    fn names(entries: &[FileEntry], view: &[usize]) -> Vec<String> {
        view.iter().map(|&i| entries[i].name.clone()).collect()
    }

    #[test]
    fn view_puts_folders_first_and_sorts_by_each_column() {
        let e = vec![
            entry("b.log", false, 300, 10),
            entry("Zeta", true, 0, 50),
            entry("a.txt", false, 100, 30),
            entry(".hidden", false, 999, 99),
            entry("alpha", true, 0, 20),
            entry("C.bin", false, 200, 20),
        ];
        let by = |key, ascending, hidden| {
            let (v, h) = build_view(&e, hidden, Sort { key, ascending });
            (names(&e, &v), h)
        };
        assert_eq!(
            by(SortKey::Name, true, false),
            (
                vec!["alpha", "Zeta", "a.txt", "b.log", "C.bin"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                1
            )
        );
        assert_eq!(
            by(SortKey::Name, false, false).0,
            vec!["Zeta", "alpha", "C.bin", "b.log", "a.txt"]
        );
        assert_eq!(
            by(SortKey::Size, false, false).0,
            vec!["Zeta", "alpha", "b.log", "C.bin", "a.txt"],
            "folders stay first; sizes biggest first"
        );
        assert_eq!(
            by(SortKey::Modified, false, true).0,
            vec!["Zeta", "alpha", ".hidden", "a.txt", "C.bin", "b.log"]
        );
        assert_eq!(by(SortKey::Name, true, true).1, 0);
    }

    #[test]
    fn sizes_are_short_and_human() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(1023), "1023 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(4300), "4.2 KB");
        assert_eq!(human_size(187 << 20), "187 MB");
        assert_eq!(human_size(64 << 20), "64 MB");
        assert_eq!(human_size((13 << 30) / 10), "1.3 GB");
    }

    #[test]
    fn modified_is_relative_within_a_week_then_a_date() {
        let now = 1_764_000_000; // 2025-11-24
        assert_eq!(modified_label(Some(now as u32), now), "now");
        assert_eq!(modified_label(Some((now - 125) as u32), now), "2 min");
        assert_eq!(modified_label(Some((now - 3 * 3600) as u32), now), "3 h");
        assert_eq!(modified_label(Some((now - 6 * 86_400) as u32), now), "6 d");
        assert_eq!(modified_label(Some(1_700_000_000), now), "Nov 2023");
        assert_eq!(modified_label(Some(0), now), "Jan 1970");
        assert_eq!(
            modified_label(Some(1_750_000_000), now),
            "Jun 15",
            "same year: month and day"
        );
        assert_eq!(
            modified_label(Some((now + 86_400) as u32), now),
            "Nov 25",
            "future (clock skew) shows the date"
        );
        assert_eq!(modified_label(None, now), "");
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
    }

    #[test]
    fn permissions_render_like_ls() {
        assert_eq!(perms_label(Some(0o755)), "rwxr-xr-x");
        assert_eq!(perms_label(Some(0o100_644)), "rw-r--r--");
        assert_eq!(perms_label(Some(0o4755)), "rwsr-xr-x");
        assert_eq!(perms_label(Some(0o2750)), "rwxr-s---");
        assert_eq!(perms_label(Some(0o1777)), "rwxrwxrwt");
        assert_eq!(perms_label(Some(0o1666)), "rw-rw-rwT");
        assert_eq!(perms_label(None), "");
    }

    #[test]
    fn middle_ellipsis_keeps_both_ends_and_the_extension() {
        assert_eq!(middle_ellipsis("short.txt", 20), None);
        let s = middle_ellipsis("very_long_report_for_2026.tar.gz", 18).expect("shortened");
        assert_eq!(s.width(), 18);
        assert!(
            s.starts_with("very_lon") && s.ends_with(".tar.gz") && s.contains('…'),
            "{s}"
        );
        let wide = middle_ellipsis("日本語のとても長いファイル名.txt", 12).expect("shortened");
        assert!(wide.width() <= 12 && wide.ends_with(".txt"), "{wide}");
    }

    #[test]
    fn breadcrumbs_collapse_the_middle_and_keep_the_last() {
        let all = crumbs("/var/log/nginx");
        assert_eq!(
            all.iter().map(|c| c.1.as_str()).collect::<Vec<_>>(),
            vec!["/", "/var", "/var/log", "/var/log/nginx"]
        );
        assert_eq!(fit_crumbs(&all, 1000.0), (1, false));
        let deep = crumbs("/srv/data/projects/customer-a/releases/2026/november/build-42");
        let (start, collapsed) = fit_crumbs(&deep, 260.0);
        assert!(collapsed && start > 1 && start < deep.len());
        let (start, _) = fit_crumbs(&deep, 10.0);
        assert_eq!(start, deep.len() - 1, "the last segment is always shown");
        assert_eq!(crumbs("/"), vec![("/".to_string(), "/".to_string())]);
    }

    #[test]
    fn typed_paths_resolve_against_home_and_current() {
        assert_eq!(
            resolve_typed_path("/etc", "/home/u", "/home/u").as_deref(),
            Some("/etc")
        );
        assert_eq!(
            resolve_typed_path("~", "/tmp", "/home/u").as_deref(),
            Some("/home/u")
        );
        assert_eq!(
            resolve_typed_path("~/logs", "/tmp", "/home/u/").as_deref(),
            Some("/home/u/logs")
        );
        assert_eq!(
            resolve_typed_path("sub", "/", "/home/u").as_deref(),
            Some("/sub")
        );
        assert_eq!(resolve_typed_path("", "/", "/"), None);
        assert_eq!(resolve_typed_path("a\0b", "/", "/"), None);
    }

    #[test]
    fn platform_shortcuts_match_their_keystrokes() {
        for k in [
            keys::PARENT,
            keys::OPEN,
            keys::REFRESH,
            keys::EDIT_PATH,
            keys::NEW_FOLDER,
            keys::TOGGLE_HIDDEN,
            "enter",
            "f5",
            "backspace",
        ] {
            let ks = gpui::Keystroke::parse(k).expect("parse");
            assert_eq!(combo(&ks), k);
        }
        if cfg!(target_os = "macos") {
            assert_eq!(keys::PARENT, "cmd-up");
        } else {
            assert_eq!((keys::PARENT, keys::REFRESH), ("alt-up", "ctrl-r"));
        }
    }

    #[test]
    fn caret_window_keeps_the_caret_visible() {
        let text = "/very/long/path/that/does/not/fit";
        assert_eq!(
            caret_display(text, 5, true, 80),
            "/very▏/long/path/that/does/not/fit"
        );
        assert_eq!(caret_display(text, 5, false, 80), text);
        let shown = caret_display(text, text.len(), true, 12);
        assert_eq!(shown, "…es/not/fit▏");
        assert_eq!(shown.width(), 12);
        assert_eq!(tail_cols("abcdef", 3), "def");
    }

    #[test]
    fn terminal_folder_is_used_only_on_the_bound_host() {
        let wd = |host: &str, path: &str| WorkingDir {
            host: host.into(),
            path: path.into(),
        };
        let bound = vec!["10.0.0.5".to_string()];
        assert_eq!(term_folder(None, &bound), TermFolder::Unknown);
        // Connected by IP: the shell's name only matches once `hostname` on the server is known.
        let here = wd("web01", "/var/log");
        assert_eq!(
            term_folder(Some(&here), &bound),
            TermFolder::Elsewhere("web01")
        );
        let bound = vec!["10.0.0.5".to_string(), "web01".to_string()];
        assert_eq!(
            term_folder(Some(&here), &bound),
            TermFolder::Here("/var/log")
        );
        // A nested ssh to another machine is never followed.
        let nested = wd("db02", "/root");
        assert_eq!(
            term_folder(Some(&nested), &bound),
            TermFolder::Elsewhere("db02")
        );
        let anonymous = wd("", "/tmp");
        assert_eq!(
            term_folder(Some(&anonymous), &bound),
            TermFolder::Elsewhere("")
        );
    }

    #[test]
    fn the_servers_own_hostname_replaces_a_typed_alias() {
        // Design review R1 M5: after `hostname` answers, an alias like "web01" no longer matches a nested web01.dev shell.
        assert_eq!(
            bound_after_hostname("web01", "web01.prod.example".into()),
            vec!["web01.prod.example".to_string()]
        );
        // An IP the user connected to stays valid next to the server's name.
        assert_eq!(
            bound_after_hostname("10.0.0.5", "web01".into()),
            vec!["web01".to_string(), "10.0.0.5".to_string()]
        );
        assert_eq!(
            bound_after_hostname("::1", "box".into()),
            vec!["box".to_string(), "::1".to_string()]
        );
        let bound = bound_after_hostname("10.0.0.5", "web01".into());
        let short = WorkingDir {
            host: "10".into(),
            path: "/x".into(),
        };
        assert_eq!(
            term_folder(Some(&short), &bound),
            TermFolder::Elsewhere("10")
        );
    }

    #[test]
    fn cards_are_keyboard_operable_with_a_safe_default() {
        // Tab / arrows move, Enter / Space press, Escape cancels, A toggles apply-to-all.
        assert_eq!(nav_key("tab", false), NavKey::Move(1));
        assert_eq!(nav_key("tab", true), NavKey::Move(-1));
        assert_eq!(nav_key("right", false), NavKey::Move(1));
        assert_eq!(nav_key("left", false), NavKey::Move(-1));
        assert_eq!(nav_key("enter", false), NavKey::Press);
        assert_eq!(nav_key("space", false), NavKey::Press);
        assert_eq!(nav_key("escape", false), NavKey::Cancel);
        assert_eq!(nav_key("a", false), NavKey::ToggleAll);
        assert_eq!(nav_key("x", false), NavKey::Ignored);
        assert_eq!(move_selection(Some(3), 1, 4), Some(0), "wraps");
        assert_eq!(move_selection(Some(0), -1, 4), Some(3));
        assert_eq!(move_selection(None, 1, 2), Some(0));
        assert_eq!(move_selection(None, -1, 2), Some(1));
        // The first button of every card is the safe one (Escape presses it), and it is the default off PROD.
        for id in [CardId::Conflict(1), CardId::Delete(1), CardId::Chmod] {
            let first = card_actions(id)[0];
            assert!(!first.destructive(), "{id:?}");
            assert!(card_actions(id).iter().any(|a| a.destructive()), "{id:?}");
        }
        assert_eq!(default_selection(false), Some(0), "Enter = the safe button");
        assert_eq!(default_selection(true), None, "no Enter default on PROD");
    }

    #[test]
    fn prod_needs_a_second_deliberate_press_for_destructive_actions() {
        for action in [
            CardAction::Overwrite,
            CardAction::Delete,
            CardAction::ChmodApply,
        ] {
            assert_eq!(press_outcome(action, false, None), PressOutcome::Execute);
            assert_eq!(press_outcome(action, true, None), PressOutcome::Arm);
            assert_eq!(
                press_outcome(action, true, Some(action)),
                PressOutcome::Execute
            );
            // Arming one button doesn't arm another.
            assert_eq!(
                press_outcome(action, true, Some(CardAction::Skip)),
                PressOutcome::Arm
            );
        }
        for safe in [
            CardAction::Skip,
            CardAction::Rename,
            CardAction::NewerOnly,
            CardAction::Cancel,
        ] {
            assert_eq!(press_outcome(safe, true, None), PressOutcome::Execute);
        }
    }

    #[test]
    fn permissions_parse_as_octal_only() {
        assert_eq!(parse_octal("755"), Some(0o755));
        assert_eq!(parse_octal(" 0644 "), Some(0o644));
        assert_eq!(parse_octal("4755"), Some(0o4755));
        assert_eq!(parse_octal("888"), None);
        assert_eq!(parse_octal("77777"), None);
        assert_eq!(parse_octal(""), None);
        assert_eq!(parse_octal("rwx"), None);
    }

    #[test]
    fn conflict_cards_name_both_sides_and_the_host() {
        let now = 1_800_000_000u64;
        let card = ConflictCard {
            id: 1,
            name: "app.conf".into(),
            upload: true,
            target: "/etc/app.conf".into(),
            local: (2048, Some((now - 120) as u32)),
            remote: (10, None),
            folder: None,
        };
        let l = conflict_lines(&card, "root@web01:22", now);
        assert_eq!(l.headline, "root@web01:22 上已存在“app.conf”");
        assert!(
            l.existing.starts_with("位于 root@web01:22: 10 B"),
            "{}",
            l.existing
        );
        assert!(l.existing.ends_with("日期未知"), "{}", l.existing);
        assert!(
            l.incoming.starts_with("正在从本机上传: 2.0 KB"),
            "{}",
            l.incoming
        );
        let down = ConflictCard {
            upload: false,
            ..card
        };
        // S8.05 (BUG-043): a download names the host it comes from.
        let l = conflict_lines(&down, "root@web01:22", now);
        assert_eq!(l.headline, "来自 root@web01:22 的“app.conf”在本机上已存在");
        assert!(l.existing.starts_with("位于本机: 2.0 KB"), "{}", l.existing);
        assert!(
            l.incoming.starts_with("正在从 root@web01:22 下载: 10 B"),
            "{}",
            l.incoming
        );
    }

    /// Remote names are data: a bidi override in a file name can't reorder the card's question.
    #[test]
    fn conflict_cards_show_control_and_bidi_characters_in_names() {
        let card = ConflictCard {
            id: 1,
            name: "invoice\u{202E}fdp.exe".into(),
            upload: false,
            target: "/Users/me/Downloads/invoice\u{202E}fdp.exe".into(),
            local: (1, None),
            remote: (1, None),
            folder: None,
        };
        let l = conflict_lines(&card, "u@h:22", 0);
        assert!(!l.headline.contains('\u{202E}'), "{}", l.headline);
        assert!(!conflict_target_line(&card, 200).contains('\u{202E}'));
    }

    /// S8.05 (BUG-043): the destination keeps the file name whole and shortens only the folder part.
    #[test]
    fn the_conflict_destination_keeps_the_file_name_whole() {
        let card = ConflictCard {
            id: 1,
            name: "small.txt".into(),
            upload: false,
            target: "/Users/someone/Library/Mobile Documents/Downloads/2026/small.txt".into(),
            local: (1, None),
            remote: (1, None),
            folder: None,
        };
        // Fits: shown whole.
        assert_eq!(conflict_target_line(&card, 200), card.target);
        // A narrow dock: folder shortened in the middle, name whole, exactly the budget.
        let short = conflict_target_line(&card, 30);
        assert!(short.ends_with("/small.txt"), "{short}");
        assert!(short.starts_with("/Users"), "{short}");
        assert!(short.contains('…'), "{short}");
        assert_eq!(short.width(), 30, "{short}");
        // Narrower than the name plus a little folder: the name still shows whole.
        assert_eq!(conflict_target_line(&card, 12), "…/small.txt");
        assert_eq!(conflict_target_line(&card, 4), "…/small.txt");
        // Windows local paths split at backslashes too.
        let win = ConflictCard {
            target: r"C:\Users\someone\Downloads\nested\folder\report-final.xlsx".into(),
            ..card
        };
        let w = conflict_target_line(&win, 32);
        assert!(
            w.ends_with(r"\report-final.xlsx") && w.starts_with("C:"),
            "{w}"
        );
        // The dock's column budget grows with its width and never collapses.
        assert!(card_path_cols(600.0) > card_path_cols(300.0));
        assert_eq!(card_path_cols(0.0), 16);
    }

    /// S8.05 (BUG-043): Esc is the safe choice for every card, also while the keyboard is on the list.
    #[test]
    fn escape_in_the_list_answers_the_card_with_its_safe_button() {
        assert_eq!(list_escape(None), None, "no card: Esc clears the selection");
        assert_eq!(
            list_escape(Some(CardId::Conflict(7))),
            Some(CardAction::Skip)
        );
        assert_eq!(
            list_escape(Some(CardId::Delete(1))),
            Some(CardAction::Cancel)
        );
        assert_eq!(list_escape(Some(CardId::Chmod)), Some(CardAction::Cancel));
        for id in [CardId::Conflict(1), CardId::Delete(1), CardId::Chmod] {
            let safe = list_escape(Some(id)).expect("a card");
            assert!(!safe.destructive(), "{id:?}");
            // On PROD too, Esc acts at once: it never arms.
            assert_eq!(press_outcome(safe, true, None), PressOutcome::Execute);
            assert_eq!(conflict_choice(safe), ConflictChoice::Skip);
        }
    }

    /// The card's key hint promises Esc only where Esc reaches it; elsewhere it says how to get the keys.
    #[test]
    fn the_card_hint_says_where_the_keys_work() {
        for prod in [false, true] {
            assert!(card_hint_text(prod, true).contains("Esc 取消"));
            let away = card_hint_text(prod, false);
            assert!(away.starts_with("点击提示卡片"), "{away}");
        }
        assert!(card_hint_text(true, true).contains("生产环境中的破坏性操作需要再次确认"));
    }
}
