//! The two-panel Commander (FTP_COMMANDER_R1 slice 1, SFTP-005): this computer on the left, the SSH tab's host on the
//! right, over that tab's existing connection (no second sign-in). Opened from an SSH tab ("Open in Commander") and
//! bound to that tab's explicit host and identity for its lifetime: when the tab closes, the remote panel shows the
//! disconnect and never reconnects to anything else.
//!
//! Safety rules: the sides are fixed (local left, remote right); F5/F6 always act from the active panel to the other
//! one and always open a card naming both identities and paths; F8 opens a card naming the side; on PROD (target of a
//! copy/move, or source of a move/delete) the card has no Enter default and its button needs a second press; a move
//! deletes each source only after that file's verified commit (engine); local delete goes to the OS trash where one
//! is reachable, and is labelled permanent where it isn't. Drag between panels is the same card as F5.
//!
//! Keyboard (list focused): Tab switches panel · Enter opens · Backspace up · Space/Insert mark · Shift+arrows extend ·
//! Cmd/Ctrl+A all · F5 copy · F6 move (UI_SPEC §6 amendment: Shift+F6 still cycles regions) · F7 new folder · F8
//! delete · F2 rename · Cmd/Ctrl+R refresh · Cmd/Ctrl+L path · a letter jumps to a name. Every F-key has a non-F chord
//! and a button in the function bar (MacBooks need Fn for F-keys).
//!
//! Performance: both lists are virtualized; local listings run off the UI thread; nothing polls (refresh on demand
//! and after own operations, ENGINEERING_RULES §4).

use crate::assets::icon;
use crate::file_conn::{ConflictCard, Conn, ConnEvent, FileConn, Outcome, TransferModel};
use crate::file_list::{
    Columns, DraggedFiles, FileList, ListHost, MONO_CHAR_PX, Side, crumbs, display_name,
    fit_crumbs, human_size, local_crumbs, middle_ellipsis, now_secs,
};
use crate::files_panel::{
    CONFLICT_ACTIONS, CardAction, Field, FieldKey, NavKey, PressOutcome, combo, conflict_choice,
    conflict_lines, conflict_target_line, keys, move_selection, nav_key, press_outcome, tip,
};
use crate::terminal_view::TerminalView;
use crate::theme::{self, c, color, size};
use crate::workspace::{env_plate, keycap, plate};
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, FontWeight, KeyDownEvent, Modifiers, MouseButton,
    MouseDownEvent, Subscription, WeakEntity, Window, canvas, div, prelude::*, px, relative,
};
use myxterm_files::{FileEntry, Mode, Op, join_remote, local, parent_remote};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Below this content width one panel is shown at a time, with a switcher naming both sides (Q4 "narrow").
pub(crate) const NARROW_W: f32 = 720.0;
const HEADER_H: f32 = 36.0;
const BAR_H: f32 = 28.0;

/// Commander-only aliases for the F-key actions (macOS ⌘⇧, Windows/Linux Alt: never a terminal chord, never Ctrl+Alt,
/// never Alt+Shift, which switches the keyboard layout there, BUG-048; a file list types no text, so Alt+letter is
/// free). New folder and delete reuse the Files dock's chords.
pub(crate) mod aliases {
    const MAC: bool = cfg!(target_os = "macos");
    pub const COPY: &str = if MAC { "cmd-shift-c" } else { "alt-c" };
    pub const MOVE: &str = if MAC { "cmd-shift-x" } else { "alt-x" };
    pub const NEW_FOLDER: &str = if MAC { "cmd-shift-n" } else { "alt-n" };
    pub const COPY_CAPS: &[&str] = if MAC {
        &["⇧", "⌘", "C"]
    } else {
        &["Alt", "C"]
    };
    pub const MOVE_CAPS: &[&str] = if MAC {
        &["⇧", "⌘", "X"]
    } else {
        &["Alt", "X"]
    };
    pub const NEW_FOLDER_CAPS: &[&str] = if MAC {
        &["⇧", "⌘", "N"]
    } else {
        &["Alt", "N"]
    };
    pub const DELETE_CAPS: &[&str] = if MAC { &["⌘", "⌫"] } else { &["Del"] };
}

/// What a key does in a focused Commander list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cmd {
    SwitchPanel,
    Open,
    Up,
    Mark,
    MarkAll,
    Extend(isize),
    Cursor(isize),
    Home,
    End,
    Copy,
    Move,
    MakeDir,
    Delete,
    Rename,
    Refresh,
    EditPath,
    ToggleHidden,
    Escape,
}

/// The Commander key map (FTP_COMMANDER_R1 Q4). `combo` is [`combo`]'s form. Shift+F6 and Cmd/Ctrl+F6 are not
/// taken: they stay region cycling (UI_SPEC §6 amendment).
pub(crate) fn command_for(k: &str) -> Option<Cmd> {
    Some(match k {
        "tab" | "shift-tab" => Cmd::SwitchPanel,
        "enter" => Cmd::Open,
        k if k == keys::OPEN => Cmd::Open,
        "backspace" => Cmd::Up,
        k if k == keys::PARENT => Cmd::Up,
        "space" | "insert" => Cmd::Mark,
        k if k == keys::SELECT_ALL => Cmd::MarkAll,
        "shift-up" => Cmd::Extend(-1),
        "shift-down" => Cmd::Extend(1),
        "up" => Cmd::Cursor(-1),
        "down" => Cmd::Cursor(1),
        "pageup" => Cmd::Cursor(-10),
        "pagedown" => Cmd::Cursor(10),
        "home" => Cmd::Home,
        "end" => Cmd::End,
        "f5" => Cmd::Copy,
        k if k == aliases::COPY => Cmd::Copy,
        "f6" => Cmd::Move,
        k if k == aliases::MOVE => Cmd::Move,
        "f7" => Cmd::MakeDir,
        k if k == aliases::NEW_FOLDER || k == keys::NEW_FOLDER => Cmd::MakeDir,
        "f8" => Cmd::Delete,
        k if k == keys::DELETE => Cmd::Delete,
        "f2" => Cmd::Rename,
        k if k == keys::REFRESH => Cmd::Refresh,
        k if k == keys::EDIT_PATH => Cmd::EditPath,
        k if k == keys::TOGGLE_HIDDEN => Cmd::ToggleHidden,
        "escape" => Cmd::Escape,
        _ => return None,
    })
}

/// One side of an operation, as the card names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Endpoint {
    pub side: Side,
    /// "This computer", or the session's `user@host:port`.
    pub identity: String,
    pub env: Option<String>,
    pub path: String,
}

impl Endpoint {
    pub(crate) fn prod(&self) -> bool {
        self.env
            .as_deref()
            .is_some_and(myxterm_sessions::is_prod_env)
    }

    fn describe(&self) -> String {
        format!("{}: {}", self.identity, display_name(&self.path))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpKind {
    Copy,
    Move,
    /// Remote delete, or a local delete where no trash is reachable: permanent.
    Delete,
    /// Local delete to the OS trash.
    Trash,
}

/// The card F5 / F6 / F8 (and a drop between panels) opens.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OpCard {
    pub kind: OpKind,
    pub items: Vec<FileEntry>,
    pub from: Endpoint,
    /// Copy and move only.
    pub to: Option<Endpoint>,
    /// Remote delete with folders: (generation of the count, result once known).
    pub count: Option<(u64, Option<(u64, bool)>)>,
}

impl OpCard {
    /// PROD is involved: the target of a copy or move, or the source of a move or delete.
    pub(crate) fn prod_rule(&self) -> bool {
        match self.kind {
            OpKind::Copy => self.to.as_ref().is_some_and(Endpoint::prod),
            OpKind::Move => self.from.prod() || self.to.as_ref().is_some_and(Endpoint::prod),
            OpKind::Delete | OpKind::Trash => self.from.prod(),
        }
    }

    pub(crate) fn action(&self) -> CardAction {
        match self.kind {
            OpKind::Copy => CardAction::Copy,
            OpKind::Move => CardAction::Move,
            OpKind::Delete => CardAction::Delete,
            OpKind::Trash => CardAction::Trash,
        }
    }

    /// The button that has the keyboard when the card opens: none on PROD (no Enter default, B3); off PROD the
    /// action for copy, move and trash (Enter runs it, Q4), Cancel for a permanent delete.
    pub(crate) fn default_button(&self) -> Option<usize> {
        if self.prod_rule() {
            None
        } else if self.kind == OpKind::Delete {
            Some(0)
        } else {
            Some(1)
        }
    }

    /// A folder delete can't be pressed until its count is known and under the cap.
    pub(crate) fn ready(&self) -> bool {
        match &self.count {
            None => true,
            Some((_, Some((_, truncated)))) => !truncated,
            Some((_, None)) => false,
        }
    }
}

/// The card's text: what happens, from where to where, with both identities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OpText {
    pub headline: String,
    pub from: String,
    pub to: Option<String>,
    pub note: String,
    pub button: String,
}

fn what(items: &[FileEntry]) -> String {
    let files: u64 = items.iter().filter(|e| !e.is_dir).map(|e| e.size).sum();
    let dirs = items.iter().any(|e| e.is_dir);
    let size = if dirs {
        if files > 0 {
            format!("{} 及文件夹", human_size(files))
        } else {
            "folders".to_string()
        }
    } else {
        human_size(files)
    };
    match items {
        [one] => format!("“{}” ({size})", display_name(&one.name)),
        many => format!("{} 个项目（{size}）", many.len()),
    }
}

pub(crate) fn op_text(card: &OpCard) -> OpText {
    let what = what(&card.items);
    let from = card.from.describe();
    let to = card.to.as_ref().map(Endpoint::describe);
    let (headline, note, button) = match card.kind {
        OpKind::Copy => (
            format!("复制 {what}"),
            "每个文件先写入临时文件，校验通过后再移至目标位置；遇到现有文件会询问。".to_string(),
            "复制".to_string(),
        ),
        OpKind::Move => (
            format!("移动 {what}"),
            "文件复制到目标位置并校验通过后才删除源文件；失败的文件保留在原处。".to_string(),
            "移动".to_string(),
        ),
        OpKind::Trash => (
            format!("将 {what} 移到废纸篓"),
            "可从废纸篓中恢复。".to_string(),
            "移到废纸篓".to_string(),
        ),
        OpKind::Delete => {
            let n = match &card.count {
                Some((_, Some((n, false)))) => format!("，共 {n} 个项目"),
                Some((_, Some((n, true)))) => format!("，超过 {n} 个项目，无法在此删除"),
                Some((_, None)) => "，正在统计…".to_string(),
                None => String::new(),
            };
            let place = if card.from.side == Side::Local {
                "此文件夹不支持废纸篓，删除将永久生效。"
            } else {
                "此操作无法撤销。"
            };
            (
                format!("删除 {what}{n}"),
                place.to_string(),
                "删除".to_string(),
            )
        }
    };
    OpText {
        headline,
        from: format!("来源：{from}"),
        to: to.map(|t| format!("目标：{t}")),
        note,
        button,
    }
}

/// Keyboard state of a card: which button is selected, and which destructive one is armed (PROD).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct CardKeys {
    pub selected: Option<usize>,
    pub armed: Option<CardAction>,
}

/// A key or click on a card with `actions` (Tab order, the first is the safe one). Returns the action to run, if any:
/// Enter with nothing selected does nothing; on PROD a destructive button arms first and runs on the second press.
pub(crate) fn card_input(
    state: &mut CardKeys,
    key: NavKey,
    actions: &[CardAction],
    prod: bool,
) -> Option<CardAction> {
    match key {
        NavKey::Ignored | NavKey::ToggleAll => None,
        NavKey::Move(d) => {
            state.selected = move_selection(state.selected, d, actions.len());
            state.armed = None;
            None
        }
        NavKey::Cancel => Some(actions[0]),
        NavKey::Press => {
            let action = *state.selected.and_then(|i| actions.get(i))?;
            card_press(state, action, actions, prod)
        }
    }
}

/// A press of `action` (click, or Enter on the selected button).
pub(crate) fn card_press(
    state: &mut CardKeys,
    action: CardAction,
    actions: &[CardAction],
    prod: bool,
) -> Option<CardAction> {
    if press_outcome(action, prod, state.armed) == PressOutcome::Arm {
        state.armed = Some(action);
        state.selected = actions.iter().position(|&a| a == action);
        return None;
    }
    state.armed = None;
    Some(action)
}

/// One side's list and its loading state.
struct Panel {
    list: FileList,
    focus: FocusHandle,
    generation: u64,
    loading: bool,
    requested: String,
    reselect: Option<String>,
    /// A failed listing: (path, message). The previous listing stays.
    error: Option<(String, String)>,
    /// A listing note (cut at the cap, names left out).
    note: Option<String>,
}

impl Panel {
    fn new(cx: &mut App) -> Panel {
        let mut list = FileList::new();
        list.cursor_on_open = true;
        Panel {
            list,
            focus: cx.focus_handle(),
            generation: 0,
            loading: false,
            requested: String::new(),
            reselect: None,
            error: None,
            note: None,
        }
    }
}

/// An inline field: new folder, rename, or path, in one panel.
enum Edit {
    MakeDir(Side, Field),
    Rename(Side, String, Field),
    Path(Side, Field),
}

impl Edit {
    fn side(&self) -> Side {
        match self {
            Edit::MakeDir(s, _) | Edit::Rename(s, _, _) | Edit::Path(s, _) => *s,
        }
    }

    fn field(&mut self) -> &mut Field {
        match self {
            Edit::MakeDir(_, f) | Edit::Rename(_, _, f) | Edit::Path(_, f) => f,
        }
    }

    fn field_ref(&self) -> &Field {
        match self {
            Edit::MakeDir(_, f) | Edit::Rename(_, _, f) | Edit::Path(_, f) => f,
        }
    }
}

pub(crate) struct CommanderView {
    fc: Entity<FileConn>,
    /// The SSH pane whose connection this uses; gone = "the tab closed" (never reconnects elsewhere).
    source: WeakEntity<TerminalView>,
    source_title: String,
    local: Panel,
    remote: Panel,
    /// The active panel: F5/F6 act from it to the other one. Only a user action changes it.
    active: Side,
    conn: Conn,
    label: String,
    environment: Option<String>,
    home: String,
    card: Option<OpCard>,
    keys: CardKeys,
    card_focus: FocusHandle,
    /// The conflict card shown (its id) and its keyboard state.
    conflict_keys: (Option<u64>, CardKeys),
    edit: Option<Edit>,
    notice: Option<String>,
    /// Requests for local delete counts (their answers arrive from a background thread).
    local_count: u64,
    width: Rc<Cell<f32>>,
    _subs: Vec<Subscription>,
}

impl ListHost for CommanderView {
    fn file_list(&self, side: Side) -> &FileList {
        &self.panel(side).list
    }

    fn file_list_mut(&mut self, side: Side) -> &mut FileList {
        &mut self.panel_mut(side).list
    }

    fn row_pressed(
        &mut self,
        side: Side,
        vi: usize,
        click_count: usize,
        modifiers: Modifiers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_active(side, window, cx);
        let list = &mut self.panel_mut(side).list;
        if (modifiers.platform || modifiers.control)
            && let Some(name) = list.entry_at(vi).map(|e| e.name.clone())
            && !list.marked.remove(&name)
        {
            list.marked.insert(name);
        }
        list.selected = Some(vi);
        if click_count >= 2 {
            self.open(side, cx);
        }
        cx.notify();
    }

    fn internal_drop(
        &mut self,
        side: Side,
        dir_name: String,
        files: &DraggedFiles,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.drop_files(side, Some(dir_name), files, window, cx);
    }

    fn draggable(&self, _: Side) -> bool {
        self.conn == Conn::Ready && self.card.is_none()
    }
}

impl Focusable for CommanderView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.panel(self.active).focus.clone()
    }
}

impl CommanderView {
    pub(crate) fn new(
        fc: Entity<FileConn>,
        source: WeakEntity<TerminalView>,
        source_title: String,
        cx: &mut Context<Self>,
    ) -> CommanderView {
        let subs = vec![
            cx.subscribe(&fc, |v: &mut CommanderView, _, ev: &ConnEvent, cx| {
                v.on_conn(ev, cx)
            }),
            cx.observe(&fc, |_, _, cx| cx.notify()),
        ];
        let label = fc.read(cx).label.clone();
        let mut v = CommanderView {
            fc,
            source,
            source_title,
            local: Panel::new(cx),
            remote: Panel::new(cx),
            active: Side::Local,
            conn: Conn::Starting,
            label,
            environment: None,
            home: String::new(),
            card: None,
            keys: CardKeys::default(),
            card_focus: cx.focus_handle(),
            conflict_keys: (None, CardKeys::default()),
            edit: None,
            notice: None,
            local_count: 0,
            width: Rc::new(Cell::new(1000.0)),
            _subs: subs,
        };
        let start = local::home().unwrap_or_else(|| PathBuf::from("/"));
        v.list_local(start.display().to_string(), None, cx);
        v.sync_state(cx);
        v
    }

    /// The connection this Commander shows (one Commander per connection).
    pub(crate) fn connection(&self) -> &Entity<FileConn> {
        &self.fc
    }

    /// The title of the tab: "Commander · user@host".
    pub(crate) fn title(&self) -> String {
        format!("双栏文件管理 · {}", self.label)
    }

    pub(crate) fn environment(&self) -> Option<String> {
        self.environment.clone()
    }

    fn panel(&self, side: Side) -> &Panel {
        match side {
            Side::Local => &self.local,
            Side::Remote => &self.remote,
        }
    }

    fn panel_mut(&mut self, side: Side) -> &mut Panel {
        match side {
            Side::Local => &mut self.local,
            Side::Remote => &mut self.remote,
        }
    }

    fn is_prod(&self) -> bool {
        self.environment
            .as_deref()
            .is_some_and(myxterm_sessions::is_prod_env)
    }

    fn source_alive(&self) -> bool {
        self.source.upgrade().is_some()
    }

    fn set_active(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        self.active = side;
        window.focus(&self.panel(side).focus, cx);
    }

    fn endpoint(&self, side: Side, path: String) -> Endpoint {
        match side {
            Side::Local => Endpoint {
                side,
                identity: "本机".into(),
                env: None,
                path,
            },
            Side::Remote => Endpoint {
                side,
                identity: self.label.clone(),
                env: self.environment.clone(),
                path,
            },
        }
    }

    // ---- Connection ----

    fn sync_state(&mut self, cx: &mut Context<Self>) {
        let (conn, home, env) = {
            let f = self.fc.read(cx);
            (f.conn.clone(), f.home.clone(), f.environment.clone())
        };
        let was_ready = self.conn == Conn::Ready;
        self.conn = conn;
        self.home = home.clone();
        self.environment = env;
        if self.conn == Conn::Ready && !was_ready {
            let start = if self.remote.list.path.is_empty() {
                home
            } else {
                self.remote.list.path.clone()
            };
            self.list_remote(start, None, cx);
        } else if self.conn != Conn::Ready {
            self.remote.loading = false;
            if self.card.as_ref().is_some_and(|c| {
                c.from.side == Side::Remote || c.to.as_ref().is_some_and(|t| t.side == Side::Remote)
            }) {
                self.card = None; // nothing can run on a connection that is gone
            }
        }
    }

    fn on_conn(&mut self, e: &ConnEvent, cx: &mut Context<Self>) {
        // Background events never move focus or change the active panel (FTP_COMMANDER_R1 acceptance 7).
        match e.clone() {
            ConnEvent::State => self.sync_state(cx),
            ConnEvent::RemoteHost(_) => {}
            ConnEvent::Listing {
                generation,
                path,
                entries,
            } if generation == self.remote.generation => {
                let p = &mut self.remote;
                p.loading = false;
                p.error = None;
                let select = p.reselect.take();
                p.list.set_listing(path, entries, select);
            }
            ConnEvent::Error {
                generation,
                message,
            } if generation == self.remote.generation => {
                let p = &mut self.remote;
                p.loading = false;
                p.reselect = None;
                p.error = Some((p.requested.clone(), message));
            }
            ConnEvent::NotADirectory {
                generation, path, ..
            } if generation == self.remote.generation => {
                self.remote.loading = false;
                self.notice = Some(format!(
                    "{} 是文件，按 F5 可复制到本机。",
                    display_name(&path)
                ));
            }
            ConnEvent::OperationFailed {
                generation,
                message,
            } if generation == self.remote.generation => self.notice = Some(message),
            ConnEvent::Counted {
                generation,
                items,
                truncated,
            } => {
                if let Some(card) = self.card.as_mut()
                    && card.from.side == Side::Remote
                    && let Some((g, count)) = card.count.as_mut()
                    && *g == generation
                {
                    *count = Some((items, truncated));
                }
            }
            ConnEvent::TransferEnded(ended) => {
                // Show the result where it landed (and, for moves, where it left).
                if ended.last_into_dir {
                    if !self.remote.loading && self.conn == Conn::Ready {
                        let p = self.remote.list.path.clone();
                        self.list_remote(p, None, cx);
                    }
                    if !self.local.loading {
                        let p = self.local.list.path.clone();
                        self.list_local(p, None, cx);
                    }
                }
            }
            ConnEvent::Listing { .. }
            | ConnEvent::Error { .. }
            | ConnEvent::NotADirectory { .. }
            | ConnEvent::OperationFailed { .. } => {}
        }
        cx.notify();
    }

    // ---- Listings ----

    fn list_remote(&mut self, path: String, reselect: Option<String>, cx: &mut Context<Self>) {
        if self.conn != Conn::Ready || path.is_empty() {
            return;
        }
        let generation = self.fc.update(cx, |c, _| {
            let g = c.generation();
            c.list(path.clone(), g).then_some(g)
        });
        let Some(generation) = generation else { return };
        let p = &mut self.remote;
        p.generation = generation;
        p.loading = true;
        p.requested = path;
        p.reselect = reselect;
        self.notice = None;
    }

    /// Lists a local folder off the UI thread; a stale answer (the user moved on) is dropped.
    fn list_local(&mut self, path: String, reselect: Option<String>, cx: &mut Context<Self>) {
        if path.is_empty() {
            return;
        }
        let p = &mut self.local;
        p.generation += 1;
        let generation = p.generation;
        p.loading = true;
        p.requested = path.clone();
        p.reselect = reselect;
        cx.spawn(async move |this, cx| {
            let target = PathBuf::from(&path);
            let result = cx
                .background_spawn(async move { local::list(&target) })
                .await;
            let _ = this.update(cx, |v, cx| {
                let p = &mut v.local;
                if p.generation != generation {
                    return;
                }
                p.loading = false;
                match result {
                    Ok(listing) => {
                        p.error = None;
                        p.note = match (listing.truncated, listing.unnamed) {
                            (true, _) => {
                                Some(format!("仅显示前 {} 个项目。", local::MAX_LOCAL_ENTRIES))
                            }
                            (false, 0) => None,
                            (false, n) => {
                                Some(format!("有 {n} 个项目的名称不是有效 UTF-8，未显示。"))
                            }
                        };
                        let select = p.reselect.take();
                        p.list.set_listing(
                            listing.path.display().to_string(),
                            listing.entries,
                            select,
                        );
                    }
                    Err(local::LocalError::NotADirectory(_)) => {
                        v.notice = Some("该项目是文件，不能作为文件夹打开。".into());
                    }
                    Err(e) => {
                        p.reselect = None;
                        p.error = Some((p.requested.clone(), e.to_string()));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn refresh(&mut self, side: Side, cx: &mut Context<Self>) {
        let path = self.panel(side).list.path.clone();
        match side {
            Side::Local => self.list_local(path, None, cx),
            Side::Remote => self.list_remote(path, None, cx),
        }
    }

    fn navigate(&mut self, side: Side, path: String, cx: &mut Context<Self>) {
        match side {
            Side::Local => self.list_local(path, None, cx),
            Side::Remote => self.list_remote(path, None, cx),
        }
    }

    fn go_up(&mut self, side: Side, cx: &mut Context<Self>) {
        let path = self.panel(side).list.path.clone();
        match side {
            Side::Local => {
                let p = Path::new(&path);
                if let Some(parent) = local::parent(p) {
                    let came_from = p.file_name().map(|n| n.to_string_lossy().into_owned());
                    self.list_local(parent.display().to_string(), came_from, cx);
                }
            }
            Side::Remote => {
                if path.is_empty() || path == "/" {
                    return;
                }
                let came_from = path.rsplit('/').next().map(str::to_string);
                self.list_remote(parent_remote(&path), came_from, cx);
            }
        }
    }

    /// Enter: opens the folder (or the link to a folder) under the cursor.
    fn open(&mut self, side: Side, cx: &mut Context<Self>) {
        if self.panel(side).list.parent_selected() {
            // `..`: the same as Backspace.
            self.go_up(side, cx);
            return;
        }
        let Some(e) = self.panel(side).list.selected_entry().cloned() else {
            return;
        };
        let dir = self.panel(side).list.path.clone();
        match side {
            Side::Local => {
                let Some(full) = local::join_name(Path::new(&dir), &e.name) else {
                    return;
                };
                if e.is_dir {
                    self.list_local(full.display().to_string(), None, cx);
                } else if e.is_symlink {
                    // Opening a link is the request to follow it; only a link to a folder is entered.
                    match local::link_target_dir(&full) {
                        Some(real) => self.list_local(real.display().to_string(), None, cx),
                        None => self.notice = Some("该链接的目标不是文件夹。".into()),
                    }
                } else {
                    self.notice = Some(format!(
                        "{} 是文件，按 F5 可将它复制到 {}。",
                        display_name(&e.name),
                        self.label
                    ));
                }
            }
            Side::Remote => {
                let Some(full) = join_remote(&dir, &e.name) else {
                    return;
                };
                if e.is_dir || e.is_symlink {
                    self.list_remote(full, None, cx);
                } else {
                    self.notice = Some(format!(
                        "{} 是文件，按 F5 可复制到本机。",
                        display_name(&e.name)
                    ));
                }
            }
        }
    }

    // ---- Operations ----

    /// F5 / F6: the card for copying or moving the active panel's targets to the other panel (or into `into`, a
    /// folder row of the other panel the files were dropped on).
    fn begin_transfer(
        &mut self,
        kind: OpKind,
        from: Side,
        items: Vec<FileEntry>,
        into: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.conn != Conn::Ready {
            self.notice = Some("连接尚未就绪。".into());
            return;
        }
        if items.is_empty() {
            return;
        }
        let to_side = from.other();
        let from_path = self.panel(from).list.path.clone();
        let mut to_path = self.panel(to_side).list.path.clone();
        if to_path.is_empty() || from_path.is_empty() {
            return;
        }
        if let Some(sub) = into {
            to_path = match to_side {
                Side::Remote => join_remote(&to_path, &sub).unwrap_or(to_path),
                Side::Local => local::join_name(Path::new(&to_path), &sub)
                    .map(|p| p.display().to_string())
                    .unwrap_or(to_path),
            };
        }
        let card = OpCard {
            kind,
            items,
            from: self.endpoint(from, from_path),
            to: Some(self.endpoint(to_side, to_path)),
            count: None,
        };
        self.show_card(card, window, cx);
    }

    /// F8: delete the active panel's targets (local: to the Trash where one is reachable).
    fn begin_delete(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        let items = self.panel(side).list.targets();
        if items.is_empty() {
            return;
        }
        let path = self.panel(side).list.path.clone();
        let kind = if side == Side::Local && local::trash_program().is_some() {
            OpKind::Trash
        } else {
            OpKind::Delete
        };
        let names: Vec<String> = items.iter().map(|e| e.name.clone()).collect();
        let any_dir = items.iter().any(|e| e.is_dir);
        let count = match (side, kind, any_dir) {
            (Side::Remote, _, true) => {
                if self.conn != Conn::Ready {
                    return;
                }
                let dir = path.clone();
                let g = self.fc.update(cx, |c, _| {
                    let g = c.generation();
                    c.count(dir, names.clone(), g);
                    g
                });
                Some((g, None))
            }
            (Side::Local, OpKind::Delete, true) => {
                // Counted off the UI thread (a slow or network volume must not freeze the window).
                self.local_count += 1;
                let g = self.local_count;
                let dir = PathBuf::from(&path);
                let names = names.clone();
                cx.spawn(async move |this, cx| {
                    let n = cx
                        .background_spawn(async move { local::count(&dir, &names) })
                        .await;
                    let _ = this.update(cx, |v, cx| {
                        if let Some(card) = v.card.as_mut()
                            && card.from.side == Side::Local
                            && let Some((cg, count)) = card.count.as_mut()
                            && *cg == g
                        {
                            *count = Some(n);
                            cx.notify();
                        }
                    });
                })
                .detach();
                Some((g, None))
            }
            _ => None,
        };
        let card = OpCard {
            kind,
            items,
            from: self.endpoint(side, path),
            to: None,
            count,
        };
        self.show_card(card, window, cx);
    }

    fn show_card(&mut self, card: OpCard, window: &mut Window, cx: &mut Context<Self>) {
        self.keys = CardKeys {
            selected: card.default_button(),
            armed: None,
        };
        self.card = Some(card);
        self.edit = None;
        // A user action opened it: the card takes the keyboard.
        window.focus(&self.card_focus, cx);
        cx.notify();
    }

    fn close_card(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.card = None;
        self.keys = CardKeys::default();
        if self.card_focus.is_focused(window) {
            window.focus(&self.panel(self.active).focus, cx);
        }
        cx.notify();
    }

    fn card_actions(&self) -> [CardAction; 2] {
        let action = self
            .card
            .as_ref()
            .map_or(CardAction::Cancel, OpCard::action);
        [CardAction::Cancel, action]
    }

    fn card_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(card) = &self.card else { return };
        let prod = card.prod_rule();
        let actions = self.card_actions();
        let k = &ev.keystroke;
        let key = nav_key(k.key.as_str(), k.modifiers.shift);
        if key == NavKey::Ignored {
            return;
        }
        if let Some(action) = card_input(&mut self.keys, key, &actions, prod) {
            self.run_card(action, window, cx);
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn card_clicked(&mut self, action: CardAction, window: &mut Window, cx: &mut Context<Self>) {
        let Some(card) = &self.card else { return };
        let prod = card.prod_rule();
        let actions = self.card_actions();
        self.keys.selected = actions.iter().position(|&a| a == action);
        if let Some(a) = card_press(&mut self.keys, action, &actions, prod) {
            self.run_card(a, window, cx);
        }
        cx.notify();
    }

    fn run_card(&mut self, action: CardAction, window: &mut Window, cx: &mut Context<Self>) {
        if action == CardAction::Cancel {
            self.close_card(window, cx);
            return;
        }
        let Some(card) = self.card.clone() else {
            return;
        };
        if !card.ready() {
            return; // still counting, or too big: nothing happens
        }
        self.close_card(window, cx);
        let names: Vec<String> = card.items.iter().map(|e| e.name.clone()).collect();
        match (card.kind, card.from.side) {
            (OpKind::Copy | OpKind::Move, from) => {
                let Some(to) = card.to else { return };
                let mode = if card.kind == OpKind::Move {
                    Mode::Move
                } else {
                    Mode::Copy
                };
                match from {
                    Side::Local => {
                        let dir = PathBuf::from(&card.from.path);
                        let paths: Vec<PathBuf> = names
                            .iter()
                            .filter_map(|n| local::join_name(&dir, n))
                            .collect();
                        self.fc
                            .update(cx, |c, cx| c.upload(paths, to.path.clone(), mode, cx));
                    }
                    Side::Remote => {
                        let items: Vec<(String, String, u64)> = card
                            .items
                            .iter()
                            .filter_map(|e| {
                                join_remote(&card.from.path, &e.name)
                                    .map(|r| (r, e.name.clone(), if e.is_dir { 0 } else { e.size }))
                            })
                            .collect();
                        let dir = PathBuf::from(&to.path);
                        self.fc.update(cx, |c, cx| c.download(items, dir, mode, cx));
                    }
                }
                self.panel_mut(from).list.marked.clear();
            }
            (OpKind::Delete, Side::Remote) => {
                let recursive = card.items.iter().any(|e| e.is_dir);
                let dir = card.from.path.clone();
                let g = self.fc.update(cx, |c, _| {
                    let g = c.generation();
                    c.operate(dir, Op::Delete { names, recursive }, g);
                    g
                });
                // The fresh listing after the delete belongs to the remote panel.
                let p = &mut self.remote;
                p.generation = g;
                p.loading = true;
                p.requested = card.from.path;
                p.list.marked.clear();
            }
            (OpKind::Trash | OpKind::Delete, Side::Local) => {
                let trash = card.kind == OpKind::Trash;
                let dir = PathBuf::from(&card.from.path);
                let items = card.items.clone();
                let from = card.from.clone();
                self.local.list.marked.clear();
                cx.spawn_in(window, async move |this, cx| {
                    let d = dir.clone();
                    // Err((Some(count), why)): no trash here after all; Err((None, message)): it failed.
                    let result = cx
                        .background_spawn(async move {
                            if trash {
                                local::trash(&d, &names).map_err(|e| match e {
                                    local::TrashError::Unavailable(m) => {
                                        (Some(local::count(&d, &names)), m)
                                    }
                                    local::TrashError::Failed(m) => (None, m),
                                })
                            } else {
                                local::delete_permanently(&d, &names)
                                    .map(|_| ())
                                    .map_err(|m| (None, m))
                            }
                        })
                        .await;
                    let _ = this.update_in(cx, |v, window, cx| {
                        match result {
                            Ok(_) => {}
                            // No trash after all (a volume without one): ask again, as a permanent delete.
                            Err((Some(count), why)) => {
                                v.notice = Some(format!("此处无法使用废纸篓（{why}）。"));
                                let card = OpCard {
                                    kind: OpKind::Delete,
                                    items,
                                    from,
                                    to: None,
                                    count: Some((0, Some(count))),
                                };
                                v.show_card(card, window, cx);
                            }
                            Err((None, m)) => v.notice = Some(m),
                        }
                        let p = v.local.list.path.clone();
                        v.list_local(p, None, cx);
                    });
                })
                .detach();
            }
            (OpKind::Trash, Side::Remote) => {}
        }
        cx.notify();
    }

    /// Files dropped from the other panel: the F5 card, targeting the drop folder when dropped on a folder row.
    fn drop_files(
        &mut self,
        on: Side,
        into: Option<String>,
        files: &DraggedFiles,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if files.side == on || files.dir != self.panel(files.side).list.path {
            return; // same panel, or the source folder changed since the drag started
        }
        let items: Vec<FileEntry> = self
            .panel(files.side)
            .list
            .entries
            .iter()
            .filter(|e| files.names.contains(&e.name))
            .cloned()
            .collect();
        self.active = files.side;
        self.begin_transfer(OpKind::Copy, files.side, items, into, window, cx);
    }

    // ---- Inline fields ----

    fn begin_edit(&mut self, edit: Edit, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&edit.field_ref().focus, cx);
        self.edit = Some(edit);
        cx.notify();
    }

    fn edit_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(edit) = self.edit.as_mut() else {
            return;
        };
        match edit.field().edit_key(ev, cx) {
            FieldKey::Ignored => return,
            FieldKey::Edited => {}
            FieldKey::Cancel => {
                let side = edit.side();
                self.edit = None;
                window.focus(&self.panel(side).focus, cx);
            }
            FieldKey::Submit => {
                if let Some(edit) = self.edit.take() {
                    let side = edit.side();
                    window.focus(&self.panel(side).focus, cx);
                    self.submit_edit(edit, cx);
                }
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn submit_edit(&mut self, edit: Edit, cx: &mut Context<Self>) {
        match edit {
            Edit::Path(side, f) => {
                let typed = f.text.trim().to_string();
                if typed.is_empty() {
                    return;
                }
                let target = match side {
                    Side::Remote if typed.starts_with('/') => typed,
                    Side::Remote if typed == "~" => self.home.clone(),
                    Side::Remote => match typed.strip_prefix("~/") {
                        Some(rest) => format!("{}/{rest}", self.home.trim_end_matches('/')),
                        None => format!("{}/{typed}", self.remote.list.path.trim_end_matches('/')),
                    },
                    Side::Local => {
                        let p = PathBuf::from(&typed);
                        if p.is_absolute() {
                            typed
                        } else {
                            PathBuf::from(&self.local.list.path)
                                .join(p)
                                .display()
                                .to_string()
                        }
                    }
                };
                self.navigate(side, target, cx);
            }
            Edit::MakeDir(side, f) => {
                let name = f.text.trim().to_string();
                if name.is_empty() {
                    return;
                }
                let dir = self.panel(side).list.path.clone();
                match side {
                    Side::Remote => {
                        if join_remote(&dir, &name).is_none() {
                            self.notice = Some(format!("“{name}”不是有效的文件夹名称"));
                            return;
                        }
                        let g = self.fc.update(cx, |c, _| {
                            let g = c.generation();
                            c.mkdir(dir.clone(), name.clone(), g);
                            g
                        });
                        let p = &mut self.remote;
                        p.generation = g;
                        p.loading = true;
                        p.requested = dir;
                        p.reselect = Some(name);
                    }
                    Side::Local => self.local_op(
                        move |d| local::make_dir(d, &name).map(|_| Some(name.clone())),
                        dir,
                        cx,
                    ),
                }
            }
            Edit::Rename(side, from, f) => {
                let to = f.text.trim().to_string();
                if to.is_empty() || to == from {
                    return;
                }
                let dir = self.panel(side).list.path.clone();
                match side {
                    Side::Remote => {
                        let g = self.fc.update(cx, |c, _| {
                            let g = c.generation();
                            c.operate(
                                dir.clone(),
                                Op::Rename {
                                    from,
                                    to: to.clone(),
                                },
                                g,
                            );
                            g
                        });
                        let p = &mut self.remote;
                        p.generation = g;
                        p.loading = true;
                        p.requested = dir;
                        p.reselect = Some(to);
                    }
                    Side::Local => self.local_op(
                        move |d| local::rename(d, &from, &to).map(|()| Some(to.clone())),
                        dir,
                        cx,
                    ),
                }
            }
        }
    }

    /// Runs a local file operation off the UI thread, then lists the folder again (selecting what it returns).
    fn local_op(
        &mut self,
        op: impl FnOnce(&Path) -> Result<Option<String>, String> + Send + 'static,
        dir: String,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let d = PathBuf::from(&dir);
            let result = cx.background_spawn(async move { op(&d) }).await;
            let _ = this.update(cx, |v, cx| {
                let select = match result {
                    Ok(s) => s,
                    Err(m) => {
                        v.notice = Some(m);
                        None
                    }
                };
                v.list_local(dir, select, cx);
            });
        })
        .detach();
    }

    // ---- Keys ----

    fn list_key(
        &mut self,
        side: Side,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let k = combo(&ev.keystroke);
        let Some(cmd) = command_for(&k) else {
            // A letter jumps to the next name starting with it.
            if let Some(ch) = ev.keystroke.key_char.as_deref()
                && !ev.keystroke.modifiers.platform
                && !ev.keystroke.modifiers.control
                && ch.chars().count() == 1
                && ch.chars().all(|c| !c.is_control() && c != ' ')
            {
                self.panel_mut(side).list.jump_to_prefix(ch);
                cx.stop_propagation();
                cx.notify();
            }
            return;
        };
        self.active = side;
        match cmd {
            Cmd::SwitchPanel => {
                let other = side.other();
                self.set_active(other, window, cx);
            }
            Cmd::Open => self.open(side, cx),
            Cmd::Up => self.go_up(side, cx),
            Cmd::Mark => self.panel_mut(side).list.toggle_mark_and_advance(),
            Cmd::MarkAll => self.panel_mut(side).list.mark_all(),
            Cmd::Extend(d) => self.panel_mut(side).list.extend_mark(d),
            Cmd::Cursor(d) => self.panel_mut(side).list.move_cursor(d),
            Cmd::Home => self.panel_mut(side).list.select(0),
            Cmd::End => self.panel_mut(side).list.select(usize::MAX),
            Cmd::Copy | Cmd::Move => {
                let kind = if cmd == Cmd::Copy {
                    OpKind::Copy
                } else {
                    OpKind::Move
                };
                let items = self.panel(side).list.targets();
                self.begin_transfer(kind, side, items, None, window, cx);
            }
            Cmd::MakeDir => {
                let f = Field::new(String::new(), cx.focus_handle());
                self.begin_edit(Edit::MakeDir(side, f), window, cx);
            }
            Cmd::Delete => self.begin_delete(side, window, cx),
            Cmd::Rename => {
                if let Some(name) = self
                    .panel(side)
                    .list
                    .selected_entry()
                    .map(|e| e.name.clone())
                {
                    let mut f = Field::new(name.clone(), cx.focus_handle());
                    if let Some((stem, _)) = name.rsplit_once('.')
                        && !stem.is_empty()
                    {
                        f.caret = stem.len();
                    }
                    self.begin_edit(Edit::Rename(side, name, f), window, cx);
                }
            }
            Cmd::Refresh => self.refresh(side, cx),
            Cmd::EditPath => {
                let f = Field::new(self.panel(side).list.path.clone(), cx.focus_handle());
                self.begin_edit(Edit::Path(side, f), window, cx);
            }
            Cmd::ToggleHidden => self.panel_mut(side).list.toggle_hidden(),
            Cmd::Escape => {
                // A conflict question on screen is answered first, with Skip (S8.05: Esc is the safe choice even
                // while the keyboard is on a list, not on the card).
                let pending = self.fc.read(cx).transfers.conflicts.first().map(|c| c.id);
                if let Some(id) = pending
                    && self.card.is_none()
                {
                    self.answer_conflict(id, CardAction::Skip, window, cx);
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                let list = &mut self.panel_mut(side).list;
                if !list.marked.is_empty() {
                    list.marked.clear();
                } else {
                    self.notice = None;
                }
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    // ---- Conflict questions (shared with the Files dock) ----

    fn conflict_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.conflict_keys.0 else {
            return;
        };
        let k = &ev.keystroke;
        let key = nav_key(k.key.as_str(), k.modifiers.shift);
        if key == NavKey::ToggleAll {
            self.fc.update(cx, |c, cx| c.toggle_apply_all(cx));
        } else if key == NavKey::Ignored {
            return;
        } else if let Some(a) = {
            let prod = self.is_prod();
            card_input(&mut self.conflict_keys.1, key, CONFLICT_ACTIONS, prod)
        } {
            self.answer_conflict(id, a, window, cx);
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn answer_conflict(
        &mut self,
        id: u64,
        a: CardAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let refocus = self.card_focus.is_focused(window);
        self.fc
            .update(cx, |c, cx| c.resolve(id, conflict_choice(a), cx));
        self.conflict_keys = (None, CardKeys::default());
        if refocus {
            window.focus(&self.panel(self.active).focus, cx);
        }
    }

    /// Keeps the conflict card's keyboard state in step with the shared queue's oldest question.
    /// Keeps the conflict card's keyboard state in step with the shared queue's oldest question. Like the Files dock,
    /// a new question takes the keyboard only if the Commander already has it (never from the terminal or another
    /// tab), with the safe default (Skip; nothing on PROD), and the active panel never changes.
    fn sync_conflict(&mut self, tm: &TransferModel, window: &mut Window, cx: &mut Context<Self>) {
        let top = tm.conflicts.first().map(|c| c.id);
        if self.conflict_keys.0 != top {
            let had_card = self.card_focus.is_focused(window);
            self.conflict_keys = (
                top,
                CardKeys {
                    selected: crate::files_panel::default_selection(self.is_prod()),
                    armed: None,
                },
            );
            let ours = self.local.focus.is_focused(window) || self.remote.focus.is_focused(window);
            if top.is_some() && self.card.is_none() && ours {
                window.focus(&self.card_focus, cx);
            } else if top.is_none() && had_card && self.card.is_none() {
                window.focus(&self.panel(self.active).focus, cx);
            }
        }
    }
}

// ---------- Rendering ----------

fn segment(id: (&'static str, usize), on: bool) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(24.0))
        .px(px(10.0))
        .flex()
        .items_center()
        .gap(px(6.0))
        .rounded(px(size::R_MD))
        .cursor_pointer()
        .text_size(px(size::UI_SECONDARY))
        .when(on, |d| {
            d.bg(c(color::RAISED))
                .border_1()
                .border_color(c(color::BORDER))
                .text_color(c(color::TEXT))
        })
        .when(!on, |d| {
            d.text_color(c(color::TEXT_SECONDARY))
                .hover(|s| s.text_color(c(color::TEXT)))
        })
}

fn card_button(
    id: (&'static str, usize),
    label: String,
    danger: bool,
    selected: bool,
    armed: bool,
    enabled: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(28.0))
        .px(px(12.0))
        .flex_none()
        .flex()
        .items_center()
        .rounded(px(size::R_MD))
        .text_size(px(size::UI_TEXT))
        .font_weight(FontWeight::MEDIUM)
        .bg(c(color::RAISED))
        .border_1()
        .border_color(c(color::BORDER))
        .text_color(c(if danger {
            color::PROD_TEXT
        } else {
            color::TEXT
        }))
        .when(armed, |d| {
            d.bg(c(color::PROD))
                .text_color(c(color::ON_FILL))
                .font_weight(FontWeight::SEMIBOLD)
        })
        .when(selected, |d| d.shadow(theme::focus_ring()))
        .when(!enabled, |d| d.opacity(0.45))
        .when(enabled, |d| {
            d.cursor_pointer().hover(|s| s.bg(c(color::HOVER)))
        })
        .child(label)
}

impl CommanderView {
    /// The panel's identity header. Remote: the non-hideable strip (user@host, environment plate, SFTP, the tab it
    /// rides on); local: "This computer" in the neutral local colour. The active panel has an accent top line.
    fn panel_header(&self, side: Side, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let active = self.active == side;
        let hc = !theme::tints();
        let alive = self.source_alive();
        let mut row = div()
            .id(("cmd-header", side as usize))
            .relative()
            .h(px(HEADER_H))
            .flex_none()
            .flex()
            .items_center()
            .bg(c(color::SURFACE))
            .border_b_1()
            .border_color(c(color::SEPARATOR))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |v, _: &MouseDownEvent, window, cx| {
                    v.set_active(side, window, cx);
                    cx.notify();
                }),
            )
            .when(active, |d| {
                d.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .h(px(2.0))
                        .bg(c(if hc { color::TEXT } else { color::ACCENT })),
                )
            });
        if side == Side::Remote
            && let Some(b) = crate::workspace::band(self.environment.as_deref(), true)
        {
            row = row.child(b);
        }
        let text_col = if active {
            color::TEXT
        } else {
            color::TEXT_SECONDARY
        };
        let inner = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .px(px(10.0))
            .flex()
            .items_center()
            .gap(px(8.0));
        let inner = match side {
            Side::Local => inner
                .child(icon("desktop", 16.0, color::TEXT_SECONDARY))
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(size::UI_TEXT))
                        .text_color(c(text_col))
                        .when(active, |d| d.font_weight(FontWeight::SEMIBOLD))
                        .child("本机"),
                )
                .child(plate("LOCAL".into(), color::LOCAL, false)),
            Side::Remote => inner
                .child(icon("server", 16.0, color::TEXT_SECONDARY))
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .font_family(theme::MONO_FONT)
                        .text_size(px(size::UI_TEXT))
                        .text_color(c(text_col))
                        .when(active, |d| d.font_weight(FontWeight::SEMIBOLD))
                        .child(self.label.clone()),
                )
                .when_some(self.environment.as_deref(), |d, env| {
                    d.child(env_plate(env, true))
                })
                .child(plate("SFTP".into(), color::TEXT_TERTIARY, false))
                .when(self.conn != Conn::Ready, |d| {
                    d.child(plate("已断开".into(), color::WARN, false))
                })
                .child(div().flex_1().min_w_0())
                .child(
                    div()
                        .flex_none()
                        .max_w(px(220.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(size::CAPTION))
                        .text_color(c(color::TEXT_TERTIARY))
                        .child(if alive {
                            format!("通过标签页 {}", self.source_title)
                        } else {
                            "关联的标签页已关闭".to_string()
                        }),
                ),
        };
        row.child(inner)
    }

    fn path_row(
        &self,
        side: Side,
        width: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = self.panel(side);
        let row = div()
            .id(("cmd-path", side as usize))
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
        if let Some(Edit::Path(s, f)) = &self.edit
            && *s == side
        {
            let focused = f.focus.is_focused(window);
            return row
                .child(Self::field_box(
                    ("cmd-path-field", side as usize),
                    f,
                    focused,
                    width,
                    cx,
                ))
                .child(
                    div()
                        .flex_none()
                        .pl(px(4.0))
                        .flex()
                        .gap(px(2.0))
                        .child(keycap("↵"))
                        .child(keycap("esc")),
                )
                .into_any_element();
        }
        if p.list.path.is_empty() {
            return row
                .child(div().text_color(c(color::TEXT_TERTIARY)).child("—"))
                .into_any_element();
        }
        let all = match side {
            Side::Remote => crumbs(&p.list.path),
            Side::Local => local_crumbs(Path::new(&p.list.path)),
        };
        let inner = (width - 16.0).max(80.0);
        let (start, collapsed) = fit_crumbs(&all, inner - 24.0);
        let last = all.len() - 1;
        let mut row = row
            .cursor_text()
            .tooltip(tip("编辑路径", keys::EDIT_PATH_CAPS))
            .on_click(cx.listener(move |v, _, window, cx| {
                let f = Field::new(v.panel(side).list.path.clone(), cx.focus_handle());
                v.set_active(side, window, cx);
                v.begin_edit(Edit::Path(side, f), window, cx);
            }));
        let mut shown: Vec<usize> = vec![0];
        shown.extend(start..all.len());
        if all.len() == 1 {
            shown = vec![0];
        }
        for (n, &i) in shown.iter().enumerate() {
            if n == 1 && collapsed {
                row = row.child(
                    div()
                        .px(px(4.0))
                        .text_color(c(color::TEXT_TERTIARY))
                        .child("…"),
                );
            }
            if n > 0 {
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
                    .id(("cmd-crumb", i * 2 + side as usize))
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
                    .on_click(cx.listener(move |v, _, window, cx| {
                        cx.stop_propagation();
                        v.set_active(side, window, cx);
                        v.navigate(side, target.clone(), cx);
                        cx.notify();
                    }))
                    .child(label),
            );
        }
        row.when(p.loading, |d| {
            d.child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom(px(-1.0))
                    .h(px(2.0))
                    .bg(c(color::ACCENT).opacity(0.7)),
            )
        })
        .into_any_element()
    }

    fn field_box(
        id: (&'static str, usize),
        f: &Field,
        focused: bool,
        width: f32,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .track_focus(&f.focus)
            .key_context("TextInput")
            .on_key_down(cx.listener(Self::edit_key))
            .on_action(cx.listener(|v, _: &crate::Paste, _, cx| {
                if let (Some(e), Some(text)) = (
                    v.edit.as_mut(),
                    cx.read_from_clipboard().and_then(|i| i.text()),
                ) {
                    e.field().insert(text.lines().next().unwrap_or_default());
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
                color::CONTROL_BORDER
            }))
            .overflow_hidden()
            .whitespace_nowrap()
            .text_color(c(color::TEXT))
            .child(f.text_element(focused, (((width - 60.0) / MONO_CHAR_PX).max(8.0)) as usize))
    }

    fn edit_row(
        &self,
        side: Side,
        width: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let (label, f) = match &self.edit {
            Some(Edit::MakeDir(s, f)) if *s == side => ("新建文件夹", f),
            Some(Edit::Rename(s, _, f)) if *s == side => ("重命名为", f),
            _ => return None,
        };
        let focused = f.focus.is_focused(window);
        Some(
            div()
                .h(px(BAR_H))
                .flex_none()
                .px(px(8.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .border_b_1()
                .border_color(c(color::SEPARATOR))
                .text_size(px(size::UI_SECONDARY))
                .child(
                    div()
                        .flex_none()
                        .text_color(c(color::TEXT_SECONDARY))
                        .child(label),
                )
                .child(Self::field_box(
                    ("cmd-edit", side as usize),
                    f,
                    focused,
                    width - 80.0,
                    cx,
                ))
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .gap(px(2.0))
                        .child(keycap("↵"))
                        .child(keycap("esc")),
                )
                .into_any_element(),
        )
    }

    fn panel_body(
        &self,
        side: Side,
        width: f32,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = self.panel(side);
        let message = |icon_name: &'static str, title: String, lines: Vec<String>| {
            let mut d = div()
                .px(px(20.0))
                .pt(px(28.0))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(6.0))
                .text_size(px(size::UI_SECONDARY))
                .text_color(c(color::TEXT_SECONDARY))
                .child(icon(icon_name, 24.0, color::TEXT_TERTIARY))
                .child(
                    div()
                        .text_size(px(size::UI_TEXT))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c(color::TEXT))
                        .child(title),
                );
            for l in lines {
                d = d.child(div().max_w_full().text_center().child(l));
            }
            d.into_any_element()
        };
        if side == Side::Remote {
            match &self.conn {
                Conn::Ready => {}
                Conn::Starting | Conn::Waiting => {
                    return message(
                        "server",
                        "等待终端完成登录".into(),
                        vec!["双栏文件管理器复用当前连接，无需再次登录。".into()],
                    );
                }
                Conn::Scp(_) => {
                    return message(
                        "info",
                        "SCP 模式不支持浏览目录".into(),
                        vec![
                            "此设备不支持 SFTP，双栏文件管理器无法列出其文件夹。".into(),
                            "可在文件面板中通过路径逐个上传或下载文件，终端连接不受影响。".into(),
                        ],
                    );
                }
                Conn::Unavailable(reason) | Conn::NoSftp(reason) | Conn::Unsupported(reason) => {
                    let alive = self.source_alive() && self.fc.read(cx).can_reconnect();
                    let m = message(
                        "disconnected",
                        "已断开".into(),
                        vec![
                            reason.clone(),
                            if alive {
                                "正在进行的传输已失败，未保留写入不完整的文件。".into()
                            } else {
                                "关联的标签页已关闭，双栏文件管理器不会自行连接其他主机。".into()
                            },
                        ],
                    );
                    return if alive {
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .child(m)
                            .child(
                                div().pt(px(8.0)).child(
                                    crate::workspace::Workspace::button_kind(
                                        "cmd-reconnect",
                                        "refresh",
                                        "重新连接",
                                        crate::workspace::ButtonKind::Secondary,
                                    )
                                    .tooltip(tip("复用终端的登录状态，无需再次登录", &[]))
                                    .on_click(cx.listener(
                                        |v, _, _, cx| {
                                            v.fc.update(cx, |c, cx| c.connect(cx));
                                        },
                                    )),
                                ),
                            )
                            .into_any_element()
                    } else {
                        m
                    };
                }
            }
        }
        if let Some((path, msg)) = &p.error {
            let denied = msg.to_lowercase().contains("permission");
            return message(
                if denied { "lock" } else { "status-error" },
                if denied {
                    "Permission denied".into()
                } else {
                    "无法打开此文件夹".into()
                },
                vec![display_name(path).into_owned(), msg.clone()],
            );
        }
        let id = if side == Side::Local {
            "cmd-list-local"
        } else {
            "cmd-list-remote"
        };
        if p.list.view.is_empty() && !p.list.path.is_empty() && !p.loading {
            let mut lines = Vec::new();
            if p.list.hidden_count > 0 && !p.list.show_hidden {
                lines.push(format!(
                    "{} 个隐藏项目{}",
                    p.list.hidden_count,
                    if p.list.hidden_count == 1 { "" } else { "s" }
                ));
            }
            let m = message("folder", "此文件夹为空".into(), lines);
            return p
                .list
                .empty_with_parent_row(id, side, focused, width, m, cx);
        }
        p.list.list_element(id, side, focused, width, cx)
    }

    fn panel_footer(&self, side: Side) -> impl IntoElement + use<> {
        let p = self.panel(side);
        let n = p.list.view.len();
        let marked = p.list.targets();
        let left = if !p.list.marked.is_empty() {
            let bytes: u64 = marked.iter().filter(|e| !e.is_dir).map(|e| e.size).sum();
            format!(
                "已标记 {} / {n} 项 · {}",
                p.list.marked.len(),
                human_size(bytes)
            )
        } else if p.list.hidden_count > 0 && !p.list.show_hidden {
            format!("{n} 个项目 · 隐藏 {} 个", p.list.hidden_count)
        } else {
            format!("{n} 个项目")
        };
        let right = if p.loading {
            "正在加载…".to_string()
        } else {
            p.note.clone().unwrap_or_default()
        };
        div()
            .h(px(24.0))
            .flex_none()
            .px(px(10.0))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .border_t_1()
            .border_color(c(color::SEPARATOR))
            .text_size(px(size::CAPTION))
            .text_color(c(color::TEXT_TERTIARY))
            .child(div().flex_none().child(left))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(right),
            )
    }

    fn panel_view(
        &self,
        side: Side,
        width: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let p = self.panel(side);
        let focused = p.focus.is_focused(window);
        let show_columns = !(side == Side::Remote && self.conn != Conn::Ready) && p.error.is_none();
        let path = p.list.path.clone();
        div()
            .id(("cmd-panel", side as usize))
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(c(color::SURFACE))
            .child(self.panel_header(side, cx))
            .child(self.path_row(side, width, window, cx))
            .children(self.edit_row(side, width, window, cx))
            .when(show_columns, |d| {
                d.child(p.list.column_headers(side, Columns::for_width(width), cx))
            })
            .child(
                div()
                    .id(("cmd-list-area", side as usize))
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .pt(px(2.0))
                    .track_focus(&p.focus)
                    // Tab is a key of the list here (switch panel), not "next control" (main.rs bindings).
                    .key_context("FilesList")
                    .on_key_down(cx.listener(move |v, ev: &KeyDownEvent, window, cx| {
                        v.list_key(side, ev, window, cx)
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |v, _: &MouseDownEvent, window, cx| {
                            v.set_active(side, window, cx);
                            cx.notify();
                        }),
                    )
                    // A drop anywhere on the other panel copies into its current folder (the same card as F5).
                    .drag_over::<DraggedFiles>(move |s, d: &DraggedFiles, _, _| {
                        if d.side != side {
                            s.border_1().border_dashed().border_color(c(color::ACCENT))
                        } else {
                            s
                        }
                    })
                    .on_drop(cx.listener(move |v, d: &DraggedFiles, window, cx| {
                        if d.side != side && !path.is_empty() {
                            v.drop_files(side, None, d, window, cx);
                        }
                    }))
                    .when(p.loading, |d| d.opacity(0.6))
                    .child(self.panel_body(side, width, focused, cx)),
            )
            .child(self.panel_footer(side))
    }

    fn op_card(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let card = self.card.as_ref()?;
        let text = op_text(card);
        let prod = card.prod_rule();
        let actions = self.card_actions();
        let action = actions[1];
        let ready = card.ready();
        let armed = self.keys.armed == Some(action);
        let danger = matches!(card.kind, OpKind::Delete | OpKind::Move) || prod;
        let side_line = |line: String, ep: &Endpoint| {
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .child(icon(
                    if ep.side == Side::Local {
                        "desktop"
                    } else {
                        "server"
                    },
                    14.0,
                    color::TEXT_SECONDARY,
                ))
                .when_some(ep.env.as_deref(), |d, env| d.child(env_plate(env, true)))
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .font_family(theme::MONO_FONT)
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::TEXT))
                        .child(line),
                )
        };
        let label = if armed {
            format!("请再次点击，确认在生产环境执行：{}", text.button)
        } else {
            text.button.clone()
        };
        let mut d = div()
            .id("cmd-op-card")
            .track_focus(&self.card_focus)
            .on_key_down(cx.listener(Self::card_key))
            .mx(px(8.0))
            .my(px(6.0))
            .px(px(14.0))
            .py(px(12.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .rounded(px(size::R_LG))
            .bg(c(color::RAISED))
            .border_1()
            .border_color(c(if prod { color::PROD } else { color::BORDER }))
            .shadow(theme::elevation(2))
            .text_size(px(size::UI_TEXT))
            .text_color(c(color::TEXT))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .when(prod, |d| d.child(plate("PROD".into(), color::PROD, true)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(text.headline.clone()),
                    ),
            )
            .child(side_line(text.from.clone(), &card.from));
        if let (Some(to), Some(ep)) = (text.to.clone(), card.to.as_ref()) {
            d = d
                .child(div().pl(px(2.0)).child(icon(
                    if card.from.side == Side::Local {
                        "arrow-right"
                    } else {
                        "arrow-down"
                    },
                    14.0,
                    color::ACCENT,
                )))
                .child(side_line(to, ep));
        }
        d = d.child(
            div()
                .text_size(px(size::CAPTION))
                .text_color(c(color::TEXT_SECONDARY))
                .child(text.note.clone()),
        );
        let buttons = div()
            .pt(px(4.0))
            .flex()
            .flex_wrap()
            .gap(px(8.0))
            .child(
                card_button(
                    ("cmd-card-btn", 0),
                    "取消".into(),
                    false,
                    self.keys.selected == Some(0),
                    false,
                    true,
                )
                .on_click(
                    cx.listener(|v, _, window, cx| v.card_clicked(CardAction::Cancel, window, cx)),
                ),
            )
            .child(
                card_button(
                    ("cmd-card-btn", 1),
                    label,
                    danger,
                    self.keys.selected == Some(1),
                    armed,
                    ready,
                )
                .when(ready, |b| {
                    b.on_click(
                        cx.listener(move |v, _, window, cx| v.card_clicked(action, window, cx)),
                    )
                }),
            );
        d = d.child(buttons).child(
            div()
                .text_size(px(size::CAPTION))
                .text_color(c(color::TEXT_TERTIARY))
                .child(if prod {
                    "生产环境未选择操作，按 Enter 不执行任何操作。请按 Tab 选择按钮并确认两次，按 Esc 取消。"
                } else {
                    "Enter 执行所选操作 · Tab 或方向键选择 · Esc 取消"
                }),
        );
        Some(d.into_any_element())
    }

    fn conflict_card(
        &self,
        tm: &TransferModel,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let card: &ConflictCard = tm.conflicts.first()?;
        let id = card.id;
        let lines = conflict_lines(card, &self.label, now_secs());
        let prod = self.is_prod();
        let rest = tm.batch_rest(card);
        let mut buttons = div().flex().flex_wrap().gap(px(8.0));
        for (i, (a, label)) in [
            (CardAction::Skip, "跳过"),
            (CardAction::Rename, "保留两者"),
            (CardAction::NewerOnly, "仅更新的文件"),
            (CardAction::Overwrite, "覆盖"),
        ]
        .into_iter()
        .enumerate()
        {
            let armed = self.conflict_keys.1.armed == Some(a);
            let label = if armed {
                format!("请再次点击，确认在生产环境执行：{label}")
            } else {
                label.to_string()
            };
            buttons = buttons.child(
                card_button(
                    ("cmd-conflict-btn", i),
                    label,
                    a == CardAction::Overwrite,
                    self.conflict_keys.1.selected == Some(i),
                    armed,
                    true,
                )
                .on_click(cx.listener(move |v, _, window, cx| {
                    let prod = v.is_prod();
                    v.conflict_keys.1.selected = Some(i);
                    if let Some(a) = card_press(&mut v.conflict_keys.1, a, CONFLICT_ACTIONS, prod) {
                        v.answer_conflict(id, a, window, cx);
                    }
                    cx.notify();
                })),
            );
        }
        let on = tm.apply_all;
        Some(
            div()
                .id("cmd-conflict-card")
                .track_focus(&self.card_focus)
                .on_key_down(cx.listener(Self::conflict_key))
                .mx(px(8.0))
                .my(px(6.0))
                .px(px(14.0))
                .py(px(10.0))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .rounded(px(size::R_LG))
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
                        .when(prod, |d| d.child(plate("PROD".into(), color::PROD, true)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c(color::TEXT))
                                .child(lines.headline),
                        ),
                )
                .child(
                    // Where it goes: the file name always whole, the folder part shortened in the middle if
                    // needed, the full path in the tooltip (S8.05).
                    div()
                        .id("cmd-conflict-target")
                        .font_family(theme::MONO_FONT)
                        .text_color(c(color::TEXT_TERTIARY))
                        .tooltip(tip(display_name(&card.target).into_owned(), &[]))
                        .child(conflict_target_line(
                            card,
                            ((self.width.get() - 48.0) / MONO_CHAR_PX).max(16.0) as usize,
                        )),
                )
                .child(
                    div()
                        .text_color(c(color::TEXT_SECONDARY))
                        .child(lines.existing),
                )
                .child(
                    div()
                        .text_color(c(color::TEXT_SECONDARY))
                        .child(lines.incoming),
                )
                .child(buttons)
                .when(rest > 0, |d| {
                    d.child(
                        div()
                            .id("cmd-apply-all")
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .cursor_pointer()
                            .text_color(c(color::TEXT_SECONDARY))
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.fc.update(cx, |c, cx| c.toggle_apply_all(cx))
                            }))
                            .child(icon(
                                if on { "check" } else { "minus" },
                                12.0,
                                if on {
                                    color::ACCENT
                                } else {
                                    color::TEXT_TERTIARY
                                },
                            ))
                            .child(if prod {
                                "应用于其余项目（A）；生产环境仍会逐次确认覆盖".to_string()
                            } else if card.folder.is_some() {
                                "应用于此文件夹及本批次其余项目（A）".to_string()
                            } else {
                                format!("应用于本批次其余 {rest} 项（A）")
                            }),
                    )
                })
                .into_any_element(),
        )
    }

    /// The shared queue of this connection (the same rows the Files dock shows).
    fn queue(&self, tm: &TransferModel, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if tm.active.is_empty() && tm.history.is_empty() {
            return None;
        }
        let mut rows = div().flex().flex_col();
        for t in &tm.active {
            let id = t.id;
            let frac = if t.total > 0 {
                (t.done as f32 / t.total as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let what = match t.folder {
                Some((done, seen)) => format!("{done} / {seen}+ 个文件"),
                None if t.total == 0 && t.done == 0 => "queued".into(),
                None => format!("{} / {}", human_size(t.done), human_size(t.total)),
            };
            rows =
                rows.child(
                    div()
                        .px(px(10.0))
                        .py(px(3.0))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .text_size(px(size::UI_SECONDARY))
                        .child(icon(
                            if t.upload { "arrow-up" } else { "arrow-down" },
                            14.0,
                            color::TEXT_SECONDARY,
                        ))
                        .child(
                            div()
                                .w(px(180.0))
                                .flex_none()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_color(c(color::TEXT))
                                .child(display_name(&t.name).into_owned()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .h(px(2.0))
                                .rounded(px(1.0))
                                .bg(c(color::SEPARATOR))
                                .child(
                                    div()
                                        .h_full()
                                        .w(relative(frac))
                                        .rounded(px(1.0))
                                        .bg(c(color::ACCENT)),
                                ),
                        )
                        .child(
                            div()
                                .flex_none()
                                .font_family(theme::MONO_FONT)
                                .text_size(px(size::TAG))
                                .text_color(c(color::TEXT_SECONDARY))
                                .child(what),
                        )
                        .child(
                            div()
                                .id(("cmd-cancel", id as usize))
                                .size(px(20.0))
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(size::R_SM))
                                .cursor_pointer()
                                .hover(|s| s.bg(c(color::HOVER)))
                                .tooltip(tip("取消传输", &[]))
                                .on_click(cx.listener(move |v, _, _, cx| {
                                    v.fc.update(cx, |c, _| c.cancel(id))
                                }))
                                .child(icon("close", 12.0, color::TEXT_SECONDARY)),
                        ),
                );
        }
        for f in tm.history.iter().take(5) {
            let (icon_name, col, detail) = match &f.outcome {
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
                Outcome::Skipped(w) => ("info", color::TEXT_TERTIARY, format!("已跳过：{w}")),
                Outcome::Cancelled => ("close", color::TEXT_TERTIARY, "cancelled".into()),
            };
            rows = rows.child(
                div()
                    .h(px(22.0))
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(px(size::CAPTION))
                    .child(icon(icon_name, 14.0, col))
                    .child(
                        div()
                            .w(px(180.0))
                            .flex_none()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_color(c(color::TEXT_SECONDARY))
                            .child(display_name(&f.name).into_owned()),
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
        Some(
            div()
                .id("cmd-queue")
                .flex_none()
                .max_h(px(140.0))
                .overflow_y_scroll()
                .border_t_1()
                .border_color(c(color::SEPARATOR))
                .bg(c(color::SURFACE))
                .py(px(2.0))
                .child(rows)
                .into_any_element(),
        )
    }

    /// The function bar: every F-key action as a button with its keycaps (the mouse and discoverability route).
    fn function_bar(&self, narrow: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let enabled = self.card.is_none();
        let item = |i: usize,
                    key: &'static str,
                    label: &'static str,
                    alias: &'static [&'static str],
                    cmd: Cmd,
                    cx: &mut Context<Self>| {
            div()
                .id(("cmd-fn", i))
                .h(px(28.0))
                .px(px(8.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .rounded(px(size::R_MD))
                .text_size(px(size::UI_SECONDARY))
                .text_color(c(color::TEXT_SECONDARY))
                .when(enabled, |d| {
                    d.cursor_pointer()
                        .hover(|s| s.bg(c(color::HOVER)).text_color(c(color::TEXT)))
                })
                .when(!enabled, |d| d.opacity(0.45))
                .tooltip(tip(label, alias))
                .child(keycap(key))
                .child(label)
                .when(enabled, |d| {
                    d.on_click(cx.listener(move |v, _, window, cx| {
                        let side = v.active;
                        match cmd {
                            Cmd::Copy | Cmd::Move => {
                                let kind = if cmd == Cmd::Copy {
                                    OpKind::Copy
                                } else {
                                    OpKind::Move
                                };
                                let items = v.panel(side).list.targets();
                                v.begin_transfer(kind, side, items, None, window, cx);
                            }
                            Cmd::MakeDir => {
                                let f = Field::new(String::new(), cx.focus_handle());
                                v.begin_edit(Edit::MakeDir(side, f), window, cx);
                            }
                            Cmd::Delete => v.begin_delete(side, window, cx),
                            Cmd::Refresh => v.refresh(side, cx),
                            Cmd::SwitchPanel => v.set_active(side.other(), window, cx),
                            Cmd::Mark => v.panel_mut(side).list.toggle_mark_and_advance(),
                            _ => {}
                        }
                        cx.notify();
                    }))
                })
        };
        div()
            .h(px(36.0))
            .flex_none()
            .px(px(8.0))
            .flex()
            .items_center()
            .gap(px(4.0))
            .overflow_hidden()
            .border_t_1()
            .border_color(c(color::SEPARATOR))
            .bg(c(color::APP))
            .child(item(0, "F5", "复制", aliases::COPY_CAPS, Cmd::Copy, cx))
            .child(item(1, "F6", "移动", aliases::MOVE_CAPS, Cmd::Move, cx))
            .child(item(
                2,
                "F7",
                "新建文件夹",
                aliases::NEW_FOLDER_CAPS,
                Cmd::MakeDir,
                cx,
            ))
            .child(item(3, "F8", "删除", aliases::DELETE_CAPS, Cmd::Delete, cx))
            .when(!narrow, |d| {
                d.child(div().flex_1())
                    .child(item(4, "⇥", "切换面板", &[], Cmd::SwitchPanel, cx))
                    .child(item(5, "␣", "标记", &["Ins"], Cmd::Mark, cx))
            })
    }

    /// Narrow windows: which panel is shown, with both identities named.
    fn switcher(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mut track = div()
            .m(px(6.0))
            .p(px(2.0))
            .flex()
            .gap(px(2.0))
            .rounded(px(size::R_LG))
            .bg(c(color::APP));
        for side in [Side::Local, Side::Remote] {
            let name = match side {
                Side::Local => "本机".to_string(),
                Side::Remote => self.label.clone(),
            };
            track = track.child(
                segment(("cmd-seg", side as usize), self.active == side)
                    .flex_1()
                    .min_w_0()
                    .child(icon(
                        if side == Side::Local {
                            "desktop"
                        } else {
                            "server"
                        },
                        14.0,
                        color::TEXT_SECONDARY,
                    ))
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(name),
                    )
                    .when(side == Side::Remote, |d| {
                        d.when_some(self.environment.as_deref(), |d, env| {
                            d.child(env_plate(env, true))
                        })
                    })
                    .on_click(cx.listener(move |v, _, window, cx| {
                        v.set_active(side, window, cx);
                        cx.notify();
                    })),
            );
        }
        track
    }
}

impl Render for CommanderView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tm = self.fc.read(cx).transfers.clone();
        self.sync_conflict(&tm, window, cx);
        let width = self.width.get();
        let narrow = width < NARROW_W;
        let measure = self.width.clone();
        let entity = cx.entity().downgrade();
        let panel_w = if narrow { width } else { (width - 1.0) / 2.0 };
        let card = self.op_card(cx);
        let conflict = if card.is_none() {
            self.conflict_card(&tm, cx)
        } else {
            None
        };
        let mut panels = div().flex_1().min_h_0().flex();
        if narrow {
            panels = panels.child(self.panel_view(self.active, panel_w, window, cx));
        } else {
            panels = panels
                .child(self.panel_view(Side::Local, panel_w, window, cx))
                .child(
                    div()
                        .w(px(1.0))
                        .h_full()
                        .flex_none()
                        .bg(c(color::SEPARATOR)),
                )
                .child(self.panel_view(Side::Remote, panel_w, window, cx));
        }
        div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(c(color::TERMINAL))
            .font_family(theme::UI_FONT)
            .text_size(px(size::UI_TEXT))
            .child(
                div().absolute().top_0().left_0().size_full().child(
                    canvas(
                        move |bounds, _, cx| {
                            let w = f32::from(bounds.size.width);
                            if (w - measure.get()).abs() > 0.5 {
                                measure.set(w);
                                let _ = entity.update(cx, |_, cx| cx.notify());
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .size_full(),
                ),
            )
            .when(narrow, |d| d.child(self.switcher(cx)))
            .when_some(self.notice.clone(), |d, n| {
                d.child(
                    div()
                        .flex_none()
                        .px(px(12.0))
                        .py(px(6.0))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .bg(c(color::RAISED))
                        .border_b_1()
                        .border_color(c(color::SEPARATOR))
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::TEXT_SECONDARY))
                        .child(icon("info", 14.0, color::WARN))
                        .child(div().flex_1().min_w_0().child(n))
                        .child(
                            div()
                                .id("cmd-notice-close")
                                .size(px(20.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(size::R_SM))
                                .cursor_pointer()
                                .hover(|s| s.bg(c(color::HOVER)))
                                .on_click(cx.listener(|v, _, _, cx| {
                                    v.notice = None;
                                    cx.notify();
                                }))
                                .child(icon("close", 12.0, color::TEXT_TERTIARY)),
                        ),
                )
            })
            .child(panels)
            .children(card)
            .children(conflict)
            .children(self.queue(&tm, cx))
            .child(self.function_bar(narrow, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, is_dir: bool, size: u64) -> FileEntry {
        FileEntry {
            name: name.into(),
            is_dir,
            is_symlink: false,
            size,
            mtime: None,
            permissions: None,
        }
    }

    fn local_ep(path: &str) -> Endpoint {
        Endpoint {
            side: Side::Local,
            identity: "本机".into(),
            env: None,
            path: path.into(),
        }
    }

    fn remote_ep(path: &str, env: Option<&str>) -> Endpoint {
        Endpoint {
            side: Side::Remote,
            identity: "deploy@web01:22".into(),
            env: env.map(str::to_string),
            path: path.into(),
        }
    }

    fn card(kind: OpKind, from: Endpoint, to: Option<Endpoint>) -> OpCard {
        OpCard {
            kind,
            items: vec![entry("app.tar.gz", false, 4096), entry("conf", true, 0)],
            from,
            to,
            count: None,
        }
    }

    #[test]
    fn the_key_map_is_total_commander_with_safe_aliases() {
        assert_eq!(command_for("tab"), Some(Cmd::SwitchPanel));
        assert_eq!(command_for("enter"), Some(Cmd::Open));
        assert_eq!(command_for("backspace"), Some(Cmd::Up));
        assert_eq!(command_for("space"), Some(Cmd::Mark));
        assert_eq!(command_for("insert"), Some(Cmd::Mark));
        assert_eq!(command_for("f5"), Some(Cmd::Copy));
        assert_eq!(
            command_for("f6"),
            Some(Cmd::Move),
            "UI_SPEC §6 amendment: F6 is Move in a Commander list"
        );
        assert_eq!(
            command_for("shift-f6"),
            None,
            "Shift+F6 stays region cycling"
        );
        assert_eq!(command_for("cmd-f6"), None);
        assert_eq!(command_for("ctrl-f6"), None);
        assert_eq!(command_for("f7"), Some(Cmd::MakeDir));
        assert_eq!(command_for("f8"), Some(Cmd::Delete));
        assert_eq!(command_for("f2"), Some(Cmd::Rename));
        assert_eq!(command_for(keys::REFRESH), Some(Cmd::Refresh));
        assert_eq!(command_for(keys::SELECT_ALL), Some(Cmd::MarkAll));
        assert_eq!(command_for("shift-down"), Some(Cmd::Extend(1)));
        // Every F-key action has a non-F chord (MacBooks need Fn for F-keys), none of them a terminal or AltGr chord.
        for (alias, cmd) in [
            (aliases::COPY, Cmd::Copy),
            (aliases::MOVE, Cmd::Move),
            (aliases::NEW_FOLDER, Cmd::MakeDir),
            (keys::DELETE, Cmd::Delete),
        ] {
            assert_eq!(command_for(alias), Some(cmd), "{alias}");
            assert!(!alias.starts_with("ctrl-alt"), "{alias}");
            // BUG-048: Alt+Shift switches the layout on Windows and many Linux desktops.
            assert!(
                !(alias.contains("alt-") && alias.contains("shift-")),
                "{alias}"
            );
        }
        assert_eq!(command_for("x"), None, "a letter is a jump, not a command");
    }

    #[test]
    fn the_card_names_both_identities_and_paths() {
        let c = card(
            OpKind::Copy,
            local_ep("/Users/me/build"),
            Some(remote_ep("/srv/app", Some("prod"))),
        );
        let t = op_text(&c);
        assert_eq!(t.headline, "复制 2 个项目（4.0 KB 及文件夹）");
        assert_eq!(t.from, "来源：本机: /Users/me/build");
        assert_eq!(t.to.as_deref(), Some("目标：deploy@web01:22: /srv/app"));
        let m = card(
            OpKind::Move,
            remote_ep("/var/log", None),
            Some(local_ep("/tmp")),
        );
        let t = op_text(&m);
        assert!(t.headline.starts_with("移动"));
        assert!(
            t.from.contains("deploy@web01:22")
                && t.to.as_deref().is_some_and(|x| x.contains("本机"))
        );
        assert!(t.note.contains("校验通过后才删除"), "{}", t.note);
        // Hostile names are shown escaped on the card too.
        let evil = OpCard {
            items: vec![entry("x\u{202E}gpj.exe", false, 1)],
            ..c
        };
        assert!(op_text(&evil).headline.contains("\\u{202E}"));
    }

    #[test]
    fn prod_is_where_a_keystroke_writes_or_deletes() {
        let to_prod = card(
            OpKind::Copy,
            local_ep("/a"),
            Some(remote_ep("/b", Some("prod"))),
        );
        let from_prod = card(
            OpKind::Copy,
            remote_ep("/b", Some("production")),
            Some(local_ep("/a")),
        );
        let move_from_prod = card(
            OpKind::Move,
            remote_ep("/b", Some("PROD")),
            Some(local_ep("/a")),
        );
        let delete_on_prod = card(OpKind::Delete, remote_ep("/b", Some("prod")), None);
        let staging = card(
            OpKind::Copy,
            local_ep("/a"),
            Some(remote_ep("/b", Some("staging"))),
        );
        assert!(to_prod.prod_rule());
        assert!(!from_prod.prod_rule(), "copying from PROD writes only here");
        assert!(move_from_prod.prod_rule(), "a move deletes on PROD");
        assert!(delete_on_prod.prod_rule());
        assert!(!staging.prod_rule());
        assert_eq!(to_prod.default_button(), None, "no Enter default on PROD");
        assert_eq!(
            staging.default_button(),
            Some(1),
            "off PROD Enter runs the copy"
        );
        let permanent = card(OpKind::Delete, local_ep("/a"), None);
        assert_eq!(
            permanent.default_button(),
            Some(0),
            "a permanent delete defaults to Cancel"
        );
        let trash = card(OpKind::Trash, local_ep("/a"), None);
        assert_eq!(trash.default_button(), Some(1));
    }

    #[test]
    fn prod_needs_the_second_press_and_enter_replay_does_nothing() {
        let c = card(
            OpKind::Copy,
            local_ep("/a"),
            Some(remote_ep("/b", Some("prod"))),
        );
        let actions = [CardAction::Cancel, c.action()];
        let mut k = CardKeys {
            selected: c.default_button(),
            armed: None,
        };
        // Enter pressed (or replayed) right after the card opens: nothing is selected, nothing runs.
        for _ in 0..3 {
            assert_eq!(card_input(&mut k, NavKey::Press, &actions, true), None);
        }
        // Tab to the button: the first press arms, the second runs.
        card_input(&mut k, NavKey::Move(1), &actions, true);
        assert_eq!(k.selected, Some(0));
        card_input(&mut k, NavKey::Move(1), &actions, true);
        assert_eq!(k.selected, Some(1));
        assert_eq!(card_input(&mut k, NavKey::Press, &actions, true), None);
        assert_eq!(k.armed, Some(CardAction::Copy));
        // Moving away disarms.
        card_input(&mut k, NavKey::Move(1), &actions, true);
        card_input(&mut k, NavKey::Move(1), &actions, true);
        assert_eq!(
            card_input(&mut k, NavKey::Press, &actions, true),
            None,
            "armed again, not run"
        );
        assert_eq!(
            card_input(&mut k, NavKey::Press, &actions, true),
            Some(CardAction::Copy)
        );
        // Escape always takes the safe way out.
        assert_eq!(
            card_input(&mut k, NavKey::Cancel, &actions, true),
            Some(CardAction::Cancel)
        );
        // Off PROD, Enter on the default runs it at once.
        let mut k = CardKeys {
            selected: Some(1),
            armed: None,
        };
        assert_eq!(
            card_input(&mut k, NavKey::Press, &actions, false),
            Some(CardAction::Copy)
        );
        // A click on PROD arms too.
        let mut k = CardKeys::default();
        assert_eq!(card_press(&mut k, CardAction::Copy, &actions, true), None);
        assert_eq!(
            card_press(&mut k, CardAction::Copy, &actions, true),
            Some(CardAction::Copy)
        );
    }

    #[test]
    fn a_folder_delete_waits_for_its_count() {
        let mut c = card(OpKind::Delete, remote_ep("/srv", None), None);
        c.count = Some((7, None));
        assert!(!c.ready());
        assert!(op_text(&c).headline.contains("正在统计"));
        c.count = Some((7, Some((12, false))));
        assert!(c.ready());
        assert!(op_text(&c).headline.contains("共 12 个项目"));
        c.count = Some((7, Some((10_000, true))));
        assert!(!c.ready(), "too big: nothing can be pressed");
        let local = card(OpKind::Delete, local_ep("/tmp/x"), None);
        assert!(op_text(&local).note.contains("永久"));
    }
}
