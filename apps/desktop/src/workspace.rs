//! The window: Sessions sidebar, tab bar, the active pane (terminal or tool tab), status bar, and the quick-connect box.

use crate::about::{self, AboutView};
use crate::assets::icon;
use crate::commander::CommanderView;
use crate::connect::{self, SshTarget};
use crate::credentials_view::CredentialsView;
use crate::file_conn::FileConn;
use crate::files_panel::{FilesEvent, FilesPanel};
use crate::keys_view::KeysView;
use crate::nettools_view::NettoolsView;
use crate::run_on_view::RunOnView;
use crate::session_editor::{EditorEvent, SessionEditor};
use crate::splits::Splits;
use crate::terminal_view::{Identity, PaneAction, TerminalEvent, TerminalView};
use crate::text_input::TextInput;
use crate::theme::{self, c, color, size};
use crate::tunnels_view::TunnelsView;
use crate::*;
use gpui::{
    AnyView, App, Context, Entity, FocusHandle, Focusable, FontWeight, KeyDownEvent, MouseButton,
    MouseDownEvent, Subscription, Window, div, prelude::*, px,
};
use myxterm_sessions::{Entry, Kind, Store, ssh_config};
use myxterm_terminal::{Command, StreamSpec};

/// How long quitting waits for session logs to reach the disk (F-SEC-3).
const LOG_FLUSH_AT_QUIT: std::time::Duration = std::time::Duration::from_secs(2);
const SIDEBAR_W: f32 = 260.0;

/// Sidebar width: 260 px, narrower in small windows (never below 200) so the content keeps room.
fn sidebar_w(window: &Window) -> f32 {
    (f32::from(window.viewport_size().width) * 0.3).clamp(200.0, SIDEBAR_W)
}
const ROW_H: f32 = 28.0;
/// APP_REVIEW_R1 #9: room under the Hosts page's last card row or list row, so the fixed 24 px status bar never
/// cuts it (16-24 px asked; one spacer element, so it counts in the scroll extent whatever the padding rules).
const HOME_SCROLL_END: f32 = 24.0;
/// Room for the macOS traffic lights in the transparent title bar.
const TRAFFIC_LIGHTS_W: f32 = 78.0;

#[path = "command_bar.rs"]
mod command_bar;
#[path = "env_labels_page.rs"]
mod env_labels_page;
#[path = "import_view.rs"]
mod import_view;
#[path = "pane_split.rs"]
mod pane_split;
#[path = "settings_page.rs"]
mod settings_page;
#[path = "sidebar_tree.rs"]
mod sidebar_tree;
#[path = "tab_menu_view.rs"]
mod tab_menu_view;
#[path = "toasts.rs"]
pub(crate) mod toasts;
#[path = "update_view.rs"]
mod update_view;
#[path = "workspaces_view.rs"]
mod workspaces_view;

/// The restart sheet's Cancel kind (for the contrast / opacity test in `updates.rs`).
#[cfg(test)]
pub(crate) fn update_view_sheet_cancel() -> ButtonKind {
    update_view::SHEET_CANCEL
}
use command_bar::MENU_IDS;

struct PaletteState {
    input: Entity<TextInput>,
    /// The row Enter acts on. A tab, a command or a typed `user@host` first is preselected; a saved host only when the
    /// filter left just that one and it isn't PROD (S5.07); otherwise not
    /// (it can be PROD, and Enter right after opening must never connect anywhere: UI_SPEC §5, design review R3 P3).
    selected: Option<usize>,
    /// The open-tab list (the tab bar's "N open" button, APP_REVIEW_R1 #6): only tabs, all of them, in bar order.
    tabs_only: bool,
    /// The session selected when the palette opened: "Edit selected session…" acts on it, the same selection the
    /// menu bar item uses (owner review 2026-11-30: the palette entry did nothing after a sidebar selection).
    session: Option<String>,
}

// One palette row (shared with the pure ranking in `palette.rs`, where it is tested).
use crate::palette::Item as PaletteItem;

/// The palette's placeholder when it opens as "the box" (⌘K) and when the bar's Connect button opens it (R3 P4).
const PALETTE_PLACEHOLDER: &str = "搜索标签页、主机或命令，也可输入 user@host";
const CONNECT_PLACEHOLDER: &str = "输入 user@host、ssh 命令或已保存的名称";

/// The entity a terminal or saved (cold) tab takes its key from. It holds nothing.
struct TabMark;

/// Ids for terminal and cold tabs that stay put while panes come and go: the key (`Tab::key`) that the close sheet,
/// the tab menu, rename, drag, the palette's "most recent first" and the bulk-connect queue find the tab by.
///
/// BUG-091: every other tab's key is its view's `EntityId`, and these ids used to come from a counter that started
/// at 2^32, which is where GPUI's entity ids are (slot index | slot version << 32, version 1 the first time a slot is
/// used). The n-th terminal tab could get the key of the entity in slot n, such as the About tab, and a close of the
/// live PROD tab then showed and acted on "Close “About MyXterm”?". The id is now an `EntityId` too, taken from
/// GPUI's one allocator: two tabs never share a key, and the id of an entity, once handed out, is never handed out
/// again (its slot's version changes when it is freed; GPUI's weak handles rely on that). The fixed keys of the
/// singleton tabs (0 to 3) are below every `EntityId`, whose version is never 0.
fn next_tab_uid(cx: &mut App) -> u64 {
    cx.new(|_| TabMark).entity_id().as_u64()
}

/// One terminal in a tab. A tab holds one or more panes (split view).
struct Pane {
    view: Entity<TerminalView>,
    session: Option<String>,
    /// Files panel bound to this pane's host for its lifetime (created on first use, or by itself: files_auto).
    files: Option<Entity<FilesPanel>>,
    /// The pane's SFTP connection (engine, queue, conflicts), shared by its Files dock and any Commander tab opened
    /// from it (FTP_COMMANDER_R1 M2).
    conn: Option<Entity<FileConn>>,
    /// Built-in-engine panes: the seat of the pane's connection, for Files over the same connection.
    link: Option<myxterm_sshterm::EngineLink>,
    /// The user toggled the Files dock on this pane ("Open Files automatically" mode only).
    dock: Option<bool>,
    /// What the automatic Files rule said when this pane opened or the user last acted on it (files_auto::decide).
    /// Written nowhere else: an SFTP answer never moves the dock under a running program (BUG-075).
    auto_dock: bool,
}

/// How a tab's panes are arranged (MobaXterm-style split layouts).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// Side by side.
    Columns,
    /// Stacked.
    Rows,
    /// Near-square grid (2×2, 3×2 …).
    Grid,
}

/// Panes per tab; beyond this a split is refused (each pane is a PTY + connection).
const MAX_PANES: usize = 9;

struct TermTab {
    /// Stable identity for the tab-recency list (see `next_tab_uid`).
    uid: u64,
    panes: Vec<Pane>,
    focused: usize,
    layout: Layout,
    /// Multi-input: keystrokes and pastes in the focused pane go to every pane of this tab.
    broadcast: bool,
    /// PROD panes receive multi-input only when explicitly included (UI_SPEC §5; UI review R2 B1).
    broadcast_prod: bool,
    /// Split sizes (APP_REVIEW_R1 #4). In memory with the tab: saved workspaces keep the layout, not the sizes.
    splits: Splits,
    /// The pane area's size in px from the last frame (written at prepaint), for keyboard resize limits and the
    /// 80-column check.
    area: std::rc::Rc<std::cell::Cell<Option<(f32, f32)>>>,
    /// The "narrower than 80 columns" note was shown for this tab (UI_SPEC §1: warn once).
    narrow_warned: bool,
}

/// Panes per row for `n` panes in `layout`.
fn layout_cols(layout: Layout, n: usize) -> usize {
    match layout {
        Layout::Columns => n,
        Layout::Rows => 1,
        Layout::Grid => (n as f32).sqrt().ceil() as usize,
    }
    .max(1)
}

impl TermTab {
    /// A tab of `panes` in `layout` with equal split sizes and multi-input off.
    fn new(uid: u64, panes: Vec<Pane>, focused: usize, layout: Layout) -> Self {
        let mut t = Self {
            uid,
            panes,
            focused,
            layout,
            broadcast: false,
            broadcast_prod: false,
            splits: Splits::default(),
            area: Default::default(),
            narrow_warned: false,
        };
        t.fit_splits();
        t
    }

    /// A new tab with one pane.
    fn single(pane: Pane, cx: &mut App) -> Self {
        Self::new(next_tab_uid(cx), vec![pane], 0, Layout::Columns)
    }

    /// Panes per row in the current layout.
    fn cols(&self) -> usize {
        layout_cols(self.layout, self.panes.len())
    }

    /// Makes the split sizes belong to the current arrangement (equal shares if it changed some other way).
    fn fit_splits(&mut self) {
        let (cols, n) = (self.cols(), self.panes.len());
        self.splits.fit(cols, n);
    }

    fn pane(&self) -> &Pane {
        &self.panes[self.focused.min(self.panes.len() - 1)]
    }

    fn pane_mut(&mut self) -> &mut Pane {
        let i = self.focused.min(self.panes.len() - 1);
        &mut self.panes[i]
    }
}

enum Tab {
    Home,
    Terminal(TermTab),
    About(Entity<AboutView>),
    Credentials(Entity<CredentialsView>),
    Tunnels(Entity<TunnelsView>),
    NetTools(Entity<NettoolsView>),
    /// SSH keys, agent and known hosts (SSH-014, SSH-111).
    Keys(Entity<KeysView>),
    /// Run command on hosts (AUTO-002): one tab; a run never blocks the window.
    RunOn(Entity<RunOnView>),
    /// The Settings page (APP-007), rendered by the workspace (it owns the settings).
    Settings,
    /// Two-panel Commander over an SSH tab's connection (SFTP-005).
    Commander(Entity<CommanderView>),
    /// A remote desktop in a tab (PROTO-003, experimental): one helper process per tab.
    Rdp(Entity<crate::rdp_view::RdpView>),
    /// The Updates page (UPD-001/002), rendered by the workspace (it owns the updater).
    Updates,
    /// A saved tab that has not connected yet (WS-001 cold tabs): identity and layout only, no process, no socket.
    Cold(workspaces_view::ColdTab),
    /// The Workspaces page (WS-001), rendered by the workspace (it owns the saved workspaces).
    Workspaces,
}

/// The last component of a working directory for a tab title: `~` for the home directory, `/` for the root.
fn dir_label(path: &str, home: Option<&str>) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".into();
    }
    if home.is_some_and(|h| h.trim_end_matches('/') == trimmed) {
        return "~".into();
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_string()
}

impl Tab {
    /// Stable key for the tab-recency list.
    fn key(&self) -> u64 {
        match self {
            Tab::Home => 0,
            Tab::Settings => 1,
            Tab::Updates => 2,
            Tab::Workspaces => 3,
            Tab::Cold(t) => t.uid,
            Tab::Terminal(t) => t.uid,
            Tab::About(v) => v.entity_id().as_u64(),
            Tab::Credentials(v) => v.entity_id().as_u64(),
            Tab::Tunnels(v) => v.entity_id().as_u64(),
            Tab::NetTools(v) => v.entity_id().as_u64(),
            Tab::Keys(v) => v.entity_id().as_u64(),
            Tab::RunOn(v) => v.entity_id().as_u64(),
            Tab::Commander(v) => v.entity_id().as_u64(),
            Tab::Rdp(v) => v.entity_id().as_u64(),
        }
    }

    /// Title of a tool tab (terminal tabs: `Workspace::tab_title`, which knows session names).
    fn tool_title(&self, cx: &App) -> String {
        match self {
            Tab::Terminal(t) => t.pane().view.read(cx).title().to_string(),
            Tab::About(_) => "关于 MyXterm".into(),
            Tab::Credentials(_) => "凭据".into(),
            Tab::Tunnels(_) => "隧道".into(),
            Tab::NetTools(_) => "网络工具".into(),
            Tab::Keys(_) => "SSH 密钥".into(),
            Tab::RunOn(_) => "在多台主机上运行".into(),
            Tab::Settings => "设置".into(),
            Tab::Updates => "更新".into(),
            Tab::Workspaces => "工作区".into(),
            Tab::Cold(_) => "尚未连接".into(),
            Tab::Commander(v) => v.read(cx).title(),
            Tab::Rdp(v) => v.read(cx).title(),
            Tab::Home => "主机".into(),
        }
    }

    fn view(&self) -> Option<AnyView> {
        match self {
            Tab::About(v) => Some(v.clone().into()),
            Tab::Credentials(v) => Some(v.clone().into()),
            Tab::Tunnels(v) => Some(v.clone().into()),
            Tab::NetTools(v) => Some(v.clone().into()),
            Tab::Keys(v) => Some(v.clone().into()),
            Tab::RunOn(v) => Some(v.clone().into()),
            Tab::Settings | Tab::Updates | Tab::Workspaces | Tab::Cold(_) => None,
            Tab::Commander(v) => Some(v.clone().into()),
            Tab::Rdp(v) => Some(v.clone().into()),
            Tab::Terminal(_) | Tab::Home => None,
        }
    }

    fn icon(&self, cx: &App) -> &'static str {
        match self {
            Tab::Home => "home",
            Tab::About(_) => "info",
            Tab::Credentials(_) => "key",
            Tab::Tunnels(_) => "link",
            Tab::NetTools(_) => "globe",
            Tab::Keys(_) => "lock",
            Tab::RunOn(_) => "server",
            Tab::Settings => "gear",
            Tab::Updates => "arrow-down",
            Tab::Workspaces => "grid",
            Tab::Cold(t) => t.icon,
            Tab::Commander(_) => "columns",
            Tab::Rdp(_) => kind_icon(Kind::Rdp),
            Tab::Terminal(t) if t.panes.len() > 1 => "grid",
            // The focused pane's kind, in the same glyph family as the sidebar (SESSION_TREE_R1 §3.3).
            Tab::Terminal(t) => match t.pane().view.read(cx).identity() {
                Identity::Local { .. } => kind_icon(Kind::Local),
                Identity::Ssh(_) => kind_icon(Kind::Ssh),
                Identity::Serial { .. } => kind_icon(Kind::Serial),
                Identity::Telnet { .. } => kind_icon(Kind::Telnet),
                Identity::Mosh { .. } => kind_icon(Kind::Mosh),
            },
        }
    }
}

/// What a right-click menu acts on.
#[derive(Clone)]
enum MenuTarget {
    Session(String),
    Folder(Vec<String>),
    /// The "Import" button's source picker.
    Import,
    /// One menu of the menu bar (index into `palette::MENUS`): its commands with their shortcuts.
    Menu(usize),
    /// The menu titles folded into ☰ when the window is too narrow for them.
    Menus,
    /// The command bar's "»": the buttons from this index on, which didn't fit.
    Overflow(usize),
    /// The command bar's theme picker (owner request: light/dark one click away).
    Theme,
    /// A tab's right-click menu, by the tab's key (`Tab::key`), never its position (TAB_MENU_R1 M1): a tab opened or
    /// closed while the menu is up can't retarget it to another host.
    Tab(u64),
    /// The tab strip's empty area and the Hosts tab: new terminal / session / connect.
    Strip,
}

/// DES-007 §5.1.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ButtonKind {
    Primary,
    Secondary,
    Ghost,
    Danger,
}

#[derive(Clone, Copy)]
pub(crate) enum ImportSource {
    MobaXterm,
    Putty,
    SecureCrt,
}

impl ImportSource {
    fn name(self) -> &'static str {
        match self {
            ImportSource::MobaXterm => "MobaXterm",
            ImportSource::Putty => "PuTTY",
            ImportSource::SecureCrt => "SecureCRT",
        }
    }
}

struct ContextMenu {
    target: MenuTarget,
    at: gpui::Point<gpui::Pixels>,
}

/// An inline tab rename in progress (Enter commits, Esc cancels, leaving the field commits; empty restores the
/// automatic title).
struct TabRename {
    key: u64,
    input: Entity<TextInput>,
    _blur: gpui::Subscription,
}

pub struct Workspace {
    tabs: Vec<Tab>,
    editor: Option<Entity<SessionEditor>>,
    /// A PROD tab's multi-input was requested once; the next toggle turns it on.
    broadcast_armed: bool,
    /// Tabs waiting for "close anyway?" because they hold live sessions, by key (TAB_MENU_R1 M1: resolved when the
    /// sheet is answered, so a tab opened or closed meanwhile never shifts the close onto another tab).
    pending_close: Option<Vec<u64>>,
    /// The tunnel manager outlives its tab: closing the tab never stops running tunnels.
    tunnels: Option<Entity<TunnelsView>>,
    /// RDP/VNC launcher (SESS-111), created on first use; owns the tunnels it starts.
    desktops: Option<Entity<crate::remote_desktop::Launcher>>,
    /// "RDP client" in Settings (PROTO-003): the built-in tab (default) or the system app; a session can override it.
    rdp_client: crate::app_settings::RdpClient,
    rdp_clipboard: bool,
    /// "Option as Meta" in Settings (S14.02); the terminals read the app-wide copy in `terminal_view`.
    pub(crate) option_as_meta: crate::app_settings::OptionAsMeta,
    /// Saved session id of each RDP tab (by view entity).
    rdp_ids: std::collections::HashMap<gpui::EntityId, String>,
    /// The pending close is a quit (⌘Q / Ctrl+Shift+Q with live sessions).
    pending_quit: bool,
    /// The close sheet went away by itself (every tab it was about closed): the next frame gives the keyboard back
    /// to the active tab if the sheet still had it.
    close_refocus: bool,
    /// The one box (⌘K / Ctrl+Shift+K, alias ⌘⇧P): open tabs, hosts, commands and user@host in one fuzzy list.
    palette: Option<PaletteState>,
    /// Hosts tab layout: Some(true) = list, Some(false) = cards, None = automatic (list above 200 hosts).
    home_list: Option<bool>,
    /// The Hosts page's rows for the current store and filter (sorted once per store change, never per frame).
    home_order: std::cell::RefCell<crate::host_index::HomeOrder>,
    /// Where the Hosts page's card column and list are scrolled: PageUp / PageDown in the search box move them (BUG-080).
    home_scroll: gpui::ScrollHandle,
    home_list_scroll: gpui::UniformListScrollHandle,
    /// The palette's host texts and the scored hosts of its last query (scored once per keystroke).
    palette_hosts: std::cell::RefCell<crate::host_index::PaletteHosts>,
    theme_choice: crate::app_settings::ThemeChoice,
    /// Command bar (DES-006): a layout row when pinned; when unpinned it takes no space and shows as an
    /// overlay only on an explicit request (`bar_peek`), so it never resizes a terminal.
    bar_pinned: bool,
    bar_labels: bool,
    bar_peek: bool,
    /// Mouse went down on the bar's empty space: the next move starts a window drag.
    drag_armed: bool,
    /// Label widths measured once with the UI font (overflow decisions use real text widths).
    bar_metrics: Option<command_bar::Metrics>,
    /// Recently opened session ids, newest first (Hosts page "Recent"; saved in settings.toml).
    recent: Vec<String>,
    /// Tab keys (`Tab::key`), most recently activated first: the palette's "Open tabs" order.
    tab_mru: Vec<u64>,
    /// The last focus move was Tab / Shift+Tab: inputs then show the full focus ring, not only the accent border
    /// (design review R3 C5: an input focused automatically on tab activation stays quiet).
    tab_nav: bool,
    /// The Settings page's search field (created when the page first opens).
    settings_search: Option<Entity<TextInput>>,
    /// Settings > Hosts > Environment labels (discussion #86).
    envl: env_labels_page::EnvLabelsState,
    close_focus: FocusHandle,
    /// Which close-dialog button the keyboard is on: false = Cancel (the default), true = Close.
    close_on_confirm: bool,
    /// A single live pane of a split tab waiting for "close anyway?".
    pending_pane: Option<Entity<TerminalView>>,
    /// A split divider being dragged (APP_REVIEW_R1 #4); its tab's terminals hold their size until it settles.
    split_drag: Option<pane_split::SplitDrag>,
    menu: Option<ContextMenu>,
    /// The tab and strip menus own the keyboard while open (TAB_MENU_R1 M3): this is their focus, and
    /// `menu_return` is what had focus before, given back exactly on Esc, click-out or a row that stays here.
    menu_focus: FocusHandle,
    menu_return: Option<FocusHandle>,
    /// Keyboard row of the tab / strip menu (Up/Down, Enter); `None` after a right-click until an arrow key.
    menu_cursor: Option<usize>,
    /// The tab menu shows its "Close other tabs" section (all others / left / right) instead of its rows.
    menu_section: crate::tab_menu::Section,
    /// The open menu's saved session signs in with a stored login password (session id): "Change saved password…"
    /// is offered. Read from the credential index once when the menu opens, never per frame.
    menu_password: Option<String>,
    /// "Change saved password…" without the editor (tab menu, session tree), and what had focus before it.
    pw_sheet: Option<(
        Entity<crate::password_change::PasswordSheet>,
        Option<FocusHandle>,
    )>,
    /// The close sheet is a Disconnect confirmation for the one tab in `pending_close` (the tab stays).
    pending_disconnect: bool,
    /// Where each drawn tab pill is (for the keyboard route: the menu opens under the tab).
    tab_bounds:
        std::rc::Rc<std::cell::RefCell<std::collections::HashMap<u64, gpui::Bounds<gpui::Pixels>>>>,
    /// Custom tab titles (Rename tab…), for the tab's life only. The pill shows it; everything that identifies a host
    /// (PROD plate, band, tooltip, close sheet, identity strip) keeps the real names (TAB_MENU_R1 M7).
    tab_names: std::collections::HashMap<u64, String>,
    /// The tab being renamed inline in its pill.
    renaming: Option<TabRename>,
    /// Workspaces, cold tabs and bulk connect (WS-001, SESS-102): workspaces_view.rs.
    wsp: workspaces_view::WsState,
    /// Settings → Workspaces (see `app_settings::Settings`).
    restore_last: bool,
    connect_restored: bool,
    open_many_cold: bool,
    active: usize,
    /// A warning or error (stays until dismissed). Confirmations go to `info` and become toasts.
    banner: Option<String>,
    /// A problem with the app's own files found at start (damaged preferences, F-SEC-2): its own bar, which later
    /// banners never replace; it stays until dismissed.
    data_notice: Option<String>,
    /// The last run ended with a panic: where its report is. Its own quiet bar, shown once, until dismissed.
    crash_notice: Option<std::path::PathBuf>,
    /// A confirmation ("Moved to …"): shown as a toast, never as a banner.
    info: Option<String>,
    toasts: Vec<toasts::Toast>,
    toast_seq: u64,
    /// The toast under the pointer (its timer waits).
    toast_hover: Option<u64>,
    /// Saved sessions deleted while open in a tab: the tab keeps their identity (environment, PROD guards).
    detached: Vec<Entry>,
    /// What the open panes' PROD state was last derived from ([`Self::sync_safety`]).
    safety_seen: Option<SafetySeen>,
    /// The sessions-file revision the credential usage counts were last taken from (BUG-089).
    usage_seen: Option<u64>,
    /// Demo mode (invented inventory): shown as a DEMO plate in the status bar.
    demo: bool,
    focus: FocusHandle,
    sidebar_open: bool,
    files_open: bool,
    /// "Open Files automatically" (files_auto).
    files_auto: bool,
    /// Ids of the saved sessions whose server had SFTP the last time it answered: their tabs open with the Files
    /// column already in place (files_auto, BUG-075).
    files_seen: Vec<String>,
    /// Keyword highlighting of terminal output (TERM-015), app-wide.
    highlight: bool,
    /// The Rich highlighting profile (ENV_COLOUR_R1 §4.2), app-wide.
    highlight_rich: bool,
    /// "Copy on select" and "Paste with the mouse" (TERM-124), app-wide, both off by default.
    copy_on_select: bool,
    mouse_paste: crate::app_settings::MousePaste,
    /// Session logging preferences (TERM-014).
    log_settings: crate::app_settings::LogSettings,
    /// The Settings page's log folder and file name fields (created with the page).
    log_inputs: Option<(Entity<TextInput>, Entity<TextInput>)>,
    store: Option<Store>,
    imported: Vec<Entry>,
    filter: String,
    filter_focus: FocusHandle,
    home_focus: FocusHandle,
    /// The two host search fields (sidebar, Hosts page) edit one filter, `filter` (R2 #12).
    side_filter: Entity<TextInput>,
    home_filter: Entity<TextInput>,
    selected: Option<String>,
    /// The Sessions tree: index, visible rows, cursor, collapse state (sidebar_tree.rs).
    tree: sidebar_tree::TreeState,
    /// Update checker and installer state (UPD-001/002).
    upd: crate::updates::Updater,
    /// The next scheduled check (one OS timer; replaced when re-armed, dropped = cancelled).
    upd_timer: Option<gpui::Task<()>>,
    /// The running check or download (its result comes back through a channel).
    #[cfg_attr(not(feature = "update-checker"), allow(dead_code))]
    upd_job: Option<gpui::Task<()>>,
    /// The first-frame timers are armed.
    upd_started: bool,
    upd_sheet: Option<update_view::UpdateSheet>,
    /// The sheet just opened from the Updates page: give it the keyboard on the next frame.
    upd_sheet_focus: bool,
    _subs: Vec<Subscription>,
}

/// The local shell command for a new local tab, starting in `dir` (home when `None`).
/// The crash bar's text: what happened, where the report is, and that nothing left this computer.
fn crash_text(report: &std::path::Path) -> String {
    format!(
        "{} 上次意外退出。报告已保存在本机：{}。未向外部发送任何内容。",
        crate::about::NAME,
        report.display()
    )
}

fn local_command(dir: Option<std::path::PathBuf>) -> Command {
    let (program, args, _) = crate::platform::local_shell();
    Command {
        program: Some(program),
        args,
        working_directory: dir.or_else(crate::platform::home_dir),
        ..Default::default()
    }
}

/// Sets the process-wide theme from a choice (System reads the window's current OS appearance).
fn apply_theme(choice: crate::app_settings::ThemeChoice, window: &Window) {
    use crate::app_settings::ThemeChoice;
    use crate::theme::Theme;
    let t = match choice {
        ThemeChoice::Dark => Theme::Dark,
        ThemeChoice::Light => Theme::Light,
        ThemeChoice::HighContrast => Theme::HighContrast,
        ThemeChoice::System => match window.appearance() {
            gpui::WindowAppearance::Light | gpui::WindowAppearance::VibrantLight => Theme::Light,
            _ => Theme::Dark,
        },
    };
    crate::theme::set_theme(t);
    crate::platform::match_title_bar(window, t.is_dark());
}

fn shell_name() -> String {
    crate::platform::local_shell().2
}

/// Sidebar, list, card and palette glyph of a session type (SESSION_TREE_R1 §3). No wildcard arm: a new `Kind`
/// does not compile until it has its own glyph (it must never fall back to a generic server).
/// The glyph is never a security indicator: "not encrypted" is said in words (tooltip, editor, strip).
pub(crate) fn kind_icon(k: Kind) -> &'static str {
    match k {
        Kind::Ssh => "kind-ssh",
        Kind::Mosh => "kind-mosh",
        Kind::Telnet => "kind-telnet",
        Kind::Local => "kind-local",
        Kind::Serial => "kind-serial",
        Kind::Rdp => "kind-rdp",
        Kind::Vnc => "kind-vnc",
    }
}

/// Saved sessions per credential id, every kind (SSH, Telnet, serial, RDP, …): a session counts once for each
/// credential it names, as its sign-in or as its proxy's password.
pub(crate) fn credential_usage_of<'a>(
    entries: impl IntoIterator<Item = &'a Entry>,
) -> std::collections::HashMap<String, usize> {
    let mut m = std::collections::HashMap::new();
    for e in entries {
        let sign_in = e.credential.as_deref();
        let proxy = e.ssh.proxy.as_ref().and_then(|p| p.credential.as_deref());
        for id in [sign_in, proxy.filter(|p| Some(*p) != sign_in)]
            .into_iter()
            .flatten()
        {
            *m.entry(id.to_string()).or_insert(0) += 1;
        }
    }
    m
}

/// The row tooltip's protocol note for kinds that send everything in clear text (R1 §3.1 rule 3).
pub(crate) fn kind_note(k: Kind) -> Option<&'static str> {
    match k {
        Kind::Telnet => Some("Telnet · 未加密"),
        Kind::Ssh | Kind::Mosh | Kind::Local | Kind::Serial | Kind::Rdp | Kind::Vnc => None,
    }
}

/// The "Send saved password" offer of a Telnet or serial session: its credential, if the index marks it "may be sent
/// unencrypted" (a keychain-stored login password). Reads the index only, never the keychain.
fn saved_password_of(e: &Entry) -> Option<crate::terminal_view::SavedPassword> {
    let id = e.credential.as_deref()?;
    let host = crate::terminal_view::saved_password_host(e)?;
    let store = crate::credentials_view::open_store().ok()?;
    let row = store.get(id)?;
    (row.unencrypted && row.provider.is_none() && row.kind == myxterm_vault::Kind::Password).then(
        || crate::terminal_view::SavedPassword {
            id: row.id.clone(),
            label: row.label.clone(),
            host,
        },
    )
}

/// Points saved session `session` at credential `credential`: one update of the sessions file (an id, no secret).
pub(crate) fn assign_credential(
    store: &mut Store,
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

fn target_of(e: &Entry) -> Result<SshTarget, String> {
    if e.user.is_none()
        && let Some(id) = &e.credential
        && let Some(user) = crate::vault_io::cached(id).and_then(|c| c.username)
    {
        // The credential's login name (from the keychain record, the authoritative copy, read off the UI thread
        // before the session opens: BUG-019).
        let mut e = e.clone();
        e.user = Some(user);
        return target_of(&e);
    }
    target_from_entry(e)
}

/// The SSH target of a saved session. Entries are validated when edited; one that still fails (hand-edited or synced
/// file) falls back to the plain destination, whose error the editor shows. Never for a session with a proxy: that
/// fallback would connect directly, so a proxy session that fails validation doesn't open (SSH_PROXIES_R1 B2).
pub(crate) fn target_from_entry(e: &Entry) -> Result<SshTarget, String> {
    connect::from_entry(e).or_else(|m| {
        if e.ssh.proxy.is_some() || !e.ssh.proxy_command.is_empty() {
            return Err(format!(
                "{m}. This session uses a proxy, so it isn't opened without it: edit the session."
            ));
        }
        Ok(SshTarget {
            user: e.user.clone(),
            host: e.host.clone(),
            port: e.port,
            jump: e.jump.clone(),
            identity_file: e.identity_file.clone(),
            options: Default::default(),
        })
    })
}

impl Workspace {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Workspace {
        let side_filter = cx.new(|cx| {
            TextInput::new("筛选会话树", "", cx)
                .bare()
                .first_line_paste()
                .max_len(256)
        });
        let home_filter = cx.new(|cx| {
            // APP_REVIEW_R1 #7: each search names its scope (the tree, saved sessions, the one box).
            TextInput::new("搜索已保存的会话", "", cx)
                .bare()
                .first_line_paste()
                .max_len(256)
        });
        let (settings, settings_notice) = crate::app_settings::load();
        let (store, banner) = match myxterm_sessions::data_dir()
            .map(|d| Store::load(d.join("sessions.toml")))
        {
            Some(Ok(mut s)) => {
                // SESSION_TREE_R1 §1.1: a newer file is shown, never written.
                let mut note = s.read_only().then(|| {
                    "由更高版本的 MyXterm 保存，当前仅可读取，无法修改会话或文件夹。".to_string()
                });
                // APP-101: a portable folder on read-only media is loaded, never written, never swapped for the profile.
                if let Err(why) = myxterm_sessions::data_writable() {
                    s.lock(why.clone());
                    note = Some(why);
                }
                // BUG-071 (macOS): a portable marker that doesn't count is said at start, not quietly ignored.
                let layout = myxterm_paths::layout();
                if note.is_none() && layout.marker_ignored() {
                    note = layout.portable_note().map(str::to_string);
                }
                (Some(s), note)
            }
            Some(Err(e)) => (
                None,
                Some(format!("无法读取已保存的会话（{e}），原文件已保留。")),
            ),
            None => (None, Some("未找到用户主目录，已保存的会话不可用。".into())),
        };
        // Demo mode (DES-004 §5.10): invented inventory in a throw-away store; real sessions are not loaded.
        let demo = std::env::var_os("MYXTERM_DEMO").is_some();
        let (store, banner) = if demo {
            // Demo mode is a status-bar plate, not a banner (DES-007 §5.10).
            (demo_store().0, None)
        } else {
            (store, banner)
        };
        // Custom environment labels (discussion #86), before anything is drawn or gated.
        let banner = match (load_env_labels(), banner) {
            (Some(l), Some(b)) => Some(format!("{l} {b}")),
            (l, b) => l.or(b),
        };
        let imported = if demo {
            Vec::new()
        } else {
            ssh_config::import_user_config().entries
        };
        let mut ws = Workspace {
            tabs: Vec::new(),
            editor: None,
            broadcast_armed: false,
            pending_close: None,
            pending_quit: false,
            close_refocus: false,
            tunnels: None,
            desktops: None,
            rdp_client: settings.rdp_client,
            rdp_clipboard: {
                crate::rdp_view::set_clipboard_allowed(settings.rdp_clipboard);
                settings.rdp_clipboard
            },
            option_as_meta: {
                crate::terminal_view::set_option_as_meta(settings.option_as_meta);
                settings.option_as_meta
            },
            rdp_ids: std::collections::HashMap::new(),
            palette: None,
            home_list: None,
            home_order: Default::default(),
            home_scroll: gpui::ScrollHandle::new(),
            home_list_scroll: gpui::UniformListScrollHandle::new(),
            palette_hosts: Default::default(),
            theme_choice: settings.theme,
            bar_pinned: settings.command_bar_pinned,
            bar_labels: settings.command_bar_labels,
            bar_peek: false,
            drag_armed: false,
            bar_metrics: None,
            recent: settings.recent.clone(),
            tab_mru: Vec::new(),
            tab_nav: false,
            settings_search: None,
            envl: Default::default(),
            close_focus: cx.focus_handle(),
            close_on_confirm: false,
            pending_pane: None,
            split_drag: None,
            menu: None,
            menu_focus: cx.focus_handle(),
            menu_return: None,
            menu_cursor: None,
            menu_section: crate::tab_menu::Section::Main,
            menu_password: None,
            pw_sheet: None,
            pending_disconnect: false,
            tab_bounds: Default::default(),
            tab_names: std::collections::HashMap::new(),
            renaming: None,
            wsp: workspaces_view::WsState::new(cx),
            restore_last: settings.restore_last_session,
            connect_restored: settings.connect_restored,
            open_many_cold: settings.open_many_cold,
            active: 0,
            banner,
            data_notice: settings_notice,
            crash_notice: crate::CRASH_NOTICE.lock().ok().and_then(|mut n| n.take()),
            info: None,
            toasts: Vec::new(),
            toast_seq: 0,
            toast_hover: None,
            detached: Vec::new(),
            safety_seen: None,
            usage_seen: None,
            demo,
            focus: cx.focus_handle(),
            sidebar_open: true,
            files_open: false,
            files_auto: settings.files_auto_open,
            files_seen: settings.files_seen.clone(),
            highlight: {
                crate::terminal_view::set_highlight(settings.highlight_output);
                settings.highlight_output
            },
            highlight_rich: {
                crate::terminal_view::set_highlight_rich(settings.highlight_rich);
                settings.highlight_rich
            },
            copy_on_select: {
                crate::terminal_view::set_copy_on_select(settings.copy_on_select);
                settings.copy_on_select
            },
            mouse_paste: {
                crate::terminal_view::set_mouse_paste(settings.mouse_paste);
                settings.mouse_paste
            },
            log_settings: settings.logging.clone(),
            log_inputs: None,
            store,
            imported,
            filter: String::new(),
            filter_focus: side_filter.focus_handle(cx),
            home_focus: home_filter.focus_handle(cx),
            side_filter: side_filter.clone(),
            home_filter: home_filter.clone(),
            selected: None,
            tree: sidebar_tree::TreeState::new(&settings, cx),
            upd: crate::updates::Updater::new(
                crate::EARLY_NOTICE.lock().ok().and_then(|mut n| n.take()),
            ),
            upd_timer: None,
            upd_job: None,
            upd_started: false,
            upd_sheet: None,
            upd_sheet_focus: false,
            _subs: Vec::new(),
        };
        // BUG-072: every change of the workspace is followed by a look at what the open panes' PROD state derives
        // from (two integers and a pointer); only a change there walks the panes.
        let sub = cx.observe_self(|ws, cx| ws.sync_safety(cx));
        ws._subs.push(sub);
        // An update notice from this start: warnings stay as a banner, "Updated to …" is a toast.
        if let Some(n) = ws.upd.notice.take() {
            if n.is_warning() {
                ws.banner = Some(n.text());
            } else {
                ws.info = Some(format!(
                    "{} See Tools → Updates for what changed.",
                    n.text()
                ));
            }
        }
        // A staged update installs when the app quits (Unix: renames; Windows: the helper after exit).
        let quit = cx.on_app_quit(|ws, _cx| {
            // F-SEC-3: every session log gets what was received before the quit, its footer, and a flush, before the
            // process ends (bounded: a stalled disk can't hold the quit for more than LOG_FLUSH_AT_QUIT). Before the
            // update swap, which may replace the executable.
            let pending = myxterm_sessionlog::flush_all(LOG_FLUSH_AT_QUIT);
            if pending > 0 {
                eprintln!(
                    "myxterm: {pending} session log(s) still writing after {LOG_FLUSH_AT_QUIT:?} at quit; their end may be missing"
                );
            }
            ws.upd.apply_at_quit();
            // Remote files staged for the clipboard don't outlive the app (RDP_LAND_R1 C-1).
            crate::rdp_files::sweep_staging();
            // A normal quit: a crash note left by a panic that was caught after all is withdrawn.
            myxterm_paths::crash::clean_exit();
            async {}
        });
        // ...nor a run that ended without a clean quit: swept once per start, off the UI thread.
        static SWEPT: std::sync::Once = std::sync::Once::new();
        SWEPT.call_once(|| {
            cx.background_spawn(async { crate::rdp_files::sweep_staging() })
                .detach();
        });
        ws._subs.push(quit);
        apply_theme(ws.theme_choice, window);
        // "Follow system": re-apply when the OS switches between light and dark.
        let appearance = window.observe_window_appearance(|window, _cx| {
            if crate::app_settings::saved_theme() == crate::app_settings::ThemeChoice::System {
                apply_theme(crate::app_settings::ThemeChoice::System, window);
                window.refresh();
            }
            // Windows: GPUI sets the title bar from the OS mode right after this callback returns, so the app's
            // own theme is put back on the next frame (BUG-058; a Dark app stays dark when Windows turns Light).
            if crate::platform::IS_WINDOWS {
                window.on_next_frame(|window, _| {
                    crate::platform::match_title_bar(window, crate::theme::theme().is_dark());
                });
            }
        });
        ws._subs.push(appearance);
        for input in [side_filter, home_filter] {
            let sub = cx.subscribe(
                &input,
                |ws, input, _: &crate::text_input::InputEvent, cx| {
                    let text = input.read(cx).text();
                    ws.set_filter(text, cx);
                },
            );
            ws._subs.push(sub);
        }
        // The window's own close button (red button, title-bar X, drawn Linux control) goes through the same
        // live-session guard as Quit: it must never drop sessions without asking.
        let this = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            this.update(cx, |ws, cx| ws.request_quit(window, cx))
                .unwrap_or(true)
        });
        ws.tabs.push(Tab::Home);
        ws.activate(0, window, cx);
        // WS-001: the last session's tabs come back cold (nothing connects; local shells start when looked at).
        if ws.restore_last && !demo {
            ws.restore_last_session(window, cx);
        }
        // The last session is written when the app quits too (also coalesced on every tab change while it runs).
        let quit_last = cx.on_app_quit(|ws, cx| {
            ws.write_last_session_now(cx);
            async {}
        });
        ws._subs.push(quit_last);
        // Layout checks (like MYXTERM_WINDOW): MYXTERM_OPEN=updates opens the Updates tab at start, and
        // MYXTERM_OPEN=updates-sheet also its restart sheet. UI only: nothing is checked, downloaded or installed.
        match std::env::var("MYXTERM_OPEN").as_deref() {
            Ok("updates") => ws.open_updates(window, cx),
            // AUTO-002 layout check: the Run on hosts tab (nothing runs until its buttons are pressed).
            Ok("run-on") => ws.open_run_on(window, cx),
            // The About page (its app icon is checked in dark, light and high contrast).
            Ok("about") => ws.open_about(window, cx),
            Ok("updates-sheet") => {
                ws.open_updates(window, cx);
                ws.upd_sheet = Some(update_view::UpdateSheet {
                    mode: update_view::SheetMode::Install,
                    focus: crate::updates::SheetButton::InstallOnQuit,
                });
            }
            _ => {}
        }
        ws
    }

    fn open_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Login shell on Unix (profile and PATH load), PowerShell on Windows: see platform::local_shell.
        let cmd = local_command(None);
        self.open_terminal(
            cmd,
            Identity::Local {
                shell: shell_name(),
            },
            None,
            window,
            cx,
        );
    }

    fn open_entry(
        &mut self,
        entry: &Entry,
        force_new: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !entry.id.is_empty() {
            crate::app_settings::push_recent(&mut self.recent, &entry.id);
            self.save_settings();
        }
        if !force_new
            && let Some(i) = self
                .tabs
                .iter()
                .position(|t| matches!(t, Tab::Terminal(tt) if tt.panes.iter().any(|p| p.session.as_deref() == Some(entry.id.as_str()))))
        {
            // An open session is focused, never duplicated (UI_SPEC §3); Shift+double-click opens another.
            self.activate(i, window, cx);
            return;
        }
        if !force_new
            && let Some(i) = self
                .tabs
                .iter()
                .position(|t| matches!(t, Tab::Cold(c) if c.has_session(&entry.id)))
        {
            // R1 N1: opening that one session is consent for that host: its cold tab connects in place.
            self.activate(i, window, cx);
            self.connect_cold(i, workspaces_view::Why::Asked, window, cx);
            return;
        }
        // An RDP tab already open for this session at the same host, port and user is focused (UI_SPEC §3); never a
        // tab of another session on the same host. Shift opens another. Checked before the credential read: focusing
        // an open tab needs no keychain access.
        if !force_new
            && matches!(entry.kind, Kind::Rdp | Kind::Vnc)
            && let Some(i) = self.rdp_tab_for(entry, cx)
        {
            self.activate(i, window, cx);
            return;
        }
        if entry.kind == Kind::Local {
            // The session's shell or WSL distribution (TERM-111), re-checked now; a vanished shell falls back to
            // the default with a notice.
            let (cmd, shell, notice) = crate::shells::session_command(entry);
            if notice.is_some() {
                self.banner = notice;
            }
            self.open_terminal(
                cmd,
                Identity::Local { shell },
                Some(entry.id.clone()),
                window,
                cx,
            );
            return;
        }
        // The credential's keychain record (login name, scope, source) is read off the UI thread first: the keychain
        // can wait on a dialog for as long as the user takes (BUG-019). The session opens when the read is done.
        if matches!(entry.kind, Kind::Ssh | Kind::Rdp) {
            let jumps = self.jump_sessions(entry.jump.as_deref());
            let unread = crate::vault_io::uncached_for(entry, &jumps);
            if !unread.is_empty() {
                self.read_credentials_then(
                    entry.clone(),
                    unread,
                    window,
                    cx,
                    |ws, e, window, cx| ws.open_entry_ready(e, window, cx),
                );
                return;
            }
        }
        self.open_entry_ready(entry, window, cx);
    }

    /// Reads the keychain records a session's sign-in plan needs (on the vault thread), then opens it with `open`. A
    /// slow store gets a banner after [`crate::vault_io::STORE_TIMEOUT`]. A failed read is shown and the session opens
    /// anyway without the stored credential's details (it asks for what it needs, as with no credential).
    pub(crate) fn read_credentials_then(
        &mut self,
        entry: Entry,
        ids: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
        open: impl FnOnce(&mut Self, &Entry, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let store = crate::credentials_view::store_name();
        let rx = crate::vault_io::spawn(move || crate::vault_io::read_details_blocking(&ids));
        cx.spawn_in(window, async move |this, cx| {
            let timer = cx
                .background_executor()
                .timer(crate::vault_io::STORE_TIMEOUT);
            let result = match crate::vault_io::first_or_late(rx, timer).await {
                crate::vault_io::Waited::Done(r) => r,
                crate::vault_io::Waited::Late(rx) => {
                    let _ = this.update(cx, |ws, cx| {
                        ws.banner = Some(format!(
                            "Opening \"{}\": {}",
                            entry.name,
                            crate::vault_io::slow_text(store)
                        ));
                        cx.notify();
                    });
                    rx.await.ok()
                }
            };
            let _ = this.update_in(cx, |ws, window, cx| {
                ws.banner = match result {
                    Some(Ok(())) => None,
                    Some(Err(e)) => {
                        Some(format!("\"{}\": {e}; signing in without it.", entry.name))
                    }
                    None => Some(format!("\"{}\": {}", entry.name, crate::vault_io::LOST)),
                };
                open(ws, &entry, window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens `entry` once its credential records are read (see [`Self::open_entry`]).
    fn open_entry_ready(&mut self, entry: &Entry, window: &mut Window, cx: &mut Context<Self>) {
        match entry.kind {
            Kind::Rdp | Kind::Vnc => {
                self.open_remote_desktop(entry, window, cx);
                return;
            }
            Kind::Mosh => {
                match connect::mosh_session(entry) {
                    Ok((cmd, label)) => self.open_terminal(
                        cmd.clone(),
                        Identity::Mosh { label, launch: cmd },
                        Some(entry.id.clone()),
                        window,
                        cx,
                    ),
                    Err(m) => {
                        self.banner = Some(format!("Can't open \"{}\": {m}", entry.name));
                        cx.notify();
                    }
                }
                return;
            }
            Kind::Serial => {
                if entry.serial.port.trim().is_empty() {
                    self.banner = Some(format!(
                        "\"{}\" has no serial port. Edit the session and pick one.",
                        entry.name
                    ));
                    cx.notify();
                    return;
                }
                let identity = Identity::Serial {
                    port: myxterm_serial::preferred_path(entry.serial.port.trim()),
                    settings: entry.serial.summary(),
                    break_len: crate::backends::break_duration(&entry.serial),
                };
                let spec = crate::backends::serial_spec(&entry.serial);
                self.open_stream(spec, identity, Some(entry.id.clone()), window, cx);
                return;
            }
            Kind::Telnet => {
                let port = entry.port.unwrap_or(myxterm_sessions::TELNET_PORT);
                let spec = crate::backends::telnet_spec(&entry.host, port, (100, 30));
                let identity = Identity::Telnet {
                    host: entry.host.trim().to_string(),
                    port,
                };
                self.open_stream(spec, identity, Some(entry.id.clone()), window, cx);
                return;
            }
            Kind::Ssh | Kind::Local => {}
        }
        let target = match target_of(entry) {
            Ok(t) => t,
            Err(m) => {
                self.banner = Some(format!("Can't open \"{}\": {m}", entry.name));
                cx.notify();
                return;
            }
        };
        self.open_ssh(target, Some(entry.id.clone()), window, cx);
    }

    /// Opens an SSH tab on the session's engine: the system ssh in a PTY, or the built-in engine with in-pane
    /// sign-in (SSH-013).
    fn open_ssh(
        &mut self,
        target: SshTarget,
        session: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.ssh_pane(target, session, window, cx) {
            Ok(pane) => {
                self.tabs.push(Tab::Terminal(TermTab::single(pane, cx)));
                self.activate(self.tabs.len() - 1, window, cx);
            }
            Err(e) => {
                self.banner = Some(platform::start_failed_message(&e, self.open_terminals()));
                cx.notify();
            }
        }
    }

    /// A pane for `target` on its engine. Built-in: a new connection with its own broker (a split signs in again;
    /// sharing one connection across panes is the next step).
    fn ssh_pane(
        &mut self,
        target: SshTarget,
        session: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> std::io::Result<Pane> {
        let entry = session
            .as_deref()
            .and_then(|id| self.entry_by_id(id))
            .cloned();
        let prod = entry
            .as_ref()
            .and_then(|e| e.environment.as_deref())
            .is_some_and(myxterm_sessions::is_prod_env);
        if entry.as_ref().is_some_and(|e| e.credential.is_some()) {
            // For "used by N sessions" when the card offers to update a refused saved password.
            self.credential_usage();
        }
        if !target.is_builtin() {
            // System OpenSSH: ssh's password prompt comes to the pane's card (saved password, "Remember this
            // password"); everything else is asked in the terminal as before (VAULT-101).
            #[cfg_attr(not(unix), allow(unused_mut))]
            let mut cmd = target.command();
            #[cfg(unix)]
            let plan = crate::ssh_tab::system_sign_in(&target, entry.as_ref(), prod, &mut cmd);
            #[cfg(not(unix))]
            let plan: Result<(), String> =
                Err("Windows OpenSSH can't hand its password prompt to MyXterm".into());
            let view = TerminalView::open(cmd, Identity::Ssh(target), cx)?;
            match plan {
                #[cfg(unix)]
                Ok(plan) => view.update(cx, |v, cx| v.start_system_sign_in(plan, cx)),
                #[cfg(not(unix))]
                Ok(()) => {}
                // Said in the pane instead of a Remember box that would do nothing (BUG-020).
                Err(why) => {
                    if let Some(text) = crate::ssh_tab::unavailable_note(entry.as_ref(), &why) {
                        view.update(cx, |v, cx| {
                            v.add_note(myxterm_sshterm::NoteLevel::Info, text, cx)
                        });
                    }
                }
            }
            return Ok(self.wire_pane(view, session, window, cx));
        }
        let sessions = self.jump_sessions(target.jump.as_deref());
        let (view, link) = crate::ssh_tab::open(&target, entry.as_ref(), &sessions, prod, cx)
            .map_err(std::io::Error::other)?;
        let mut pane = self.wire_pane(view, session, window, cx);
        pane.link = Some(link.clone());
        self.auto_files(&pane.view, Some(link), window, cx);
        Ok(pane)
    }

    /// Whether an RDP session opens in a MyXterm tab (see [`rdp_opens_in_tab`]).
    fn rdp_in_tab(&self, entry: &Entry) -> RdpOpen {
        if entry.kind != Kind::Rdp {
            return RdpOpen::SystemClient;
        }
        rdp_opens_in_tab(
            entry.desktop.embed,
            self.rdp_client,
            myxterm_rdp::engine_path().is_some(),
            || {
                crate::remote_desktop::rdp_client_available(
                    crate::remote_desktop::Os::current(),
                    &crate::remote_desktop::Probe::system(),
                )
            },
        )
    }

    /// The index of the RDP tab showing saved session `entry` at its current endpoint (see
    /// [`crate::rdp_view::find_tab`]).
    fn rdp_tab_for(&self, entry: &Entry, cx: &App) -> Option<usize> {
        let want = crate::rdp_view::Endpoint::of(entry);
        let mut index = Vec::new();
        let mut tabs = Vec::new();
        for (i, t) in self.tabs.iter().enumerate() {
            if let Tab::Rdp(v) = t {
                index.push(i);
                tabs.push((
                    self.rdp_ids.get(&v.entity_id()).map(String::as_str),
                    v.read(cx).endpoint(),
                ));
            }
        }
        crate::rdp_view::find_tab(tabs, &entry.id, &want).map(|k| index[k])
    }

    /// Whether RDP tab `v` shows saved session `id` (kept here because `is_open` has no `App` to read the view).
    fn rdp_session_is(&self, v: &Entity<crate::rdp_view::RdpView>, id: &str) -> bool {
        self.rdp_ids.get(&v.entity_id()).is_some_and(|s| s == id)
    }

    /// RDP/VNC: RDP opens in a MyXterm tab when [`Self::rdp_in_tab`] says so (PROTO-003; the default wherever the
    /// RDP engine is installed); otherwise, and for VNC, the session goes to the system client (SESS-111) with the
    /// outcome (or the PROD confirmation request) as a banner notice. A system client that turns out not to exist
    /// hands an RDP session back to a tab (`on_no_system_client`).
    fn open_remote_desktop(&mut self, entry: &Entry, window: &mut Window, cx: &mut Context<Self>) {
        let how = self.rdp_in_tab(entry);
        if how != RdpOpen::SystemClient {
            if how == RdpOpen::TabNoSystemClient {
                self.info = Some("本机未安装 RDP 客户端，将在 MyXterm 标签页中打开此会话。".into());
            }
            // Tunnelled sessions can't be dialled from a tab yet (it would reach the host directly): the system
            // client, which uses the tunnel, opens instead.
            if let Err(m) = crate::rdp_view::tab_supported(entry) {
                self.info = Some(m);
                self.open_in_system_client(entry, false, window, cx);
                return;
            }
            self.open_rdp_tab(entry, window, cx);
            return;
        }
        self.open_in_system_client(entry, true, window, cx);
    }

    /// Opens `entry` in the built-in RDP tab, at the end of the tab bar, and shows it.
    fn open_rdp_tab(&mut self, entry: &Entry, window: &mut Window, cx: &mut Context<Self>) {
        match self.new_rdp_view(entry, window, cx) {
            Ok(view) => {
                self.tabs.push(Tab::Rdp(view));
                self.activate(self.tabs.len() - 1, window, cx);
            }
            Err(m) => {
                self.banner = Some(m);
                cx.notify();
            }
        }
    }

    /// The built-in RDP view of `entry`, wired to the workspace; the caller places it in a tab. Creating it moves
    /// neither the active tab nor the keyboard. `Err`: why the session can't open, as the user reads it.
    pub(crate) fn new_rdp_view(
        &mut self,
        entry: &Entry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Entity<crate::rdp_view::RdpView>, String> {
        if let Err(m) = crate::remote_desktop::target(entry) {
            return Err(format!(
                "Can't open \"{}\": {m}. Edit the session.",
                entry.name
            ));
        }
        // Only a session in the sessions file can keep a remembered password (an imported one can't).
        let saved = self
            .store
            .as_ref()
            .is_some_and(|s| s.get(&entry.id).is_some());
        if entry.credential.is_some() {
            // For "used by N sessions" when the card offers to update a refused saved password.
            self.credential_usage();
        }
        let view = cx.new(|cx| crate::rdp_view::RdpView::new(entry, saved, window, cx));
        let sub = cx.subscribe_in(
            &view,
            window,
            |ws, _, ev: &crate::rdp_view::RdpEvent, window, cx| match ev {
                // Asked for from the tab itself: a missing client is reported, never answered with another tab.
                crate::rdp_view::RdpEvent::OpenInSystemClient(e) => {
                    ws.open_in_system_client(e, false, window, cx)
                }
                crate::rdp_view::RdpEvent::AssignCredential {
                    session,
                    credential,
                    label,
                } => {
                    let result = match ws.store.as_mut() {
                        Some(store) => {
                            crate::rdp_view::assign_credential(store, session, credential)
                        }
                        None => Err("saved sessions are unavailable".into()),
                    };
                    match result {
                        Ok(()) => {
                            ws.info = Some(format!(
                                "Password remembered as \u{201c}{label}\u{201d} in the {}.",
                                crate::credentials_view::store_name()
                            ))
                        }
                        Err(e) => {
                            ws.banner = Some(format!(
                                "The password was saved as \u{201c}{label}\u{201d}, but the session couldn't be updated: {e}. Pick the credential in the session editor."
                            ))
                        }
                    }
                    cx.notify();
                }
            },
        );
        self._subs.push(sub);
        self.rdp_ids.insert(view.entity_id(), entry.id.clone());
        Ok(view)
    }

    /// Whether opening remote-desktop session `entry` may start another application (the system RDP/VNC client)
    /// instead of a MyXterm tab. Decided without probing the disk for a client: "the system client, as in Settings"
    /// counts as leaving the app even where none turns out to be installed. The background queue never opens such
    /// a session (see [`crate::cold::Exclusion::SystemClient`]).
    pub(crate) fn desktop_leaves_app(&self, entry: &Entry) -> bool {
        matches!(entry.kind, Kind::Rdp | Kind::Vnc)
            && desktop_leaves_app(
                entry.kind == Kind::Rdp,
                entry.desktop.embed,
                self.rdp_client,
                myxterm_rdp::engine_path().is_some(),
                crate::rdp_view::tab_supported(entry).is_ok(),
            )
    }

    /// The system client launcher (SESS-111), also the "Open in system client" fallback of an RDP tab.
    /// `tab_fallback`: an RDP session no system client can open comes back as a MyXterm tab.
    fn open_in_system_client(
        &mut self,
        entry: &Entry,
        tab_fallback: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let via = entry
            .desktop
            .tunnel_via
            .as_deref()
            .and_then(|id| self.entry_by_id(id))
            .cloned();
        let launcher = match &self.desktops {
            Some(l) => l.clone(),
            None => {
                let l = cx.new(crate::remote_desktop::Launcher::new);
                let sub = cx.subscribe(&l, |ws, _, n: &crate::remote_desktop::Notice, cx| {
                    // Launcher notes can be either ("Opened …" / "No app opens .rdp files"): sort by wording.
                    if crate::workspace::toasts::is_warning(&n.0) {
                        ws.banner = Some(n.0.clone());
                    } else {
                        ws.info = Some(n.0.clone());
                    }
                    cx.notify();
                });
                self._subs.push(sub);
                let sub = cx.subscribe_in(
                    &l,
                    window,
                    |ws, _, n: &crate::remote_desktop::NoSystemClient, window, cx| {
                        ws.on_no_system_client(n, window, cx)
                    },
                );
                self._subs.push(sub);
                self.desktops = Some(l.clone());
                l
            }
        };
        launcher.update(cx, |l, cx| l.open(entry, via.as_ref(), tab_fallback, cx));
    }

    /// No system RDP client could open a saved session: the built-in tab opens it when the engine is installed
    /// (issue: "No app on this Mac opens .rdp files" with a working RDP engine in the bundle). Otherwise the
    /// launcher's message stays, with the reason the built-in tab isn't an option.
    fn on_no_system_client(
        &mut self,
        n: &crate::remote_desktop::NoSystemClient,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entry = self.entry_by_id(&n.session).cloned();
        match no_client_fallback(
            entry.is_some(),
            myxterm_rdp::engine_path().is_some(),
            entry.as_ref().map(crate::rdp_view::tab_supported),
        ) {
            Ok(()) => {
                if let Some(e) = entry {
                    self.info =
                        Some("本机未安装 RDP 应用，将在 MyXterm 标签页中打开此会话。".into());
                    self.open_rdp_tab(&e, window, cx);
                }
            }
            Err(why) => {
                self.banner = Some(match why {
                    Some(why) => format!("{} {why}", n.message),
                    None => n.message.clone(),
                });
            }
        }
        cx.notify();
    }

    /// The command a split or duplicate of a local pane runs: its saved session's shell, else the default shell.
    fn local_pane_command(&self, session: Option<&str>) -> Command {
        match session.and_then(|id| self.entry_by_id(id)) {
            Some(e) if e.kind == Kind::Local => crate::shells::session_command(e).0,
            _ => local_command(None),
        }
    }

    /// Opens a serial or telnet tab (SER-001, PROTO-001). The tab appears at once; connecting happens off the UI
    /// thread and its outcome is shown in the terminal.
    fn open_stream(
        &mut self,
        spec: StreamSpec,
        identity: Identity,
        session: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match TerminalView::open_stream(spec, identity, cx) {
            Ok(view) => {
                let pane = self.wire_pane(view, session, window, cx);
                self.tabs.push(Tab::Terminal(TermTab::single(pane, cx)));
                self.activate(self.tabs.len() - 1, window, cx);
            }
            Err(e) => {
                self.banner = Some(platform::start_failed_message(&e, self.open_terminals()));
                cx.notify();
            }
        }
    }

    /// Terminal panes open in this window (every split pane holds its own session), for the out-of-descriptors
    /// banner (BUG-045).
    fn open_terminals(&self) -> usize {
        self.tabs
            .iter()
            .map(|t| match t {
                Tab::Terminal(t) => t.panes.len(),
                _ => 0,
            })
            .sum()
    }

    fn open_terminal(
        &mut self,
        cmd: Command,
        identity: Identity,
        session: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.new_pane(cmd, identity, session, window, cx) {
            Ok(pane) => {
                self.tabs.push(Tab::Terminal(TermTab::single(pane, cx)));
                self.activate(self.tabs.len() - 1, window, cx);
            }
            Err(e) => {
                self.banner = Some(platform::start_failed_message(&e, self.open_terminals()));
                cx.notify();
            }
        }
    }

    /// Starts a terminal and wires its events (title, exit, close, multi-input) to the workspace.
    fn new_pane(
        &mut self,
        cmd: Command,
        identity: Identity,
        session: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> std::io::Result<Pane> {
        let view = TerminalView::open(cmd, identity, cx)?;
        Ok(self.wire_pane(view, session, window, cx))
    }

    /// Wires a terminal view's events (title, exit, close, multi-input) to the workspace.
    fn wire_pane(
        &mut self,
        view: Entity<TerminalView>,
        session: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Pane {
        let sub = cx.subscribe_in(
            &view,
            window,
            |ws, view, ev: &TerminalEvent, window, cx| match ev {
                TerminalEvent::TitleChanged => cx.notify(),
                // A sign-in card shown or answered, signed in, failed, ended: what the bulk-connect queue waits
                // for. These events drive it; it keeps no timer of its own for them (BUG-076).
                TerminalEvent::Exited | TerminalEvent::Attention => {
                    ws.queue_event(window, cx);
                    cx.notify()
                }
                // The pane's Files panel subscribes to this itself (ensure_files).
                TerminalEvent::CwdChanged => {}
                TerminalEvent::CloseRequested => ws.close_pane_of(view, window, cx),
                TerminalEvent::Input(bytes) => ws.mirror(view, cx, |v, cx| v.send_input(bytes, cx)),
                TerminalEvent::Pasted(text) => ws.mirror(view, cx, |v, cx| v.send_paste(text, cx)),
                TerminalEvent::ReconnectRequested(req) => ws.reconnect_pane(view, req, cx),
                TerminalEvent::DuplicateRequested => ws.duplicate_pane(view, window, cx),
                TerminalEvent::Log(t) => ws.tell_log(t.clone(), cx),
                TerminalEvent::AssignCredential {
                    session,
                    credential,
                    label,
                } => ws.assign_remembered(session, credential, label, cx),
                TerminalEvent::Pane(a) => ws.pane_action(view, *a, window, cx),
            },
        );
        self._subs.push(sub);
        // The reconnect bar re-opens this session id, never one inferred later (SSH-012). Whether the session is PROD
        // is not fixed here: `sync_safety` re-derives it whenever saved sessions or labels change (BUG-072).
        let prod = self.session_is_prod(session.as_deref());
        let env = self.session_env(session.as_deref());
        view.update(cx, |v, _| v.bind_session(session.clone(), prod, env));
        // Telnet / serial: "Send saved password" for a credential the user marked "may be sent unencrypted" (index
        // hint; the vault re-checks the keychain record, the host and PROD at every press). Never on PROD.
        let saved = self.saved_password_for(session.as_deref(), prod);
        view.update(cx, |v, _| v.set_saved_password(saved));
        // TERM-014: "Log sessions", the saved session's own "Log automatically" or a policy for PROD starts the
        // pane's log at once. Demo mode never logs.
        let forced = crate::session_log::LogPolicy::current().forces(prod);
        let auto = {
            let entry = session.as_deref().and_then(|id| self.entry_by_id(id));
            crate::session_log::effective(&self.log_settings, entry.map(|e| &e.log), forced).auto
        };
        if auto && !self.demo {
            self.start_pane_log(&view, session.as_deref(), forced, cx);
        }
        if matches!(view.read(cx).identity(), Identity::Ssh(t) if !t.is_builtin()) {
            self.auto_files(&view, None, window, cx);
        }
        // The Files column is decided now, before the shell exists: there from the tab's first frame for a session
        // whose server had SFTP, absent otherwise. The SFTP answer that arrives later changes nothing (BUG-075).
        let auto_dock = crate::files_auto::tries_sftp(view.read(cx).identity())
            && crate::files_auto::decide(
                crate::files_auto::Sftp::None,
                self.had_sftp(session.as_deref()),
            );
        Pane {
            view,
            session,
            files: None,
            conn: None,
            link: None,
            dock: None,
            auto_dock,
        }
    }

    /// Whether saved session `id`'s server had SFTP the last time it answered.
    fn had_sftp(&self, id: Option<&str>) -> bool {
        id.is_some_and(|id| self.files_seen.iter().any(|s| s == id))
    }

    /// The user acted on the active tab (came to it, moved to another pane of its split, switched the setting):
    /// the automatic Files rule is read for its focused pane now. Besides a pane's opening this is the only place
    /// that writes it, so the dock never appears or disappears behind a running program (BUG-075).
    fn settle_dock(&mut self, cx: &App) {
        let Some(Tab::Terminal(t)) = self.tabs.get(self.active) else {
            return;
        };
        let pane = t.pane();
        if !crate::files_auto::tries_sftp(pane.view.read(cx).identity()) {
            return;
        }
        let sftp = pane
            .files
            .as_ref()
            .map_or(crate::files_auto::Sftp::None, |f| f.read(cx).sftp());
        let decided = crate::files_auto::decide(sftp, self.had_sftp(pane.session.as_deref()));
        if let Some(Tab::Terminal(t)) = self.tabs.get_mut(self.active) {
            t.pane_mut().auto_dock = decided;
        }
    }

    /// SFTP answered (or went) on the pane showing `view`, in the background. The workspace only learns from it:
    /// the session is remembered as having SFTP or not, for its next tab, and the status bar may say "Files
    /// ready". The dock itself does not move.
    fn sftp_changed(&mut self, view: &gpui::WeakEntity<TerminalView>, cx: &mut Context<Self>) {
        let answer = view.upgrade().and_then(|view| {
            self.tabs.iter().find_map(|t| match t {
                Tab::Terminal(t) => t.panes.iter().find(|p| p.view == view),
                _ => None,
            })
        });
        let learned = answer.and_then(|p| {
            let sftp = p.files.as_ref()?.read(cx).sftp();
            Some((p.session.clone()?, sftp))
        });
        if let Some((id, sftp)) = learned
            && !self.demo
            && self.entry_by_id(&id).is_some()
            && crate::files_auto::seen_after(&mut self.files_seen, &id, sftp)
        {
            self.save_settings();
        }
        cx.notify();
    }

    /// What the dock rule knows about the active tab.
    fn dock_tab(&self) -> crate::files_auto::ActiveTab {
        use crate::files_auto::ActiveTab;
        match self.tabs.get(self.active) {
            Some(Tab::Terminal(t)) => ActiveTab::Terminal {
                choice: t.pane().dock,
                decided: t.pane().auto_dock,
            },
            _ => ActiveTab::Other,
        }
    }

    /// SFTP came up on the active pane after its tab opened without the Files column: the status bar says so.
    fn files_ready(&self, cx: &App) -> bool {
        let sftp = match self.tabs.get(self.active) {
            Some(Tab::Terminal(t)) => t.pane().files.as_ref().map(|f| f.read(cx).sftp()),
            _ => None,
        };
        sftp.is_some_and(|s| crate::files_auto::ready_hint(self.files_auto, self.dock_tab(), s))
    }

    /// "Open Files automatically": once this SSH pane's shell is up, its Files panel connects in the background
    /// (never before the terminal's first frame). The dock then follows files_auto's rule; a server without SFTP
    /// stays quiet.
    fn auto_files(
        &mut self,
        view: &Entity<TerminalView>,
        link: Option<myxterm_sshterm::EngineLink>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.files_auto || !crate::files_auto::tries_sftp(view.read(cx).identity()) {
            return;
        }
        let weak = view.downgrade();
        match link {
            // Built-in engine: right after the shell opens; nothing if the tab closes or the sign-in fails first.
            Some(link) => cx
                .spawn_in(window, async move |ws, cx| {
                    if link.up().await
                        && let Some(view) = weak.upgrade()
                    {
                        let _ = ws
                            .update_in(cx, |ws, window, cx| ws.ensure_files_for(&view, window, cx));
                    }
                })
                .detach(),
            // System ssh: after the first frame; the engine itself waits for the signed-in control master.
            None => cx.on_next_frame(window, move |ws, window, cx| {
                if let Some(view) = weak.upgrade() {
                    ws.ensure_files_for(&view, window, cx);
                }
            }),
        }
    }

    /// Whether the Files dock is shown for the active tab (files_auto::dock_open).
    fn dock_visible(&self, _cx: &App) -> bool {
        crate::files_auto::dock_open(self.files_auto, self.files_open, self.dock_tab())
    }

    /// Multi-input: applies `f` to every other pane in the tab that holds `from`, if that tab is broadcasting.
    fn pane_is_prod(&self, p: &Pane) -> bool {
        p.session
            .as_deref()
            .and_then(|id| self.entry_by_id(id))
            .and_then(|e| e.environment.as_deref())
            .is_some_and(myxterm_sessions::is_prod_env)
    }

    /// Whether pane `p` of tab `t` takes part in multi-input right now (PROD only when included).
    fn pane_receives(&self, t: &TermTab, p: &Pane) -> bool {
        t.broadcast && (t.broadcast_prod || !self.pane_is_prod(p))
    }

    /// Multi-input: applies `f` to every other participating pane of the tab that holds `from`.
    fn mirror(
        &mut self,
        from: &Entity<TerminalView>,
        cx: &mut Context<Self>,
        f: impl Fn(&mut TerminalView, &mut Context<TerminalView>),
    ) {
        let mut targets = Vec::new();
        for tab in &self.tabs {
            if let Tab::Terminal(t) = tab
                && t.broadcast
                && t.panes.iter().any(|p| &p.view == from)
            {
                for p in t.panes.iter().filter(|p| &p.view != from) {
                    if self.pane_receives(t, p) {
                        targets.push(p.view.clone());
                    }
                }
            }
        }
        for v in targets {
            v.update(cx, |v, cx| f(v, cx));
        }
    }

    /// Tells every pane of the active tab whether its own typing is mirrored (excluded PROD panes stay local).
    fn sync_broadcast(&mut self, cx: &mut Context<Self>) {
        self.sync_broadcast_of(self.active, cx);
    }

    /// [`Self::sync_broadcast`] for tab `ti`.
    fn sync_broadcast_of(&mut self, ti: usize, cx: &mut Context<Self>) {
        let Some(Tab::Terminal(t)) = self.tabs.get(ti) else {
            return;
        };
        let flags: Vec<(Entity<TerminalView>, bool)> = t
            .panes
            .iter()
            .map(|p| (p.view.clone(), self.pane_receives(t, p)))
            .collect();
        for (v, on) in flags {
            v.update(cx, |v, _| v.set_broadcast(on));
        }
    }

    /// Splits the active terminal tab: the new pane opens the same destination (an SSH pane reuses the
    /// tab's authenticated connection through the control socket, so there is no second login).
    fn split(&mut self, layout: Layout, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Tab::Terminal(t)) = self.tabs.get(self.active) else {
            // R1 S12: on a cold tab the reason is that it isn't connected, not that it isn't a terminal.
            self.banner = Some(
                if matches!(self.tabs.get(self.active), Some(Tab::Cold(_))) {
                    "此标签页尚未连接，请先点击“连接”再进行分屏。".into()
                } else {
                    "请先打开终端标签页，再进行分屏。".into()
                },
            );
            cx.notify();
            return;
        };
        if t.panes.len() >= MAX_PANES {
            self.banner = Some(format!("每个标签页最多容纳 {MAX_PANES} 个窗格。"));
            cx.notify();
            return;
        }
        let src = t.pane();
        let identity = src.view.read(cx).identity().clone();
        let session = src.session.clone();
        let made = match &identity {
            Identity::Ssh(target) => self.ssh_pane(target.clone(), session, window, cx),
            Identity::Local { .. } => {
                let cmd = self.local_pane_command(session.as_deref());
                self.new_pane(cmd, identity, session, window, cx)
            }
            // Another mosh session to the same host.
            Identity::Mosh { launch, .. } => {
                let cmd = launch.clone();
                self.new_pane(cmd, identity, session, window, cx)
            }
            // A serial port can only be opened once.
            Identity::Serial { port, .. } => Err(std::io::Error::new(
                std::io::ErrorKind::ResourceBusy,
                format!("{port} is already open in this tab; a serial port can't be shared"),
            )),
            // Another telnet connection to the same host.
            Identity::Telnet { host, port } => {
                let spec = crate::backends::telnet_spec(host, *port, (100, 30));
                TerminalView::open_stream(spec, identity, cx)
                    .map(|view| self.wire_pane(view, session, window, cx))
            }
        };
        match made {
            Ok(pane) => {
                let focus = pane.view.focus_handle(cx);
                let at = match self.tabs.get(self.active) {
                    Some(Tab::Terminal(t)) => t.focused + 1,
                    _ => 0,
                };
                self.insert_pane(self.active, at, pane, Some(layout), cx);
                self.tabs_changed(cx);
                window.focus(&focus, cx);
                cx.notify();
            }
            Err(e) => {
                self.banner = Some(format!("无法分屏：{e}"));
                cx.notify();
            }
        }
    }

    fn focus_pane(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Tab::Terminal(t)) = self.tabs.get_mut(self.active) {
            let n = t.panes.len() as isize;
            t.focused = ((t.focused as isize + delta).rem_euclid(n)) as usize;
            let focus = t.pane().view.focus_handle(cx);
            window.focus(&focus, cx);
            self.settle_dock(cx);
            cx.notify();
        }
    }

    fn cycle_layout(&mut self, cx: &mut Context<Self>) {
        if let Some(Tab::Terminal(t)) = self.tabs.get_mut(self.active) {
            t.layout = match t.layout {
                Layout::Columns => Layout::Rows,
                Layout::Rows => Layout::Grid,
                Layout::Grid => Layout::Columns,
            };
            t.fit_splits();
            cx.notify();
        }
    }

    /// Opens a new tab to the destination of tab `ti`'s focused pane (SSH tabs reuse the authenticated connection).
    fn duplicate_tab(&mut self, ti: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Tab::Terminal(t)) = self.tabs.get(ti) else {
            return;
        };
        let p = t.pane();
        let identity = p.view.read(cx).identity().clone();
        let session = p.session.clone();
        let cmd = match &identity {
            Identity::Ssh(target) => {
                let target = target.clone();
                self.open_ssh(target, session, window, cx);
                return;
            }
            // A plain local shell duplicates into the directory it last reported (OSC 7), when that is a directory
            // here; a saved local session keeps its own command and folder.
            Identity::Local { .. }
                if session
                    .as_deref()
                    .and_then(|id| self.entry_by_id(id))
                    .is_none_or(|e| e.kind != Kind::Local) =>
            {
                local_command(crate::tab_menu::local_dir(
                    p.view.read(cx).cwd().map(|d| d.path.as_str()),
                ))
            }
            Identity::Local { .. } => self.local_pane_command(session.as_deref()),
            Identity::Mosh { launch, .. } => launch.clone(),
            Identity::Serial { .. } => {
                self.banner = Some("一个串口只能在一个标签页中打开。".into());
                cx.notify();
                return;
            }
            Identity::Telnet { .. } => {
                // Stream sessions reopen through their saved entry (a new TCP connection).
                match session
                    .as_deref()
                    .and_then(|id| self.entry_by_id(id))
                    .cloned()
                {
                    Some(e) => self.open_entry(&e, true, window, cx),
                    None => {
                        self.banner = Some("请先保存此 Telnet 会话，再进行复制。".into());
                        cx.notify();
                    }
                }
                return;
            }
        };
        self.open_terminal(cmd, identity, session, window, cx);
    }

    /// What the close sheet says about one live pane: its remote target (none for a local shell) and its own
    /// session's environment (APP_REVIEW_R1 #14).
    fn closing_pane(&self, p: &Pane, cx: &App) -> crate::close_sheet::LivePane {
        use crate::close_sheet::{LivePane, Remote};
        let saved = p
            .session
            .as_deref()
            .and_then(|id| self.entry_by_id(id))
            .map(|e| e.name.clone());
        let remote = match p.view.read(cx).identity() {
            Identity::Local { .. } => None,
            Identity::Ssh(t) => Some(Remote {
                name: saved.unwrap_or_else(|| t.host.clone()),
                address: t.label(),
                jump: t.jump.clone(),
            }),
            Identity::Mosh { label, .. } => Some(Remote {
                name: saved.unwrap_or_else(|| label.clone()),
                address: format!("{label} (mosh)"),
                jump: None,
            }),
            Identity::Telnet { host, port } => Some(Remote {
                name: saved.unwrap_or_else(|| host.clone()),
                address: if *port == myxterm_sessions::TELNET_PORT {
                    format!("{host} (Telnet)")
                } else {
                    format!("{host}:{port} (Telnet)")
                },
                jump: None,
            }),
            Identity::Serial { port, settings, .. } => Some(Remote {
                name: saved.unwrap_or_else(|| port.clone()),
                address: format!("{port} {settings}"),
                jump: None,
            }),
        };
        LivePane {
            remote,
            env: self.session_env(p.session.as_deref()),
        }
    }

    /// The close sheet's words for the pending close: every live pane it ends (APP_REVIEW_R1 #14).
    fn close_sheet_text(&self, tabs: &[usize], cx: &App) -> crate::close_sheet::Sheet {
        use crate::close_sheet::Scope;
        if self.pending_disconnect
            && let Some(&i) = tabs.first()
        {
            return self.disconnect_sheet_text(i, cx);
        }
        let panes = |i: &usize| match self.tabs.get(*i) {
            Some(Tab::Terminal(t)) => t.panes.as_slice(),
            _ => &[],
        };
        let (scope, live): (Scope, Vec<_>) = match &self.pending_pane {
            Some(v) => (
                Scope::Pane,
                (0..self.tabs.len())
                    .flat_map(|i| panes(&i).iter())
                    .filter(|p| &p.view == v)
                    .map(|p| self.closing_pane(p, cx))
                    .collect(),
            ),
            None => (
                if self.pending_quit {
                    Scope::Quit
                } else if tabs.len() == 1 {
                    Scope::Tab(
                        self.tabs
                            .get(tabs[0])
                            .map(|t| self.tab_title(t, cx))
                            .unwrap_or_default(),
                    )
                } else {
                    Scope::Tabs(tabs.len())
                },
                tabs.iter()
                    .flat_map(|i| panes(i).iter())
                    .filter(|p| !p.view.read(cx).exited())
                    .map(|p| self.closing_pane(p, cx))
                    .chain(tabs.iter().filter_map(|i| match self.tabs.get(*i) {
                        // An RDP tab is one live remote session (lab finding 2026-11-29: it counted as none).
                        Some(Tab::Rdp(v)) if v.read(cx).is_live() => {
                            let r = v.read(cx);
                            Some(crate::close_sheet::LivePane {
                                remote: Some(crate::close_sheet::Remote {
                                    name: r.title(),
                                    address: r.close_label(),
                                    jump: None,
                                }),
                                env: r.environment(),
                            })
                        }
                        _ => None,
                    }))
                    .collect(),
            ),
        };
        // A running "Run on hosts" counts as live for the guard: the sheet says it is cancelled (TAB_MENU_R1 S2).
        let runs = if self.pending_pane.is_some() {
            0
        } else {
            tabs.iter()
                .filter(|i| matches!(self.tabs.get(**i), Some(Tab::RunOn(v)) if v.read(cx).is_running()))
                .count()
        };
        if self.pending_quit {
            return crate::close_sheet::quit_sheet(&live, runs, &self.quit_work(cx));
        }
        crate::close_sheet::sheet_with_runs(&scope, &live, runs)
    }

    /// "Close anyway?" for tabs that still hold live sessions. PROD: no keyboard default, a click is required.
    /// Remote closes name every host they disconnect (UI_SPEC §5, APP_REVIEW_R1 #14); Cancel is selected first.
    fn close_box(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let tabs = self.pending_tabs()?;
        let sheet = self.close_sheet_text(&tabs, cx);
        let prod = sheet.prod;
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
                        // Tab / Shift+Tab are bound to FocusNextControl / FocusPrevControl for the whole workspace,
                        // which moved focus out of the sheet before its key handler saw them (RC1 S7.04: Tab never
                        // reached Close). The sheet takes the actions itself and moves between its two buttons.
                        .on_action(cx.listener(|ws, _: &FocusNextControl, _, cx| {
                            ws.close_on_confirm = !ws.close_on_confirm;
                            cx.notify();
                        }))
                        .on_action(cx.listener(|ws, _: &FocusPrevControl, _, cx| {
                            ws.close_on_confirm = !ws.close_on_confirm;
                            cx.notify();
                        }))
                        .on_key_down(cx.listener(move |ws, ev: &KeyDownEvent, window, cx| {
                            // Keyboard path (UI review R2 B2/B3): Cancel is selected first; Tab / arrows move between
                            // the two buttons; Enter or Space presses the selected one. Enter alone never disconnects.
                            match ev.keystroke.key.as_str() {
                                "escape" => {
                                    ws.pending_close = None;
                                    ws.pending_disconnect = false;
                                    ws.pending_quit = false;
                                    ws.pending_pane = None;
                                    ws.activate(ws.active, window, cx);
                                }
                                "tab" | "left" | "right" => {
                                    ws.close_on_confirm = !ws.close_on_confirm;
                                    cx.notify();
                                }
                                "enter" | "space" => {
                                    if ws.close_on_confirm {
                                        ws.confirm_pending(window, cx);
                                    } else {
                                        ws.pending_close = None;
                                        ws.pending_disconnect = false;
                                        ws.pending_quit = false;
                                        ws.pending_pane = None;
                                        ws.activate(ws.active, window, cx);
                                    }
                                }
                                _ => return,
                            }
                            cx.stop_propagation();
                        }))
                        // Width follows the content but never exceeds the window (resize bug: the confirm button ran
                        // past the box when hint + both buttons didn't fit one row).
                        .w(px(480.0))
                        .max_w(gpui::relative(0.92))
                        .p_4()
                        .bg(c(color::SURFACE))
                        .border_1()
                        .border_color(c(if prod {
                            color::PROD
                        } else {
                            color::SEPARATOR_STRONG
                        }))
                        .rounded(px(size::R_XL))
                        .shadow(theme::elevation(3))
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_size(px(14.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c(color::TEXT))
                                .when(prod, |d| d.child(env_plate("prod", true)))
                                .child(sheet.title.clone()),
                        )
                        .child(
                            div()
                                .text_color(c(color::TEXT_SECONDARY))
                                .child(sheet.body.clone()),
                        )
                        // One line per remote target: its own environment plate, then the hop chain to `user@host`.
                        .when(!sheet.hosts.is_empty(), |d| {
                            // Every PROD host is listed (never "and N more"), so the list scrolls when long.
                            let mut list = div()
                                .id("close-hosts")
                                .max_h(px(220.0))
                                .overflow_y_scroll()
                                .flex()
                                .flex_col()
                                .gap_1();
                            for h in &sheet.hosts {
                                list = list.child(
                                    div()
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .w(px(44.0))
                                                .flex_none()
                                                .when_some(h.env.as_deref(), |d, e| {
                                                    d.child(env_plate(e, true))
                                                }),
                                        )
                                        .child(hop_chain(&h.address, h.jump.as_deref()))
                                        .when(h.panes > 1, |d| {
                                            d.child(
                                                div()
                                                    .flex_none()
                                                    .text_size(px(size::UI_SECONDARY))
                                                    .text_color(c(color::TEXT_TERTIARY))
                                                    .child(format!("{} 个窗格", h.panes)),
                                            )
                                        }),
                                );
                            }
                            if sheet.more > 0 {
                                list = list.child(
                                    div()
                                        .pl(px(52.0))
                                        .text_size(px(size::UI_SECONDARY))
                                        .text_color(c(color::TEXT_TERTIARY))
                                        .child(format!("以及另外 {} 项", sheet.more)),
                                );
                            }
                            d.child(list)
                        })
                        .when(!sheet.tail.is_empty(), |d| {
                            d.child(
                                div()
                                    .text_color(c(color::TEXT_SECONDARY))
                                    .child(sheet.tail.clone()),
                            )
                        })
                        .child(
                            div()
                                .text_size(px(size::CAPTION))
                                .text_color(c(color::TEXT_TERTIARY))
                                .child(if prod {
                                    "生产环境 · 按 Tab 选择“关闭”再按 ↩ · Esc 取消"
                                } else {
                                    "按 Tab 选择“关闭”再按 ↩ · Esc 取消"
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .justify_end()
                                .items_center()
                                .gap_3()
                                .child(
                                    Self::button("close-cancel", "close", "取消", false)
                                        .when(!self.close_on_confirm, |d| {
                                            d.shadow(theme::focus_ring())
                                        })
                                        .on_click(cx.listener(|ws, _, window, cx| {
                                            ws.pending_close = None;
                                            ws.pending_disconnect = false;
                                            ws.pending_quit = false;
                                            ws.pending_pane = None;
                                            ws.activate(ws.active, window, cx);
                                        })),
                                )
                                .child(
                                    Self::button_kind(
                                        "close-confirm",
                                        "close",
                                        if self.pending_disconnect {
                                            "断开连接"
                                        } else if self.pending_quit && sheet.hosts.is_empty() {
                                            "退出"
                                        } else {
                                            "关闭并断开连接"
                                        },
                                        ButtonKind::Danger,
                                    )
                                    // Destructive confirm: filled red when a PROD session is in it (DES-007 §5.9).
                                    .when(prod, |d| {
                                        d.bg(c(color::PROD)).text_color(c(color::ON_FILL))
                                    })
                                    .when(self.close_on_confirm, |d| d.shadow(theme::focus_ring()))
                                    .on_click(cx.listener(
                                        |ws, _, window, cx| ws.confirm_pending(window, cx),
                                    )),
                                ),
                        ),
                ),
        )
    }

    /// Toggles multi-input for the active tab. A tab with a PROD pane needs a second toggle within the same
    /// state (the banner says so): typing into many production hosts at once must be deliberate.
    fn toggle_broadcast(&mut self, cx: &mut Context<Self>) {
        let Some(Tab::Terminal(t)) = self.tabs.get_mut(self.active) else {
            return;
        };
        if t.panes.len() < 2 {
            self.banner = Some("同步输入至少需要两个窗格，请先进行分屏。".into());
            cx.notify();
            return;
        }
        t.broadcast = !t.broadcast;
        if !t.broadcast {
            t.broadcast_prod = false;
        }
        self.broadcast_armed = false;
        self.sync_broadcast(cx);
        cx.notify();
    }

    /// Includes or excludes PROD panes from multi-input. Including needs a second, deliberate request.
    fn toggle_broadcast_prod(&mut self, cx: &mut Context<Self>) {
        let Some(Tab::Terminal(t)) = self.tabs.get_mut(self.active) else {
            return;
        };
        if !t.broadcast {
            return;
        }
        if t.broadcast_prod {
            t.broadcast_prod = false;
        } else if !self.broadcast_armed {
            self.broadcast_armed = true;
            cx.notify();
            return;
        } else {
            t.broadcast_prod = true;
        }
        self.broadcast_armed = false;
        self.sync_broadcast(cx);
        cx.notify();
    }

    /// Closes the pane holding `view` (the tab when it is the last pane).
    fn close_pane_of(
        &mut self,
        view: &Entity<TerminalView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ti) = self.tabs.iter().position(
            |t| matches!(t, Tab::Terminal(tt) if tt.panes.iter().any(|p| &p.view == view)),
        ) else {
            return;
        };
        if let Some(Tab::Terminal(t)) = self.tabs.get_mut(ti)
            && t.panes.len() > 1
        {
            if let Some(pi) = t.panes.iter().position(|p| &p.view == view) {
                t.fit_splits();
                t.panes.remove(pi);
                let (cols, n) = (t.cols(), t.panes.len());
                // Its space goes to its neighbour (side by side or stacked); a grid reflows to equal shares.
                t.splits.remove(pi, cols, n);
                t.focused = t.focused.min(t.panes.len() - 1);
                (t.broadcast, t.broadcast_prod) =
                    pane_split::multi_input_after_close(n, t.broadcast, t.broadcast_prod);
                if !t.broadcast {
                    t.pane().view.update(cx, |v, _| v.set_broadcast(false));
                }
            }
            if ti == self.active {
                self.activate(ti, window, cx);
            }
            // The closed pane may have been the one keeping its tab's place in the bulk-connect queue: no pane event
            // says so, so the queue looks now (BUG-079).
            self.queue_event(window, cx);
            cx.notify();
            return;
        }
        self.close(ti, window, cx);
    }

    /// Gives keyboard focus back to the active tab's focused pane (or the tab's own view) without other side effects.
    /// Applies a theme choice now, remembers it, and (for System) follows the OS appearance.
    fn set_theme_choice(
        &mut self,
        choice: crate::app_settings::ThemeChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.theme_choice = choice;
        apply_theme(choice, window);
        self.save_settings();
        window.refresh();
        cx.notify();
    }

    fn refocus_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.tabs.get(self.active) {
            Some(Tab::Terminal(t)) => window.focus(&t.pane().view.focus_handle(cx), cx),
            Some(Tab::Home) => window.focus(&self.home_focus, cx),
            Some(Tab::Credentials(v)) => window.focus(&v.focus_handle(cx), cx),
            Some(Tab::Tunnels(v)) => window.focus(&v.focus_handle(cx), cx),
            Some(Tab::NetTools(v)) => window.focus(&v.focus_handle(cx), cx),
            Some(Tab::Keys(v)) => window.focus(&v.focus_handle(cx), cx),
            Some(Tab::RunOn(v)) => window.focus(&v.focus_handle(cx), cx),
            Some(Tab::Commander(v)) => window.focus(&v.focus_handle(cx), cx),
            Some(Tab::Rdp(v)) => window.focus(&v.focus_handle(cx), cx),
            Some(Tab::Cold(t)) => window.focus(&t.default_focus(), cx),
            Some(Tab::Workspaces) => window.focus(&self.wsp.page_focus, cx),
            _ => window.focus(&self.focus, cx),
        }
    }

    fn activate(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        if i >= self.tabs.len() {
            return;
        }
        // Switching tabs dismisses floating UI: otherwise the palette could stay on screen with keyboard focus
        // already on the new tab, so Esc no longer reached it (found in the phase A pass).
        self.palette = None;
        self.menu = None;
        self.active = i;
        // A session edited to PROD since this cold tab was restored: the card starts on its body, not Connect.
        self.refresh_cold_gate(i);
        let key = self.tabs[i].key();
        self.tab_mru.retain(|k| *k != key);
        self.tab_mru.insert(0, key);
        self.tab_mru.truncate(256);
        // Focus set by activation is automatic, not keyboard navigation (R3 C5).
        self.tab_nav = false;
        // Coming to a tab is when the Files dock follows what SFTP answered meanwhile (BUG-075).
        self.settle_dock(cx);
        if self.dock_visible(cx) {
            self.ensure_files(window, cx);
        }
        match &self.tabs[i] {
            Tab::Terminal(t) => window.focus(&t.pane().view.focus_handle(cx), cx),
            Tab::About(_) => window.focus(&self.focus, cx),
            Tab::Credentials(v) => window.focus(&v.focus_handle(cx), cx),
            Tab::Tunnels(v) => window.focus(&v.focus_handle(cx), cx),
            Tab::NetTools(v) => window.focus(&v.focus_handle(cx), cx),
            Tab::Keys(v) => window.focus(&v.focus_handle(cx), cx),
            Tab::RunOn(v) => window.focus(&v.focus_handle(cx), cx),
            Tab::Settings => match &self.settings_search {
                Some(s) => window.focus(&s.focus_handle(cx), cx),
                None => window.focus(&self.focus, cx),
            },
            Tab::Commander(v) => window.focus(&v.focus_handle(cx), cx),
            Tab::Rdp(v) => window.focus(&v.focus_handle(cx), cx),
            Tab::Updates => window.focus(&self.focus, cx),
            Tab::Workspaces => window.focus(&self.wsp.page_focus, cx),
            Tab::Cold(t) => window.focus(&t.default_focus(), cx),
            Tab::Home => window.focus(&self.home_focus, cx),
        }
        // Hidden RDP tabs draw nothing and ask their server to stop sending (RDP_EMBED_R1 Q4, P-10).
        let rdp: Vec<(usize, Entity<crate::rdp_view::RdpView>)> = self
            .tabs
            .iter()
            .enumerate()
            .filter_map(|(j, t)| match t {
                Tab::Rdp(v) => Some((j, v.clone())),
                _ => None,
            })
            .collect();
        for (j, v) in rdp {
            v.update(cx, |v, cx| v.set_visible(j == i, window, cx));
        }
        // R1 N4: a cold tab of local shells only starts when it is looked at (no network, no credentials).
        if matches!(&self.tabs[i], Tab::Cold(t) if t.local_only) {
            self.connect_cold(i, workspaces_view::Why::Looked, window, cx);
        }
        self.tabs_changed(cx);
        cx.notify();
    }

    /// Creates the active SSH tab's Files panel on first use (bound to that tab's host for its lifetime).
    fn ensure_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Tab::Terminal(t)) = self.tabs.get(self.active) {
            let view = t.pane().view.clone();
            self.ensure_files_for(&view, window, cx);
        }
    }

    /// Creates the Files panel of the pane showing `view` (any tab) if it has none yet. Built-in-engine panes open
    /// SFTP on their own connection (link), system ssh panes through the control master.
    fn ensure_files_for(
        &mut self,
        view: &Entity<TerminalView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ti) = self
            .tabs
            .iter()
            .position(|t| matches!(t, Tab::Terminal(t) if t.panes.iter().any(|p| &p.view == view)))
        else {
            return; // the tab closed meanwhile
        };
        // The environment of *this pane's* session, looked up before the tab is borrowed mutably. Never the tab's
        // (the most severe across its panes): in a LAB + PROD split, Files opened from the LAB pane must not say PROD,
        // nor the PROD pane's say LAB (APP_REVIEW_R1 #1).
        let env = match &self.tabs[ti] {
            Tab::Terminal(t) => t
                .panes
                .iter()
                .find(|p| &p.view == view)
                .and_then(|p| self.session_env(p.session.as_deref())),
            _ => None,
        };
        let Some(Tab::Terminal(t)) = self.tabs.get_mut(ti) else {
            return;
        };
        let Some(pane) = t.panes.iter_mut().find(|p| &p.view == view) else {
            return;
        };
        if pane.files.is_some() {
            return;
        }
        let Identity::Ssh(target) = view.read(cx).identity().clone() else {
            return;
        };
        let link = pane.link.clone();
        let cwd = view.read(cx).cwd().cloned();
        let fc = match &pane.conn {
            Some(fc) => fc.clone(),
            None => {
                let fc = cx.new(|cx| FileConn::new(&target, link, env, cx));
                pane.conn = Some(fc.clone());
                fc
            }
        };
        let panel = cx.new(|cx| {
            let mut panel = FilesPanel::new(fc, &target, cx);
            if let Some(wd) = cwd {
                panel.set_terminal_cwd(wd, cx);
            }
            panel
        });
        pane.files = Some(panel.clone());
        self.wire_files(view, &panel, window, cx);
        cx.notify();
    }

    /// The Files panel hears its own pane's OSC 7 reports (SFTP-003; the panel checks the host) and asks for
    /// "Open terminal here" (SFTP-105).
    fn wire_files(
        &mut self,
        view: &Entity<TerminalView>,
        panel: &Entity<FilesPanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = panel.downgrade();
        self._subs
            .push(cx.subscribe(view, move |_, view, ev: &TerminalEvent, cx| {
                if matches!(ev, TerminalEvent::CwdChanged)
                    && let Some(wd) = view.read(cx).cwd().cloned()
                {
                    let _ = weak.update(cx, |p, cx| p.set_terminal_cwd(wd, cx));
                }
            }));
        let source = view.downgrade();
        self._subs.push(cx.subscribe_in(
            panel,
            window,
            move |ws, _, ev: &FilesEvent, window, cx| match ev {
                FilesEvent::OpenTerminalHere(dir) => {
                    if let Some(view) = source.upgrade() {
                        ws.open_terminal_here(&view, dir, window, cx);
                    }
                }
                // Nothing moves: not the dock (files_auto, BUG-075), not the keyboard.
                FilesEvent::SftpChanged => ws.sftp_changed(&source, cx),
                FilesEvent::OpenCommander => {
                    if let Some(view) = source.upgrade() {
                        ws.open_commander_for(&view, window, cx);
                    }
                }
            },
        ));
    }

    /// "Open in Commander" (SFTP-005): a Commander tab over the SFTP connection of the SSH pane showing `view`, bound
    /// to that pane's host and identity (no second sign-in; FTP_COMMANDER_R1 M4: only from an SSH tab). An open
    /// Commander for the same connection is reused.
    fn open_commander_for(
        &mut self,
        view: &Entity<TerminalView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.menu = None;
        let Some(ti) = self
            .tabs
            .iter()
            .position(|t| matches!(t, Tab::Terminal(t) if t.panes.iter().any(|p| &p.view == view)))
        else {
            return;
        };
        let env = self.tab_env(&self.tabs[ti], cx);
        let Identity::Ssh(target) = view.read(cx).identity().clone() else {
            self.banner =
                Some("请从 SSH 标签页打开双栏文件管理器，它会复用该标签页的连接。".into());
            cx.notify();
            return;
        };
        let title = view.read(cx).title().to_string();
        let Some(Tab::Terminal(t)) = self.tabs.get_mut(ti) else {
            return;
        };
        let Some(pane) = t.panes.iter_mut().find(|p| &p.view == view) else {
            return;
        };
        let fc = match &pane.conn {
            Some(fc) => fc.clone(),
            None => {
                let link = pane.link.clone();
                let fc = cx.new(|cx| FileConn::new(&target, link, env, cx));
                pane.conn = Some(fc.clone());
                fc
            }
        };
        if let Some(i) = self
            .tabs
            .iter()
            .position(|t| matches!(t, Tab::Commander(v) if v.read(cx).connection() == &fc))
        {
            self.activate(i, window, cx);
            return;
        }
        let weak = view.downgrade();
        let commander = cx.new(|cx| CommanderView::new(fc, weak, title, cx));
        // Right after its SSH tab, so the pair stays together in the tab bar.
        let at = (ti + 1).min(self.tabs.len());
        self.tabs.insert(at, Tab::Commander(commander));
        if self.active >= at {
            self.active += 1;
        }
        self.activate(at, window, cx);
    }

    /// The palette / menu command: the active tab's focused SSH pane.
    fn open_commander(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.tabs.get(self.active) {
            Some(Tab::Terminal(t)) => {
                let view = t.pane().view.clone();
                self.open_commander_for(&view, window, cx);
            }
            Some(Tab::Commander(_)) => {}
            _ => {
                self.banner =
                    Some("请从 SSH 标签页打开双栏文件管理器，复用当前连接，无需再次登录。".into());
                cx.notify();
            }
        }
    }

    /// Opens a pane next to `source` on the same host (same control master: no second sign-in) that starts in `dir`.
    fn open_terminal_here(
        &mut self,
        source: &Entity<TerminalView>,
        dir: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let identity = source.read(cx).identity().clone();
        let Identity::Ssh(target) = &identity else {
            return;
        };
        let Some(pos) = self.tabs.iter().position(
            |t| matches!(t, Tab::Terminal(t) if t.panes.iter().any(|p| &p.view == source)),
        ) else {
            return;
        };
        let Some(cmd) = target.command_in_dir(dir) else {
            self.banner = Some("无法将该文件夹名称传递给 Shell。".into());
            cx.notify();
            return;
        };
        let session = match &self.tabs[pos] {
            Tab::Terminal(t) if t.panes.len() >= MAX_PANES => {
                self.banner = Some(format!("每个标签页最多容纳 {MAX_PANES} 个窗格。"));
                cx.notify();
                return;
            }
            Tab::Terminal(t) => t
                .panes
                .iter()
                .find(|p| &p.view == source)
                .and_then(|p| p.session.clone()),
            _ => None,
        };
        match self.new_pane(cmd, identity.clone(), session, window, cx) {
            Ok(pane) => {
                let focus = pane.view.focus_handle(cx);
                let at = match self.tabs.get(pos) {
                    Some(Tab::Terminal(t)) => t
                        .panes
                        .iter()
                        .position(|p| &p.view == source)
                        .map_or(t.panes.len(), |i| i + 1),
                    _ => 0,
                };
                self.insert_pane(pos, at, pane, None, cx);
                window.focus(&focus, cx);
                cx.notify();
            }
            Err(e) => {
                self.banner = Some(format!("无法在此打开终端：{e}"));
                cx.notify();
            }
        }
    }

    fn files_dock(&self, cx: &App) -> gpui::AnyElement {
        match self.tabs.get(self.active) {
            Some(Tab::Terminal(t)) if t.pane().files.is_some() => t
                .pane()
                .files
                .clone()
                .map(|p| p.into_any_element())
                .unwrap_or_else(|| div().into_any_element()),
            other => {
                let local = matches!(other, Some(Tab::Terminal(t)) if matches!(t.pane().view.read(cx).identity(), Identity::Local { .. }));
                div()
                    .size_full()
                    .p_3()
                    .bg(c(color::SURFACE))
                    .text_size(px(size::UI_TEXT))
                    .text_color(c(color::TEXT_SECONDARY))
                    .child(
                        div()
                            .text_size(px(size::CAPTION))
                            .font_weight(FontWeight::SEMIBOLD)
                            .pb_2()
                            .child("FILES"),
                    )
                    .child(if local {
                        format!(
                            "文件面板用于 SSH 会话。当前为本地 Shell，请使用 {} 管理本地文件。",
                            crate::platform::file_manager()
                        )
                    } else {
                        "请打开 SSH 会话以浏览远程文件。".to_string()
                    })
                    .into_any_element()
            }
        }
    }

    /// Live (not exited) terminal panes in tab `i`, and whether any of them is a PROD session.
    fn live_panes(&self, i: usize, cx: &App) -> (usize, bool) {
        match self.tabs.get(i) {
            Some(Tab::Terminal(t)) => {
                let live: Vec<&Pane> = t
                    .panes
                    .iter()
                    .filter(|p| !p.view.read(cx).exited())
                    .collect();
                let prod = live.iter().any(|p| {
                    p.session
                        .as_deref()
                        .and_then(|id| self.entry_by_id(id))
                        .and_then(|e| e.environment.as_deref())
                        .is_some_and(myxterm_sessions::is_prod_env)
                });
                (live.len(), prod)
            }
            Some(Tab::Rdp(v)) => {
                let v = v.read(cx);
                (usize::from(v.is_live()), v.is_live() && v.is_prod())
            }
            // A run in progress asks once before closing; closing then behaves as Cancel (AUTO-002 B8).
            Some(Tab::RunOn(v)) => (usize::from(v.read(cx).is_running()), false),
            _ => (0, false),
        }
    }

    /// Whether closing `tabs` needs the close guard: a live remote session, a running Run on hosts, or a local shell
    /// that isn't idle at its prompt (S3.01). Asked once per close request, never while drawing; the local shells are
    /// checked together (one `ps` on macOS) and only when nothing else already decided it.
    fn close_asks(&self, tabs: &[usize], cx: &App) -> bool {
        let mut shells = Vec::new();
        for &i in tabs {
            let (live, _) = self.live_panes(i, cx);
            if live == 0 {
                continue;
            }
            let Some(Tab::Terminal(t)) = self.tabs.get(i) else {
                return true; // a live RDP tab or a running Run on hosts
            };
            for p in &t.panes {
                let v = p.view.read(cx);
                if v.exited() {
                    continue;
                }
                match v.local_shell_pid() {
                    Some(pid) => shells.push(pid),
                    None => return true,
                }
            }
        }
        if shells.is_empty() {
            return false;
        }
        let idle = crate::shell_idle::idle_of(&shells);
        shells.iter().any(|pid| !idle.contains(pid))
    }

    /// Closes tabs, asking first when any of them still has a live session (TERM-105 close guard).
    fn request_close(&mut self, mut tabs: Vec<usize>, window: &mut Window, cx: &mut Context<Self>) {
        tabs.retain(|&i| i < self.tabs.len() && !matches!(self.tabs[i], Tab::Home));
        if tabs.is_empty() {
            return;
        }
        if !self.close_asks(&tabs, cx) {
            self.close_now(tabs, window, cx);
        } else {
            self.menu = None;
            self.pending_disconnect = false;
            self.pending_close = Some(self.keys_of(&tabs));
            self.close_on_confirm = false;
            window.focus(&self.close_focus, cx);
            cx.notify();
        }
    }

    /// The keys (`Tab::key`) of the tabs at `idx`.
    fn keys_of(&self, idx: &[usize]) -> Vec<u64> {
        idx.iter()
            .filter_map(|&i| self.tabs.get(i).map(Tab::key))
            .collect()
    }

    /// Where the tabs with `keys` are now; a tab that is gone is skipped.
    fn indices_of(&self, keys: &[u64]) -> Vec<usize> {
        let now: Vec<u64> = self.tabs.iter().map(Tab::key).collect();
        crate::tab_menu::resolve(keys, &now)
    }

    fn tab_index(&self, key: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.key() == key)
    }

    /// The tabs the open close sheet is about, as they are now (BUG-091). A close or a Disconnect finds its tabs by
    /// key: one that went away meanwhile is skipped, a moved one is found where it is now, and a tab opened meanwhile
    /// is never added. A quit is about every tab open now, so its sheet counts what quitting really ends. A pane's
    /// close is about that pane (the list is empty; the sheet reads `pending_pane`). `None`: no sheet, or nothing it
    /// was about is left, so there is nothing to ask and nothing to close.
    fn pending_tabs(&self) -> Option<Vec<usize>> {
        let keys = self.pending_close.as_ref()?;
        if self.pending_quit {
            return Some(
                (0..self.tabs.len())
                    .filter(|&i| !matches!(self.tabs[i], Tab::Home))
                    .collect(),
            );
        }
        if let Some(v) = &self.pending_pane {
            let open = self
                .tabs
                .iter()
                .any(|t| matches!(t, Tab::Terminal(tt) if tt.panes.iter().any(|p| &p.view == v)));
            return open.then(Vec::new);
        }
        let tabs = self.indices_of(keys);
        (!tabs.is_empty()).then_some(tabs)
    }

    /// The close sheet goes away without closing anything, and the keyboard goes back to the active tab once it is
    /// drawn (`close_refocus`).
    fn drop_pending_close(&mut self) {
        if self.pending_close.take().is_some() {
            self.close_refocus = true;
        }
        self.pending_disconnect = false;
        self.pending_quit = false;
        self.pending_pane = None;
    }

    fn close_now(&mut self, mut tabs: Vec<usize>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(view) = self.pending_pane.take() {
            self.close_pane_of(&view, window, cx);
            return;
        }
        if std::mem::take(&mut self.pending_quit) {
            cx.quit();
            return;
        }
        tabs.sort_unstable();
        tabs.dedup();
        for &i in tabs.iter().rev() {
            if i < self.tabs.len() {
                self.remember_closed_tab(i, cx);
                let gone = self.tabs.remove(i);
                self.forget_tab(gone.key());
                if self.active > i {
                    self.active -= 1;
                }
            }
        }
        if self.tabs.is_empty() {
            cx.quit();
            return;
        }
        let next = self.active.min(self.tabs.len() - 1);
        self.activate(next, window, cx);
        // A closed tab may have held a place in the bulk-connect queue.
        self.queue_event(window, cx);
    }

    /// A closed tab's custom title, pill position, rename and menu go with it.
    fn forget_tab(&mut self, key: u64) {
        // A tab that goes while the close sheet is open (its shell exited, a queue replaced it) leaves the sheet; a
        // sheet with nothing left to close goes away and closes nothing (BUG-091). A quit stays a quit.
        if !self.pending_quit
            && let Some(keys) = self.pending_close.as_mut()
        {
            keys.retain(|k| *k != key);
            if self.pending_tabs().is_none() {
                self.drop_pending_close();
            }
        }
        self.wsp.queue.remove(key);
        self.tab_names.remove(&key);
        self.tab_bounds.borrow_mut().remove(&key);
        if self.renaming.as_ref().is_some_and(|r| r.key == key) {
            self.renaming = None;
        }
        if matches!(self.menu.as_ref().map(|m| &m.target), Some(MenuTarget::Tab(k)) if *k == key) {
            self.menu = None;
        }
    }

    fn close(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        if i >= self.tabs.len() {
            return;
        }
        self.remember_closed_tab(i, cx);
        let gone = self.tabs.remove(i);
        self.forget_tab(gone.key());
        if self.tabs.is_empty() {
            cx.quit(); // last tab closed: quit, like closing the last window
            return;
        }
        let next = self.active.min(self.tabs.len() - 1);
        self.activate(next, window, cx);
        // A closed tab may have held a place in the bulk-connect queue.
        self.queue_event(window, cx);
    }

    /// credential id → number of saved sessions using it (shown in the Credentials tab).
    /// Saved sessions per credential id. Also published for the sign-in cards' "used by N sessions"
    /// ([`crate::vault_io::sessions_using`]).
    fn credential_usage(&self) -> std::collections::HashMap<String, usize> {
        let m = credential_usage_of(self.store.iter().flat_map(|s| s.entries()));
        crate::vault_io::set_usage(m.clone());
        m
    }

    /// BUG-089: the "used by N sessions" counts follow the sessions file. They were taken only when the Credentials
    /// tab was opened from the menu, so a session saved (or deleted, duplicated, imported) while the tab stayed open
    /// left its rows, Forget's warning and the sign-in cards' count behind ("used by 0 sessions" with a Telnet
    /// session using the credential). Cheap unless the sessions file changed: one integer compared per call.
    fn sync_credential_usage(&mut self, cx: &mut Context<Self>) {
        let rev = self.store.as_ref().map(|s| s.revision());
        if self.usage_seen == rev {
            return;
        }
        self.usage_seen = rev;
        let usage = self.credential_usage();
        for t in &self.tabs {
            if let Tab::Credentials(v) = t {
                v.update(cx, |v, cx| v.set_usage(usage.clone(), cx));
            }
        }
    }

    fn open_credentials(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        let usage = self.credential_usage();
        if let Some(i) = self
            .tabs
            .iter()
            .position(|t| matches!(t, Tab::Credentials(_)))
        {
            if let Some(Tab::Credentials(v)) = self.tabs.get(i) {
                v.update(cx, |v, cx| v.set_usage(usage, cx));
            }
            self.activate(i, window, cx);
            return;
        }
        let view = cx.new(|cx| CredentialsView::new(usage, cx));
        self.tabs.push(Tab::Credentials(view));
        self.activate(self.tabs.len() - 1, window, cx);
    }

    fn session_snapshot(&self) -> Vec<Entry> {
        self.store
            .iter()
            .flat_map(|s| s.entries())
            .chain(self.imported.iter())
            .cloned()
            .collect()
    }

    fn open_tunnels(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        let sessions = self.session_snapshot();
        let view = match &self.tunnels {
            Some(v) => {
                v.update(cx, |v, cx| v.set_sessions(sessions, cx));
                v.clone()
            }
            None => {
                let v = cx.new(|cx| TunnelsView::new(sessions, cx));
                self.tunnels = Some(v.clone());
                v
            }
        };
        if let Some(i) = self.tabs.iter().position(|t| matches!(t, Tab::Tunnels(_))) {
            self.activate(i, window, cx);
            return;
        }
        self.tabs.push(Tab::Tunnels(view));
        self.activate(self.tabs.len() - 1, window, cx);
    }

    /// The sessions the sidebar selection stands for: selected sessions, then every session in selected folders
    /// (sub-folders included, collapsed or not), else the single selected session. Each id once, in that order.
    fn run_on_selection(&self) -> Vec<String> {
        let (mut ids, folders) = self.selection_payload();
        if let Some(store) = &self.store {
            for f in &folders {
                ids.extend(store.in_folder(f));
            }
        }
        if ids.is_empty()
            && let Some(id) = self.selected.as_deref().filter(|id| *id != "local")
        {
            ids.push(id.to_string());
        }
        let mut seen = std::collections::HashSet::new();
        ids.retain(|id| seen.insert(id.clone()));
        ids
    }

    /// Run command on hosts (AUTO-002): one tab, prefilled with the sidebar selection. Opening it never runs anything.
    fn open_run_on(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        let ids = self.run_on_selection();
        if let Some(i) = self.tabs.iter().position(|t| matches!(t, Tab::RunOn(_))) {
            if let Some(Tab::RunOn(v)) = self.tabs.get(i) {
                v.update(cx, |v, cx| v.set_selection(ids, cx));
            }
            self.activate(i, window, cx);
            return;
        }
        let ws = cx.weak_entity();
        let sessions: crate::run_on_view::SessionSource = std::rc::Rc::new(move |cx: &App| {
            ws.upgrade()
                .map(|w| w.read(cx).session_snapshot())
                .unwrap_or_default()
        });
        let ws = cx.weak_entity();
        let log_root: crate::run_on_view::LogRoot = std::rc::Rc::new(move |cx: &App| {
            ws.upgrade()
                .ok_or_else(|| "窗口正在关闭".to_string())
                .and_then(|w| w.read(cx).log_settings.root())
        });
        let view = cx.new(|cx| RunOnView::new(ids, sessions, log_root, cx));
        self.tabs.push(Tab::RunOn(view));
        self.activate(self.tabs.len() - 1, window, cx);
    }

    /// Network tools (TOOL-001): one tab; its target is prefilled with the active SSH tab's host, else the selected
    /// session's host. Opening it never runs anything.
    fn open_nettools(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        let host = match self.tabs.get(self.active) {
            Some(Tab::Terminal(t)) => match t.pane().view.read(cx).identity() {
                Identity::Ssh(s) => Some(s.host.clone()),
                Identity::Telnet { host, .. } => Some(host.clone()),
                _ => None,
            },
            _ => None,
        }
        .or_else(|| {
            let id = self.selected.as_deref()?;
            self.entry_by_id(id).map(|e| e.host.clone())
        })
        .filter(|h| !h.is_empty());
        if let Some(i) = self.tabs.iter().position(|t| matches!(t, Tab::NetTools(_))) {
            if let Some(Tab::NetTools(v)) = self.tabs.get(i) {
                v.update(cx, |v, cx| v.suggest(host, cx));
            }
            self.activate(i, window, cx);
            return;
        }
        let view = cx.new(|cx| NettoolsView::new(host, cx));
        self.tabs.push(Tab::NetTools(view));
        self.activate(self.tabs.len() - 1, window, cx);
    }

    /// SSH keys, agent and known hosts (SSH-014): one tab. Opening it reads ~/.ssh and known_hosts off the UI thread and
    /// never contacts the agent.
    fn open_keys(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        if let Some(i) = self.tabs.iter().position(|t| matches!(t, Tab::Keys(_))) {
            self.activate(i, window, cx);
            return;
        }
        let ws = cx.weak_entity();
        let targets: crate::keys_view::TargetSource = std::rc::Rc::new(move |cx: &App| {
            ws.upgrade()
                .map(|w| w.read(cx).deploy_targets(cx))
                .unwrap_or_default()
        });
        let view = cx.new(|cx| KeysView::new(targets, cx));
        self.tabs.push(Tab::Keys(view));
        self.activate(self.tabs.len() - 1, window, cx);
    }

    /// Open SSH panes on the built-in engine that are signed in: where a public key can be deployed over the pane's own
    /// connection (SSH-111). System-OpenSSH panes have no engine link and are not offered.
    fn deploy_targets(&self, cx: &App) -> Vec<crate::keys_view::DeployTarget> {
        let mut out = Vec::new();
        for tab in &self.tabs {
            let Tab::Terminal(t) = tab else { continue };
            for p in &t.panes {
                let Some(link) = p.link.as_ref().filter(|l| l.is_up()) else {
                    continue;
                };
                let view = p.view.read(cx);
                let Identity::Ssh(target) = view.identity() else {
                    continue;
                };
                let env = self.session_env(p.session.as_deref());
                out.push(crate::keys_view::DeployTarget {
                    label: format!("{} \u{2014} {}", target.label(), view.title()),
                    prod: crate::close_sheet::is_prod(env.as_deref()),
                    link: link.clone(),
                });
            }
        }
        out
    }

    fn open_about(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(i) = self.tabs.iter().position(|t| matches!(t, Tab::About(_))) {
            self.activate(i, window, cx);
            return;
        }
        let view = cx.new(|_| AboutView::new());
        self.tabs.push(Tab::About(view));
        self.activate(self.tabs.len() - 1, window, cx);
    }

    fn save_target(&mut self, t: &SshTarget) -> Result<String, String> {
        let store = self
            .store
            .as_mut()
            .ok_or("saved sessions are unavailable")?;
        let mut e = myxterm_sessions::entry(&t.label(), &t.host, t.user.as_deref(), t.port);
        e.jump = t.jump.clone();
        e.identity_file = t.identity_file.clone();
        store.add(e).map_err(|e| e.to_string())
    }

    fn open_selected(&mut self, force_new: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        if id == "local" {
            self.open_local(window, cx);
            return;
        }
        let entry = self
            .store
            .as_ref()
            .and_then(|s| s.entries().iter().find(|e| e.id == id).cloned())
            .or_else(|| self.imported.iter().find(|e| e.id == id).cloned());
        if let Some(e) = entry {
            self.open_entry(&e, force_new, window, cx);
        }
    }

    /// The one place the host filter changes: both search fields follow, and the selection stays on a match.
    pub(crate) fn set_filter(&mut self, text: String, cx: &mut Context<Self>) {
        if text == self.filter {
            return;
        }
        self.filter = text;
        for input in [self.side_filter.clone(), self.home_filter.clone()] {
            if input.read(cx).text() != self.filter {
                let f = self.filter.clone();
                input.update(cx, |i, cx| i.set_text(&f, cx));
            }
        }
        if !self.filter.is_empty() && !self.cursor_visible() {
            let first = self.first_match();
            self.set_cursor(first);
        }
        cx.notify();
    }

    /// Keys the search fields don't edit with: walk the results, open one, clear or leave. Everything else goes
    /// to the field itself (typing, selection, paste, IME).
    fn filter_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        if k.modifiers.platform || k.modifiers.control || k.modifiers.alt {
            return;
        }
        match k.key.as_str() {
            "escape" => {
                if self.filter.is_empty() {
                    self.activate(self.active, window, cx);
                } else {
                    self.set_filter(String::new(), cx);
                }
            }
            "enter" => self.open_selected(k.modifiers.shift, window, cx),
            // Down hands the keyboard to the tree (R1 §1.8): Left/Right stay with the caret here.
            "down" => self.enter_tree(window, cx),
            // The search box keeps the keyboard on the Hosts page, so it pages the cards or the list (BUG-080);
            // Home / End stay the caret's.
            "pagedown" | "pageup" => self.page_hosts(k.key == "pagedown"),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Whether the Hosts page shows the list (chosen, or automatic above [`HOME_CARDS_MAX`] hosts) or the cards.
    fn home_list_mode(&self) -> bool {
        let total = self.store.as_ref().map_or(0, |s| s.entries().len()) + self.imported.len();
        self.home_list.unwrap_or(total > HOME_CARDS_MAX)
    }

    /// PageDown / PageUp on the Hosts page: the cards or the list move by a page.
    fn page_hosts(&mut self, down: bool) {
        let handle = if self.home_list_mode() {
            self.home_list_scroll.0.borrow().base_handle.clone()
        } else {
            self.home_scroll.clone()
        };
        let (offset, max, page) = (
            handle.offset(),
            handle.max_offset(),
            handle.bounds().size.height,
        );
        let y = paged_offset(f32::from(offset.y), f32::from(max.y), f32::from(page), down);
        handle.set_offset(gpui::point(offset.x, px(y)));
    }

    fn is_open(&self, id: &str) -> bool {
        self.tabs.iter().any(|t| match t {
            Tab::Terminal(tt) => tt.panes.iter().any(|p| p.session.as_deref() == Some(id)),
            Tab::Rdp(v) => self.rdp_session_is(v, id),
            Tab::Cold(t) => t.has_session(id),
            _ => false,
        })
    }

    /// Where saved session `id` is open, for Open all: a live tab wins over one whose panes of it have ended, which
    /// wins over a tab that waits for Connect. A terminal tab is live while any pane of the session is running or
    /// connecting; once all of them ended (refused, sign-in cancelled or failed, disconnected) Open all connects
    /// them again in that tab (BUG-085: it said "already open" and left the failed tab as it was).
    fn already_open(&self, id: &str, cx: &App) -> crate::cold::AlreadyOpen {
        use crate::cold::AlreadyOpen;
        let (mut ended, mut cold) = (None, None);
        for t in &self.tabs {
            match t {
                Tab::Terminal(tt) => {
                    let mut mine = tt
                        .panes
                        .iter()
                        .filter(|p| p.session.as_deref() == Some(id))
                        .peekable();
                    if mine.peek().is_none() {
                        continue;
                    }
                    if mine.any(|p| !p.view.read(cx).link().is_down()) {
                        return AlreadyOpen::Live;
                    }
                    ended.get_or_insert(tt.uid);
                }
                Tab::Rdp(v) if self.rdp_session_is(v, id) => return AlreadyOpen::Live,
                Tab::Cold(c) if cold.is_none() && c.has_session(id) => cold = Some(c.uid),
                _ => {}
            }
        }
        match (ended, cold) {
            (Some(k), _) => AlreadyOpen::Ended(k),
            (None, Some(k)) => AlreadyOpen::Cold(k),
            (None, None) => AlreadyOpen::No,
        }
    }

    /// Open all: the ended panes of session `id` in tab `key` connect again in place, as their reconnect bar's
    /// Reconnect would (BUG-085). Never a PROD pane: Open all never connects PROD by itself (R1 S3, S7.06); it is
    /// counted and its bar stays.
    fn reconnect_ended(
        &mut self,
        key: u64,
        id: &str,
        cx: &mut Context<Self>,
    ) -> crate::cold::Retried {
        let mut done = crate::cold::Retried::default();
        let Some(Tab::Terminal(tt)) = self.tab_index(key).and_then(|i| self.tabs.get(i)) else {
            return done;
        };
        let views: Vec<Entity<TerminalView>> = tt
            .panes
            .iter()
            .filter(|p| p.session.as_deref() == Some(id))
            .map(|p| p.view.clone())
            .collect();
        let prod = self.session_is_prod(Some(id));
        for view in views {
            if !view.read(cx).link().is_down() {
                continue;
            }
            if prod || view.read(cx).link().prod() {
                done.prod += 1;
                continue;
            }
            let req = view.update(cx, |v, cx| v.begin_reconnect(cx));
            if let Some(req) = req {
                self.reconnect_pane(&view, &req, cx);
                // A reconnect that couldn't start (the saved session is gone or points elsewhere) says why on the
                // pane's bar, as after its own Reconnect.
                if view.read(cx).link().is_down() {
                    done.failed += 1;
                } else {
                    done.started += 1;
                }
            }
        }
        done
    }

    /// "Remember this password" saved `credential` (already in the OS store): the saved session `session` now signs
    /// in with it. One update of the sessions file (an id, never a secret). A failure is a banner, never a retry.
    /// A credential was added, changed or removed outside the Credentials tab: an open one re-reads the index.
    fn credentials_changed(&mut self, cx: &mut Context<Self>) {
        let usage = self.credential_usage();
        for t in &self.tabs {
            if let Tab::Credentials(v) = t {
                v.update(cx, |v, cx| v.reload(usage.clone(), cx));
            }
        }
        cx.notify();
    }

    fn assign_remembered(
        &mut self,
        session: &str,
        credential: &str,
        label: &str,
        cx: &mut Context<Self>,
    ) {
        let result = match self.store.as_mut() {
            Some(store) => assign_credential(store, session, credential),
            None => Err("saved sessions are unavailable".into()),
        };
        match result {
            Ok(()) => {
                self.info = Some(format!(
                    "Password remembered as \u{201c}{label}\u{201d} in the {}.",
                    crate::credentials_view::store_name()
                ));
                // An open Credentials tab shows the new row and its usage count.
                let usage = self.credential_usage();
                for t in &self.tabs {
                    if let Tab::Credentials(v) = t {
                        v.update(cx, |v, cx| v.reload(usage.clone(), cx));
                    }
                }
            }
            Err(e) => {
                self.banner = Some(format!(
                    "The password was saved as \u{201c}{label}\u{201d}, but the session couldn't be updated: {e}. Pick the credential in the session editor."
                ));
            }
        }
        cx.notify();
    }

    /// Saved SSH sessions that may be one of the hops of a `jump` chain (their own credentials sign in to those jump
    /// hosts; `ssh_tab` matches host, port and user exactly). Empty without a jump chain, so 10k sessions cost nothing
    /// on a direct connection. No secret is in them.
    fn jump_sessions(&self, jump: Option<&str>) -> Vec<Entry> {
        let Some(jump) = jump.map(str::to_ascii_lowercase) else {
            return Vec::new();
        };
        self.store
            .as_ref()
            .map(|s| {
                s.entries()
                    .iter()
                    .filter(|e| {
                        e.kind == Kind::Ssh
                            && !e.host.trim().is_empty()
                            && jump.contains(&e.host.trim().to_ascii_lowercase())
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn entry_by_id(&self, id: &str) -> Option<&Entry> {
        self.store
            .as_ref()
            .and_then(|s| s.entries().iter().find(|e| e.id == id))
            .or_else(|| self.imported.iter().find(|e| e.id == id))
            .or_else(|| self.detached.iter().find(|e| e.id == id))
    }

    /// The environment of a saved session id (none for local panes and unsaved tabs).
    fn session_env(&self, session: Option<&str>) -> Option<String> {
        session
            .and_then(|id| self.entry_by_id(id))
            .and_then(|e| e.environment.clone())
    }

    /// The tab's environment: the most severe one across all its panes, so a split with an unfocused PROD pane still
    /// carries PROD in the tab bar (PREMIUM_R3 T2). The status bar keeps the focused pane's (where keys go).
    fn tab_env(&self, tab: &Tab, cx: &App) -> Option<String> {
        match tab {
            Tab::Terminal(t) => most_severe_env(
                t.panes
                    .iter()
                    .map(|p| self.session_env(p.session.as_deref())),
            ),
            Tab::Commander(v) => v.read(cx).environment(),
            Tab::Rdp(v) => v.read(cx).environment(),
            Tab::Cold(t) => self.cold_env(t),
            _ => None,
        }
    }

    /// A pane's stable title (design review R3 T6): local = the last component of its OSC 7 directory, else the shell;
    /// remote = the saved session's name, else what it was opened with (`user@host`). Never the remote-set title,
    /// which changes with every prompt.
    fn pane_title(&self, p: &Pane, cx: &App) -> String {
        let v = p.view.read(cx);
        if let Identity::Local { shell } = v.identity() {
            return match v.cwd() {
                Some(d) if !d.path.is_empty() => {
                    let home =
                        crate::platform::home_dir().map(|h| h.to_string_lossy().into_owned());
                    dir_label(&d.path, home.as_deref())
                }
                _ => shell.clone(),
            };
        }
        p.session
            .as_deref()
            .and_then(|id| self.entry_by_id(id))
            .map(|e| e.name.clone())
            .unwrap_or_else(|| v.identity().default_title())
    }

    /// The tab's title: a split shows its first pane's, so the title doesn't follow focus around the tab.
    fn tab_title(&self, tab: &Tab, cx: &App) -> String {
        match tab {
            Tab::Terminal(t) => self.pane_title(&t.panes[0], cx),
            Tab::Cold(t) => self.cold_title(t),
            // Two RDP tabs on one host at different ports: each title names its port.
            Tab::Rdp(v) => {
                let me = v.read(cx);
                let others = self.tabs.iter().filter_map(|t| match t {
                    Tab::Rdp(o) if o.entity_id() != v.entity_id() => Some(o.read(cx).endpoint()),
                    _ => None,
                });
                crate::rdp_view::tab_title(&me.title(), me.endpoint(), others)
            }
            _ => tab.tool_title(cx),
        }
    }

    /// What a tab is connected to, for the palette's search (every pane of a split).
    fn tab_host(&self, tab: &Tab, cx: &App) -> String {
        // A renamed tab is still found by its real name (TAB_MENU_R1 M7).
        let real = self
            .tab_names
            .contains_key(&tab.key())
            .then(|| self.tab_title(tab, cx));
        let host = self.tab_host_only(tab, cx);
        match real {
            Some(r) => format!("{r} {host}"),
            None => host,
        }
    }

    fn tab_host_only(&self, tab: &Tab, cx: &App) -> String {
        match tab {
            Tab::Terminal(t) => t
                .panes
                .iter()
                .map(|p| match p.view.read(cx).identity() {
                    Identity::Ssh(target) => target.label(),
                    other => other.default_title(),
                })
                .collect::<Vec<_>>()
                .join(" "),
            Tab::Cold(t) => self.cold_hosts(t),
            _ => String::new(),
        }
    }

    /// A split tab's tooltip: every pane with its environment, the focused one marked.
    fn tab_tooltip(&self, t: &TermTab, cx: &App) -> String {
        t.panes
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let env = self
                    .session_env(p.session.as_deref())
                    .map(|e| format!(" · {}", e.to_uppercase()))
                    .unwrap_or_default();
                let what = p.view.read(cx).identity().default_title();
                let focus = if i == t.focused {
                    "  （当前焦点）"
                } else {
                    ""
                };
                format!("{}. {} — {what}{env}{focus}", i + 1, self.pane_title(p, cx))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Open tabs for the palette: all but the current one and Hosts, with their recency.
    fn palette_tabs(&self, cx: &App) -> Vec<crate::palette::TabRow> {
        self.tabs
            .iter()
            .enumerate()
            .filter(|(i, t)| *i != self.active && !matches!(t, Tab::Home))
            .map(|(i, t)| crate::palette::TabRow {
                index: i,
                title: self.tab_label(t, cx),
                host: self.tab_host(t, cx),
                env: self.tab_env(t, cx),
                recency: self
                    .tab_mru
                    .iter()
                    .position(|k| *k == t.key())
                    .unwrap_or(usize::MAX),
            })
            .collect()
    }

    fn sidebar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let filter_focused = self.filter_focus.is_focused(window);
        let total = self.store.as_ref().map_or(0, |s| s.entries().len()) + self.imported.len();
        let list = self.tree_list(cx);
        let has_filter = !self.filter.is_empty();
        div()
            .w(px(sidebar_w(window)))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .bg(c(color::SURFACE))
            .border_r_1()
            .border_color(c(color::SEPARATOR))
            .text_size(px(size::UI_TEXT))
            .child(
                // Title row: same plane and height as the tab bar so the traffic lights sit on one strip.
                div()
                    .h(px(size::TAB_BAR))
                    .flex_none()
                    .pl(px(self.top_inset().max(14.0)))
                    .pr_2()
                    .flex()
                    .items_center()
                    .justify_between()
                    .bg(c(color::APP))
                    .border_b_1()
                    .border_color(c(color::SEPARATOR))
                    .bg(c(color::SURFACE))
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(size::UI_TEXT))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(color::TEXT))
                                    .child("会话"),
                            )
                            .child(
                                div()
                                    .text_size(px(size::UI_SECONDARY))
                                    .text_color(c(color::TEXT_TERTIARY))
                                    .child(total.to_string()),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .when(self.tree.locked, |d| {
                                d.child(
                                    div()
                                        .id("sidebar-locked")
                                        .size(px(24.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(px(size::R_SM))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(c(color::HOVER)))
                                        .tooltip(crate::files_panel::tip(
                                            "会话树已锁定，点击解锁",
                                            &[],
                                        ))
                                        .on_click(
                                            cx.listener(|ws, _, _, cx| ws.toggle_tree_lock(cx)),
                                        )
                                        .child(icon("lock", 14.0, color::TEXT_SECONDARY)),
                                )
                            })
                            .child(
                                div()
                                    .id("sidebar-new-folder")
                                    .size(px(24.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(size::R_SM))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(c(color::HOVER)))
                                    .tooltip(crate::files_panel::tip(
                                        "新建文件夹",
                                        if crate::platform::IS_MAC {
                                            &["⌘", "⇧", "N"]
                                        } else {
                                            &["Ctrl", "Shift", "N"]
                                        },
                                    ))
                                    .on_click(cx.listener(|ws, _, window, cx| {
                                        ws.start_new_folder(None, window, cx)
                                    }))
                                    .child(icon("folder-plus", 16.0, color::TEXT_SECONDARY)),
                            )
                            .child(
                                div()
                                    .id("sidebar-new")
                                    .size(px(24.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(size::R_SM))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(c(color::HOVER)))
                                    .on_click(cx.listener(|ws, _, window, cx| {
                                        ws.open_editor(None, Vec::new(), window, cx)
                                    }))
                                    .child(icon("plus", 16.0, color::TEXT_SECONDARY)),
                            ),
                    ),
            )
            .child(
                div().px_3().pt_3().flex_none().child(
                    div()
                        .id("session-filter")
                        .on_key_down(cx.listener(Self::filter_key))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|ws, _: &MouseDownEvent, window, cx| {
                                window.focus(&ws.filter_focus, cx);
                                cx.notify();
                            }),
                        )
                        .h(px(ROW_H))
                        .pl(px(8.0))
                        .pr(px(4.0))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .rounded(px(size::R_SM))
                        .bg(c(color::APP))
                        .border_1()
                        .border_color(c(if filter_focused {
                            color::ACCENT
                        } else {
                            color::SEPARATOR_STRONG
                        }))
                        .child(icon("search", 16.0, color::TEXT_TERTIARY))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .child(self.side_filter.clone()),
                        )
                        .when(has_filter, |d| {
                            d.child(
                                div()
                                    .id("filter-clear")
                                    .size(px(20.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(size::R_SM))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(c(color::HOVER)))
                                    .on_click(cx.listener(|ws, _, _, cx| {
                                        ws.set_filter(String::new(), cx);
                                    }))
                                    .child(icon("close", 12.0, color::TEXT_TERTIARY)),
                            )
                        }),
                ),
            )
            .child(list)
    }

    fn tab_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        // DES-007 §5.3: inset pills, 4 px apart, no accent line. R3 T5: a 1 × 14 divider in the gap between two
        // inactive, unhovered tabs, so fixed-width inactive tabs still read as separate targets.
        let dark = theme::theme() == theme::Theme::Dark;
        let n_tabs = self.tabs.len();
        // Refilled by the drawn pills' prepaint: a tab that moved into the overflow list has no position.
        self.tab_bounds.borrow_mut().clear();
        let mut bar = div()
            .h(px(size::TAB_BAR))
            .flex_none()
            .flex()
            .items_center()
            .px(px(4.0))
            .bg(c(color::APP))
            .border_b_1()
            .border_color(c(color::SEPARATOR))
            .when(!self.sidebar_open, |d| d.pl(px(self.top_inset().max(4.0))));
        // APP_REVIEW_R1 #6: when the tabs don't fit at their minimum width, draw the ones that do (always the active
        // tab and Hosts) and a trailing "N open" button that lists them all.
        let order: Vec<usize> = {
            use crate::tab_overflow as ov;
            let side = if self.sidebar_open {
                sidebar_w(window)
            } else {
                0.0
            };
            let avail = f32::from(window.viewport_size().width) - side;
            let lead = if self.sidebar_open {
                4.0
            } else {
                self.top_inset().max(4.0)
            };
            let home = self.tabs.iter().position(|t| matches!(t, Tab::Home));
            let fixed = lead
                + home.map_or(0.0, |_| ov::HOME_W + ov::TAB_GAP)
                + ov::NEW_TAB_W
                + self.tab_bar_tail_w(window);
            ov::plan(n_tabs, home, self.active, avail, fixed)
                .unwrap_or_else(|| (0..n_tabs).collect())
        };
        let open_tabs = self.tabs.iter().filter(|t| !matches!(t, Tab::Home)).count();
        let shown_tabs = order
            .iter()
            .filter(|i| !matches!(self.tabs.get(**i), Some(Tab::Home)))
            .count();
        let overflow = shown_tabs < open_tabs;
        for (k, &i) in order.iter().enumerate() {
            let Some(tab) = self.tabs.get(i) else {
                continue;
            };
            let next = order.get(k + 1).copied();
            let active = i == self.active;
            let exited =
                matches!(tab, Tab::Terminal(t) if t.panes.iter().all(|p| p.view.read(cx).exited()));
            let home = matches!(tab, Tab::Home);
            // A sign-in card waits in this tab: badge it; the card never takes focus from the active tab.
            let waiting = matches!(tab, Tab::Terminal(t) if t.panes.iter().any(|p| p.view.read(cx).needs_attention(cx)));
            let group: gpui::SharedString = format!("tab-{i}").into();
            let env = self.tab_env(tab, cx);
            let prod = env_style(env.as_deref()).is_some_and(|(col, _)| col == color::PROD);
            let key = tab.key();
            let custom = self.tab_names.get(&key).cloned();
            let cold = matches!(tab, Tab::Cold(_));
            let (panes, tooltip) = match tab {
                // A cold tab says it isn't connected in words and glyph, not only in colour (R1 Q9).
                Tab::Cold(t) => (t.saved.panes.len(), Some(self.cold_tooltip(t))),
                Tab::Terminal(t) if t.panes.len() > 1 => {
                    (t.panes.len(), Some(self.tab_tooltip(t, cx)))
                }
                // A renamed tab's tooltip keeps the real name (TAB_MENU_R1 M7).
                Tab::Terminal(t) if custom.is_some() => (1, Some(self.tab_tooltip(t, cx))),
                _ if custom.is_some() => (1, Some(self.tab_title(tab, cx))),
                _ => (1, None),
            };
            // The menu is about this tab (it may not be the active one): show it (TAB_MENU_R1 M8).
            // (The strip menu is about no tab, so nothing is marked for it.)
            let targeted = matches!(self.menu.as_ref().map(|m| &m.target), Some(MenuTarget::Tab(k)) if *k == key);
            let renaming = self
                .renaming
                .as_ref()
                .filter(|r| r.key == key)
                .map(|r| r.input.clone());
            let bounds = self.tab_bounds.clone();
            let is_renaming = renaming.is_some();
            let custom_title_for_drag = custom.clone().unwrap_or_else(|| self.tab_title(tab, cx));
            let mut t = focusable(div().id(("tab", i)))
                .group(group.clone())
                .relative()
                .h(px(28.0))
                .flex()
                .items_center()
                .rounded(px(size::R_MD))
                .overflow_hidden()
                .cursor_pointer()
                .text_size(px(size::UI_TEXT))
                .text_color(c(if active {
                    color::TEXT
                } else {
                    color::TEXT_SECONDARY
                }))
                .when(active, |d| {
                    d.bg(c(color::RAISED))
                        .border_1()
                        .border_color(c(color::BORDER))
                        // R3 T5: the shadow is invisible on dark planes; Light keeps it.
                        .when(!dark, |d| d.shadow(theme::elevation(1)))
                })
                .when(!active, |d| {
                    d.hover(|s| s.bg(c(color::HOVER)).text_color(c(color::TEXT)))
                })
                .when(targeted, |d| {
                    d.bg(c(color::HOVER))
                        .text_color(c(color::TEXT))
                        .shadow(theme::focus_ring())
                })
                // Where the pill is, for a menu opened from the keyboard (drawn tabs only).
                .child(
                    gpui::canvas(
                        move |b, _, _| {
                            bounds.borrow_mut().insert(key, b);
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .size_full(),
                )
                .on_click(cx.listener(move |ws, _, window, cx| ws.activate(i, window, cx)))
                // Right-click: the tab's menu, without activating the tab (TAB_MENU_R1); on Hosts, the strip's.
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |ws, ev: &MouseDownEvent, window, cx| {
                        let target = if home {
                            MenuTarget::Strip
                        } else {
                            MenuTarget::Tab(key)
                        };
                        ws.open_tab_menu(target, ev.position, false, window, cx);
                        cx.stop_propagation();
                    }),
                )
                // Shift+F10 (bound to "actions") and the Menu key on a focused tab open the same menu (UI_SPEC §6).
                .on_action(cx.listener(move |ws, _: &SessionActions, window, cx| {
                    ws.open_tab_menu_by_key(key, window, cx);
                }))
                .on_key_down(cx.listener(move |ws, ev: &KeyDownEvent, window, cx| {
                    let k = &ev.keystroke;
                    if k.modifiers.modified() {
                        return;
                    }
                    match k.key.as_str() {
                        "menu" | "contextmenu" | "apps" => ws.open_tab_menu_by_key(key, window, cx),
                        "f2" if !home => ws.start_tab_rename(key, window, cx),
                        _ => return,
                    }
                    cx.stop_propagation();
                }))
                // Drag along the strip to reorder (owner request 2026-12-01). The marker is an accent edge on the side the
                // tab will land; a drop outside the strip does nothing. Hosts neither moves nor takes a drop.
                .when(!home && !is_renaming, |d| {
                    let title: gpui::SharedString = custom_title_for_drag.clone().into();
                    d.on_drag(
                        tab_menu_view::DraggedTab {
                            key,
                            from: i,
                            title,
                        },
                        |v, _, _, cx| cx.new(|_| tab_menu_view::TabChip(v.title.clone())),
                    )
                })
                .when(!home, |d| {
                    d.drag_over::<tab_menu_view::DraggedTab>(move |style, dragged, _, _| {
                        if dragged.key == key {
                            style
                        } else if dragged.from < i {
                            style.border_r_2().border_color(c(color::ACCENT))
                        } else {
                            style.border_l_2().border_color(c(color::ACCENT))
                        }
                    })
                    .on_drop(cx.listener(
                        move |ws, d: &tab_menu_view::DraggedTab, _, cx| {
                            ws.drop_tab(d, i, cx);
                        },
                    ))
                })
                .when(!home, |d| {
                    // Middle-click closes, through the same close guard as every close.
                    d.on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |ws, _, window, cx| {
                            if let Some(i) = ws.tab_index(key) {
                                ws.request_close(vec![i], window, cx);
                            }
                            cx.stop_propagation();
                        }),
                    )
                });
            if home {
                // Pinned Hosts tab: icon only, never closes (DES-004 §3.2).
                t = t.w(px(32.0)).flex_none().justify_center().child(icon(
                    "home",
                    16.0,
                    if active {
                        color::TEXT
                    } else {
                        color::TEXT_TERTIARY
                    },
                ));
            } else {
                let close = div()
                    .id(("tab-close", i))
                    .size(px(18.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_none()
                    .rounded(px(size::R_SM))
                    .hover(|s| s.bg(c(color::HOVER)))
                    .when(!active, |d| {
                        d.invisible().group_hover(group.clone(), |s| s.visible())
                    })
                    .on_click(cx.listener(move |ws, _, window, cx| {
                        cx.stop_propagation();
                        ws.request_close(vec![i], window, cx);
                    }))
                    .child(icon("close", 12.0, color::TEXT_TERTIARY));
                t = t
                    .w(px(180.0))
                    .min_w(px(96.0))
                    .flex_shrink(1.0)
                    .when(is_renaming, |d| d.min_w(px(180.0)).flex_none())
                    .pl(px(12.0))
                    .pr(px(6.0))
                    .gap(px(6.0))
                    .children(band(env.as_deref(), true).map(|b| {
                        div()
                            .absolute()
                            .left(px(4.0))
                            .top(px(6.0))
                            .bottom(px(6.0))
                            .rounded(px(2.0))
                            .overflow_hidden()
                            .child(b)
                    }))
                    .child(icon(
                        tab.icon(cx),
                        16.0,
                        if active {
                            color::TEXT_SECONDARY
                        } else {
                            color::TEXT_TERTIARY
                        },
                    ))
                    .child(match renaming {
                        // Inline rename: the field fills the title's place; Enter commits, Esc cancels.
                        Some(input) => div()
                            .flex_1()
                            .min_w(px(120.0))
                            .h(px(22.0))
                            .px_1()
                            .rounded(px(size::R_SM))
                            .border_1()
                            .border_color(c(color::ACCENT))
                            .bg(c(crate::text_input::field_fill(theme::theme())))
                            .on_key_down(cx.listener(|ws, ev: &KeyDownEvent, window, cx| {
                                match ev.keystroke.key.as_str() {
                                    "enter" => ws.end_tab_rename(true, true, window, cx),
                                    "escape" => ws.end_tab_rename(false, true, window, cx),
                                    _ => return,
                                }
                                cx.stop_propagation();
                            }))
                            .child(input)
                            .into_any_element(),
                        None => div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .when(active, |d| d.font_weight(FontWeight::MEDIUM))
                            .when(exited, |d| d.text_color(c(color::TEXT_TERTIARY)))
                            .child(custom.unwrap_or_else(|| self.tab_title(tab, cx)))
                            .into_any_element(),
                    })
                    // R3 T6: the pane count is a quiet chip, not "+1" in the title (that read as unread count).
                    .when(panes > 1, |d| d.child(count_chip(panes)))
                    .when(prod, |d| d.child(plate("PROD".into(), color::PROD, false)))
                    .when(exited, |d| {
                        d.child(icon("disconnected", 14.0, color::TEXT_TERTIARY))
                    })
                    .when(cold, |d| d.child(icon("plug", 12.0, color::TEXT_SECONDARY)))
                    .when(waiting, |d| d.child(icon("key", 12.0, color::WARN)))
                    .child(close)
                    .when_some(tooltip, |d, text| {
                        d.tooltip(crate::files_panel::tip(text, &[]))
                    });
            }
            bar = bar.child(t);
            // The 4 px gap after this tab; between two tabs it carries the divider, which hides while either tab is
            // active or hovered (each level of the slot hides on one neighbour's hover).
            let next_active = next == Some(self.active);
            let divider = next.is_some() && !active && !next_active;
            bar = bar.child(
                div()
                    .w(px(4.0))
                    .h(px(14.0))
                    .flex_none()
                    .flex()
                    .justify_center()
                    .when(divider, |d| {
                        d.group_hover(group.clone(), |s| s.opacity(0.0)).child(
                            div()
                                .w(px(1.0))
                                .h_full()
                                .bg(c(color::SEPARATOR))
                                .group_hover(format!("tab-{}", next.unwrap_or(i + 1)), |s| {
                                    s.opacity(0.0)
                                }),
                        )
                    }),
            );
        }
        if overflow {
            let listing = self.palette.as_ref().is_some_and(|p| p.tabs_only);
            bar = bar.child(
                focusable(div().id("tab-overflow"))
                    .flex_none()
                    .h(px(28.0))
                    .px(px(8.0))
                    .mr(px(4.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .rounded(px(size::R_MD))
                    .cursor_pointer()
                    .text_size(px(size::UI_SECONDARY))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(c(color::TEXT_SECONDARY))
                    .when(listing, |d| d.bg(c(color::SELECTED)))
                    .when(!listing, |d| {
                        d.hover(|s| s.bg(c(color::HOVER)).text_color(c(color::TEXT)))
                    })
                    .tooltip(crate::files_panel::tip(
                        crate::tab_overflow::tooltip(open_tabs, shown_tabs),
                        &[],
                    ))
                    .on_click(cx.listener(|ws, _, window, cx| ws.open_tab_list(window, cx)))
                    .child(crate::tab_overflow::label(open_tabs))
                    .child(icon("chevron-down", 12.0, color::TEXT_TERTIARY)),
            );
        }
        bar.child(
            div()
                .id("new-tab")
                .flex_none()
                .size(px(28.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(size::R_MD))
                .cursor_pointer()
                .hover(|s| s.bg(c(color::HOVER)))
                .on_click(cx.listener(|ws, _, window, cx| ws.open_local(window, cx)))
                // It opens a new local shell, not a copy of the current tab or a host picker: say so.
                .tooltip(crate::files_panel::tip(
                    "新建本地终端",
                    crate::platform::keys(&["⌘", "T"], &["Ctrl", "Shift", "T"]),
                ))
                .child(icon("plus", 16.0, color::TEXT_SECONDARY)),
        )
        .child(self.tab_bar_tail(window, cx))
    }

    fn status_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        // DES-002 §5.2: right side, leftmost of the application segments; nothing when there is no update.
        let update = self.updates_indicator(cx);
        let mut left = div()
            .flex()
            .items_center()
            .gap_2()
            .when(self.demo, |d| {
                d.child(
                    div()
                        .id("demo-plate")
                        .tooltip(crate::files_panel::tip(
                            "演示模式：使用文档专用网络中的虚构主机，未加载您保存的会话。",
                            &[],
                        ))
                        .child(plate("DEMO".into(), color::LOCAL, false)),
                )
            })
            // APP-101: portable mode is always visible; hover says where the data is. Never takes focus.
            .when(myxterm_paths::is_portable(), |d| {
                let read_only = myxterm_paths::layout().read_only().is_some();
                d.child(
                    div()
                        .id("portable-plate")
                        .tooltip(crate::files_panel::tip(
                            crate::about::portable_tooltip(),
                            &[],
                        ))
                        .child(plate(
                            if read_only {
                                "便携模式 · 只读"
                            } else {
                                "PORTABLE"
                            }
                            .into(),
                            if read_only { color::WARN } else { color::LOCAL },
                            false,
                        )),
                )
            });
        match self.tabs.get(self.active) {
            Some(Tab::Terminal(t)) => {
                let v = t.pane().view.read(cx);
                let (cols, rows) = v.grid_size();
                let focused_env = self.session_env(t.pane().session.as_deref());
                match v.identity() {
                    Identity::Local { shell } => {
                        // ENV_COLOUR_R1 §5.2: no LOCAL plate here; the identity strip already says it.
                        left = left.child(mono_fact(shell.clone()));
                    }
                    Identity::Ssh(t) => {
                        if let Some(env) = focused_env.clone() {
                            left = left.child(env_plate(&env, true));
                        }
                        left = left.child(mono_fact(t.label())).child("SSH");
                    }
                    Identity::Serial { port, settings, .. } => {
                        if let Some(env) = focused_env.clone() {
                            left = left.child(env_plate(&env, true));
                        }
                        left = left
                            .child(mono_fact(port.clone()))
                            .child(mono_fact(settings.clone()))
                            .child("SERIAL");
                    }
                    Identity::Telnet { host, port } => {
                        if let Some(env) = focused_env.clone() {
                            left = left.child(env_plate(&env, true));
                        }
                        left = left
                            .child(mono_fact(format!("{host}:{port}")))
                            .child(div().text_color(c(color::WARN)).child("TELNET · 未加密"));
                    }
                    Identity::Mosh { label, .. } => {
                        if let Some(env) = focused_env.clone() {
                            left = left.child(env_plate(&env, true));
                        }
                        left = left.child(mono_fact(label.clone())).child("MOSH");
                    }
                }
                left = left
                    .child(
                        div()
                            .font_family(theme::MONO_FONT)
                            .child(format!("{cols}×{rows}")),
                    )
                    .child("UTF-8");
            }
            // DES-007 R2 D17: tool pages don't repeat the tab's name down here.
            Some(
                Tab::About(_)
                | Tab::Credentials(_)
                | Tab::Tunnels(_)
                | Tab::NetTools(_)
                | Tab::Keys(_)
                | Tab::RunOn(_)
                | Tab::Settings
                | Tab::Updates
                | Tab::Workspaces
                | Tab::Commander(_)
                | Tab::Rdp(_),
            ) => {}
            Some(Tab::Cold(t)) => {
                if let Some(env) = self.cold_env(t) {
                    left = left.child(env_plate(&env, true));
                }
                // A tab Open all queued says so, not "Not connected" (B15: QA read a queued tab as stuck).
                let state = match self.wsp.queue.position(t.uid) {
                    Some((n, of)) => format!("排队中：{n} / {of}"),
                    None => "尚未连接".into(),
                };
                left = left.child(mono_fact(self.cold_hosts(t))).child(state);
            }
            Some(Tab::Home) => {
                // DES-007 R2 S1: the selected host's identity, drawn like an identity strip.
                match self
                    .selected
                    .as_deref()
                    .filter(|id| *id != "local")
                    .and_then(|id| self.entry_by_id(id))
                {
                    Some(e) => {
                        if let Some(env) = &e.environment {
                            left = left.child(env_plate(env, true));
                        }
                        left = left
                            .child(div().text_color(c(color::TEXT)).child(e.name.clone()))
                            .child(hop_chain(&e.label(), e.jump.as_deref()));
                    }
                    None => {
                        let total = self.store.as_ref().map_or(0, |s| s.entries().len())
                            + self.imported.len();
                        left = left.child(format!("{total} 个会话"));
                    }
                }
            }
            None => {}
        }
        div()
            .h(px(size::STATUS_BAR))
            .flex_none()
            .px_2()
            .flex()
            .items_center()
            .justify_between()
            .bg(c(color::APP))
            .border_t_1()
            .border_color(c(color::SEPARATOR))
            .text_size(px(size::UI_SECONDARY))
            .text_color(c(color::TEXT_TERTIARY))
            .gap_3()
            .child(left)
            .child(div().flex_1())
            .children(update)
            .when(self.main_width(window, cx) >= 760.0, |d| {
                // A selected host on Hosts: the keys for it, with "Connect to PROD" said out loud (R2 S1).
                let sel = matches!(self.tabs.get(self.active), Some(Tab::Home))
                    .then(|| {
                        self.selected
                            .as_deref()
                            .filter(|id| *id != "local")
                            .and_then(|id| self.entry_by_id(id))
                    })
                    .flatten();
                if let Some(e) = sel {
                    let prod = env_style(e.environment.as_deref())
                        .is_some_and(|(col, _)| col == color::PROD);
                    return d.child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap_4()
                            .child(if prod {
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.0))
                                    .child(keycap("↩"))
                                    .child(
                                        div()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(c(color::PROD_TEXT))
                                            .child("连接生产环境"),
                                    )
                            } else {
                                hint(&["↩"], "连接")
                            })
                            .child(hint(&["⇧", "↩"], "新建标签页"))
                            .child(hint(
                                crate::platform::keys(&["⌘", "E"], &["Ctrl", "⇧", "E"]),
                                "编辑",
                            )),
                    );
                }
                d.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_4()
                        .child(hint(
                            crate::platform::keys(&["⌘", "B"], &["Ctrl", "⇧", "B"]),
                            "会话",
                        ))
                        .child(hint(
                            crate::platform::keys(&["⌘", "⇧", "L"], &["Ctrl", "⇧", "L"]),
                            // SFTP came up after this tab opened without the Files column: said here, in a row
                            // that never changes size; the dock itself waits for the user (BUG-075).
                            if self.files_ready(cx) {
                                "文件面板已就绪"
                            } else {
                                "文件"
                            },
                        )),
                )
            })
    }

    /// Width of the main column (window minus the sidebar and the Files dock).
    fn main_width(&self, window: &Window, cx: &App) -> f32 {
        let vw = f32::from(window.viewport_size().width);
        let side = if self.sidebar_open {
            sidebar_w(window)
        } else {
            0.0
        };
        vw - side - crate::files_auto::dock_width(vw, self.dock_visible(cx))
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        static TRACED: std::sync::Once = std::sync::Once::new();
        TRACED.call_once(|| {
            if std::env::var_os("MYXTERM_TRACE_STARTUP").is_some()
                && let Some(t0) = crate::STARTED.get()
            {
                eprintln!("startup: first render in {:?}", t0.elapsed());
            }
        });
        // A divider drag that ended where no handler saw the mouse up (or whose tab went away) still settles.
        if self.split_drag.is_some() && !cx.has_active_drag() {
            self.settle_split_drag(cx);
        }
        if let Some(text) = self.info.take() {
            self.push_toast(text, cx);
        }
        self.updates_after_first_frame(cx);
        // The bulk-connect queue is driven by pane events and has no ticking timer (BUG-076). A place freed any
        // other way, with tabs still waiting and nothing armed, is picked up after this frame.
        if self.queue_stalled() {
            cx.defer_in(window, |ws, window, cx| ws.queue_run(window, cx));
        }
        if std::mem::take(&mut self.upd_sheet_focus) && self.upd_sheet.is_some() {
            window.focus(&self.close_focus, cx);
        }
        if std::mem::take(&mut self.close_refocus)
            && self.pending_close.is_none()
            && self.upd_sheet.is_none()
            && self.close_focus.is_focused(window)
        {
            self.refocus_active(window, cx);
        }
        self.refresh_tree();
        // Whatever changed the sessions or the labels, nothing is drawn with a pane guarding by an older state.
        self.sync_safety(cx);
        if self.tree.drag.is_some() && !cx.has_active_drag() {
            self.tree.drag = None; // dropped outside the tree
        }
        let content: Option<gpui::AnyElement> = match self.tabs.get(self.active) {
            Some(Tab::Home) => Some(self.home(window, cx).into_any_element()),
            Some(Tab::Settings) => Some(self.settings_page(cx)),
            Some(Tab::Updates) => Some(self.updates_page(cx)),
            Some(Tab::Terminal(t)) => Some(self.panes_view(t, cx)),
            Some(Tab::Cold(t)) => Some(self.cold_card(t, window, cx)),
            Some(Tab::Workspaces) => Some(self.workspaces_page(window, cx)),
            Some(t) => t.view().map(|v| v.into_any_element()),
            None => None,
        };
        let bar = self
            .bar_pinned
            .then(|| self.command_bar(false, window, cx).into_any_element());
        let peek = (!self.bar_pinned && self.bar_peek)
            .then(|| self.command_bar(true, window, cx).into_any_element());
        let edges = self.csd_resize_edges(window);
        div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(c(color::TERMINAL))
            .font_family(theme::UI_FONT)
            // DES-007 R2 #1: the base size for everything that doesn't set one (GPUI's default is ~16 px).
            .text_size(px(size::UI_TEXT))
            // Inherited by every text below: no ligatures anywhere (hosts, ports and commands are facts).
            .font_features(theme::no_ligatures())
            .track_focus(&self.focus)
            .key_context("Workspace")
            // Escape cancels a tree drag wherever focus is; nothing changes (R1 §2.2).
            .capture_key_down(cx.listener(|ws, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" && ws.cancel_tree_drag(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_action(cx.listener(|ws, _: &NewTab, window, cx| ws.open_local(window, cx)))
            .on_action(cx.listener(|ws, _: &CloseTab, window, cx| {
                // Split tab: close the focused pane; otherwise the tab.
                match ws.tabs.get(ws.active) {
                    Some(Tab::Terminal(t)) => {
                        let view = t.pane().view.clone();
                        ws.request_close_pane(view, window, cx)
                    }
                    _ => ws.request_close(vec![ws.active], window, cx),
                }
            }))
            .on_action(
                cx.listener(|ws, _: &SplitRight, window, cx| ws.split(Layout::Columns, window, cx)),
            )
            .on_action(
                cx.listener(|ws, _: &SplitDown, window, cx| ws.split(Layout::Rows, window, cx)),
            )
            .on_action(cx.listener(|ws, _: &NextPane, window, cx| ws.focus_pane(1, window, cx)))
            .on_action(cx.listener(|ws, _: &PrevPane, window, cx| ws.focus_pane(-1, window, cx)))
            .on_action(cx.listener(|ws, _: &CycleLayout, _, cx| ws.cycle_layout(cx)))
            .on_action(cx.listener(|ws, _: &ResizePaneLeft, _, cx| {
                ws.nudge_split(crate::splits::Dir::Left, cx)
            }))
            .on_action(cx.listener(|ws, _: &ResizePaneRight, _, cx| {
                ws.nudge_split(crate::splits::Dir::Right, cx)
            }))
            .on_action(
                cx.listener(|ws, _: &ResizePaneUp, _, cx| {
                    ws.nudge_split(crate::splits::Dir::Up, cx)
                }),
            )
            .on_action(cx.listener(|ws, _: &ResizePaneDown, _, cx| {
                ws.nudge_split(crate::splits::Dir::Down, cx)
            }))
            .on_action(cx.listener(|ws, _: &EqualPaneSizes, _, cx| ws.equal_splits(cx)))
            .on_action(cx.listener(|ws, _: &ToggleMultiInput, _, cx| ws.toggle_broadcast(cx)))
            .on_action(cx.listener(|ws, _: &ToggleLogging, _, cx| ws.toggle_logging(cx)))
            .on_action(cx.listener(|ws, _: &SaveOutput, _, cx| {
                ws.save_output(myxterm_terminal::export::Scope::Scrollback, false, cx)
            }))
            .on_action(cx.listener(|ws, _: &SaveOutputHtml, _, cx| {
                ws.save_output(myxterm_terminal::export::Scope::Scrollback, true, cx)
            }))
            .on_action(cx.listener(|ws, _: &SaveScreen, _, cx| {
                ws.save_output(myxterm_terminal::export::Scope::Screen, false, cx)
            }))
            .on_action(cx.listener(|ws, _: &ReconnectDropped, _, cx| ws.reconnect_dropped(cx)))
            .on_action(
                cx.listener(|ws, _: &OpenCredentials, window, cx| ws.open_credentials(window, cx)),
            )
            .on_action(cx.listener(|ws, _: &OpenPalette, window, cx| ws.open_palette(window, cx)))
            .on_action(cx.listener(|ws, _: &ShowOpenTabs, window, cx| ws.open_tab_list(window, cx)))
            .on_action(
                cx.listener(|ws, _: &MoveTabLeft, _, cx| ws.move_tab_step(ws.active, true, cx)),
            )
            .on_action(
                cx.listener(|ws, _: &MoveTabRight, _, cx| ws.move_tab_step(ws.active, false, cx)),
            )
            .on_action(cx.listener(|ws, _: &RenameTab, window, cx| {
                if let Some(key) = ws.tabs.get(ws.active).map(Tab::key) {
                    ws.start_tab_rename(key, window, cx);
                }
            }))
            .on_action(cx.listener(|ws, _: &TabActions, window, cx| {
                if let Some(key) = ws.tabs.get(ws.active).map(Tab::key) {
                    ws.open_tab_menu_by_key(key, window, cx);
                }
            }))
            .on_action(cx.listener(|ws, _: &FocusNextControl, window, cx| {
                ws.tab_nav = true;
                window.focus_next(cx)
            }))
            .on_action(cx.listener(|ws, _: &ThemeSystem, window, cx| {
                ws.set_theme_choice(crate::app_settings::ThemeChoice::System, window, cx)
            }))
            .on_action(cx.listener(|ws, _: &ThemeDark, window, cx| {
                ws.set_theme_choice(crate::app_settings::ThemeChoice::Dark, window, cx)
            }))
            .on_action(cx.listener(|ws, _: &ThemeLight, window, cx| {
                ws.set_theme_choice(crate::app_settings::ThemeChoice::Light, window, cx)
            }))
            .on_action(cx.listener(|ws, _: &ThemeHighContrast, window, cx| {
                ws.set_theme_choice(crate::app_settings::ThemeChoice::HighContrast, window, cx)
            }))
            .on_action(cx.listener(|ws, _: &FocusPrevControl, window, cx| {
                ws.tab_nav = true;
                window.focus_prev(cx)
            }))
            .on_action(cx.listener(|ws, _: &OpenTunnels, window, cx| ws.open_tunnels(window, cx)))
            .on_action(cx.listener(|ws, _: &SaveWorkspace, window, cx| {
                ws.open_name_sheet(workspaces_view::NameMode::SaveWorkspace, window, cx)
            }))
            .on_action(cx.listener(|ws, _: &SaveTemplate, window, cx| {
                ws.open_name_sheet(workspaces_view::NameMode::SaveTemplate, window, cx)
            }))
            .on_action(
                cx.listener(|ws, _: &OpenWorkspaces, window, cx| {
                    ws.open_workspaces_page(window, cx)
                }),
            )
            .on_action(cx.listener(|ws, _: &ConnectColdTabs, window, cx| {
                ws.connect_all_eligible(window, cx)
            }))
            .on_action(cx.listener(|ws, _: &Quit, window, cx| {
                if ws.request_quit(window, cx) {
                    cx.quit();
                }
            }))
            .on_action(cx.listener(|ws, _: &ToggleCommandBar, window, cx| {
                ws.bar_pinned = !ws.bar_pinned;
                ws.bar_peek = false;
                ws.save_settings();
                ws.refocus_active(window, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|ws, _: &ToggleCommandBarLabels, _, cx| {
                ws.bar_labels = !ws.bar_labels;
                ws.save_settings();
                cx.notify();
            }))
            .on_action(cx.listener(|ws, _: &ShowCommandBar, _, cx| {
                if !ws.bar_pinned {
                    ws.bar_peek = !ws.bar_peek;
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|ws, _: &OpenNetTools, window, cx| ws.open_nettools(window, cx)))
            .on_action(cx.listener(|ws, _: &OpenSshKeys, window, cx| ws.open_keys(window, cx)))
            .on_action(cx.listener(|ws, _: &RunOnHosts, window, cx| ws.open_run_on(window, cx)))
            .on_action(cx.listener(|ws, _: &OpenSettings, window, cx| ws.open_settings(window, cx)))
            .on_action(cx.listener(|ws, _: &OpenUpdates, window, cx| ws.open_updates(window, cx)))
            .on_action(cx.listener(|ws, _: &CheckForUpdates, window, cx| {
                ws.open_updates(window, cx);
                ws.updates_run(myxterm_update::schedule::Trigger::Manual, cx)
            }))
            .on_action(
                cx.listener(|ws, _: &OpenCommander, window, cx| ws.open_commander(window, cx)),
            )
            .on_action(cx.listener(|ws, _: &NextTab, window, cx| {
                let n = ws.tabs.len().max(1);
                ws.activate((ws.active + 1) % n, window, cx)
            }))
            .on_action(cx.listener(|ws, _: &PrevTab, window, cx| {
                let n = ws.tabs.len().max(1);
                ws.activate((ws.active + n - 1) % n, window, cx)
            }))
            .on_action(cx.listener(|ws, _: &SelectTab1, window, cx| ws.activate(0, window, cx)))
            .on_action(cx.listener(|ws, _: &SelectTab2, window, cx| ws.activate(1, window, cx)))
            .on_action(cx.listener(|ws, _: &SelectTab3, window, cx| ws.activate(2, window, cx)))
            .on_action(cx.listener(|ws, _: &SelectTab4, window, cx| ws.activate(3, window, cx)))
            .on_action(cx.listener(|ws, _: &SelectTab5, window, cx| ws.activate(4, window, cx)))
            .on_action(cx.listener(|ws, _: &SelectTab6, window, cx| ws.activate(5, window, cx)))
            .on_action(cx.listener(|ws, _: &SelectTab7, window, cx| ws.activate(6, window, cx)))
            .on_action(cx.listener(|ws, _: &SelectTab8, window, cx| ws.activate(7, window, cx)))
            .on_action(cx.listener(|ws, _: &SelectTab9, window, cx| {
                let last = ws.tabs.len().saturating_sub(1);
                ws.activate(last, window, cx)
            }))
            .on_action(cx.listener(|_, _: &Minimize, window, _| window.minimize_window()))
            .on_action(cx.listener(|ws, _: &ToggleSidebar, _, cx| {
                ws.sidebar_open = !ws.sidebar_open;
                cx.notify();
            }))
            .on_action(cx.listener(|ws, _: &ToggleFiles, window, cx| {
                let open = !ws.dock_visible(cx);
                let auto = ws.files_auto;
                match ws.tabs.get_mut(ws.active) {
                    // Auto mode: the choice belongs to this pane; other tabs keep following SFTP.
                    Some(Tab::Terminal(t)) if auto => t.pane_mut().dock = Some(open),
                    _ => ws.files_open = open,
                }
                if open {
                    ws.ensure_files(window, cx);
                }
                cx.notify();
            }))
            .on_action(cx.listener(|ws, _: &ToggleFilesAuto, _, cx| {
                ws.files_auto = !ws.files_auto;
                ws.settle_dock(cx);
                ws.save_settings();
                cx.notify();
            }))
            .on_action(cx.listener(|ws, _: &OpenAbout, window, cx| ws.open_about(window, cx)))
            .on_action(
                cx.listener(|ws, _: &ImportMobaXterm, window, cx| ws.import_mobaxterm(window, cx)),
            )
            .on_action(cx.listener(|ws, _: &ImportPutty, window, cx| {
                ws.import_sessions(ImportSource::Putty, window, cx)
            }))
            .on_action(cx.listener(|ws, _: &ImportSecureCrt, window, cx| {
                ws.import_sessions(ImportSource::SecureCrt, window, cx)
            }))
            .on_action(cx.listener(|ws, _: &ShowHosts, window, cx| ws.activate(0, window, cx)))
            .on_action(
                // R3 P4: one box. "Connect" opens it with a connect-first placeholder.
                cx.listener(|ws, _: &QuickConnect, window, cx| {
                    ws.open_palette_with(CONNECT_PLACEHOLDER, "", window, cx)
                }),
            )
            .on_action(cx.listener(|ws, _: &EditSession, window, cx| {
                if let Some(id) = ws.selected.clone().filter(|id| id != "local") {
                    ws.open_editor(Some(id), Vec::new(), window, cx)
                }
            }))
            .on_action(cx.listener(|ws, _: &DuplicateSession, _, cx| {
                if let Some(id) = ws.selected.clone()
                    && let Some(store) = ws.store.as_mut()
                {
                    match store.duplicate(&id) {
                        Ok(Some(new)) => ws.selected = Some(new),
                        Ok(None) => {}
                        Err(e) => ws.banner = Some(format!("无法复制：{e}")),
                    }
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|ws, _: &SessionActions, window, cx| {
                // Shift+F10 in the tree: the cursor row's menu (folders too, R1 §1.8), anchored at the row.
                if ws.tree.focus.is_focused(window) && ws.open_cursor_menu(window, cx) {
                    return;
                }
                // Keyboard / menu-bar route to the same menu a right-click opens (shown beside the sidebar).
                if let Some(id) = ws.selected.clone().filter(|id| id != "local") {
                    let at = gpui::point(px(sidebar_w(window) - 24.0), px(ws.bar_height() + 120.0));
                    ws.open_menu(MenuTarget::Session(id), at, cx)
                }
            }))
            .on_action(cx.listener(|ws, _: &NewSession, window, cx| {
                ws.open_editor(None, Vec::new(), window, cx)
            }))
            .on_action(
                cx.listener(|ws, _: &NewFolder, window, cx| ws.start_new_folder(None, window, cx)),
            )
            .children(bar)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .when(self.sidebar_open, |d| d.child(self.sidebar(window, cx)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(self.tab_bar(window, cx))
                            .when_some(self.data_notice.clone(), |d, b| {
                                d.child(self.banner_bar(b, true, cx))
                            })
                            .when_some(self.banner.clone(), |d, b| {
                                d.child(self.banner_bar(b, false, cx))
                            })
                            .when_some(self.crash_notice.clone(), |d, p| {
                                d.child(self.crash_bar(p, cx))
                            })
                            .children(self.restore_bar(cx))
                            .children(self.updates_strip(cx))
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .flex()
                                    .child(div().flex_1().min_w_0().children(content))
                                    .when(self.dock_visible(cx), |d| {
                                        d.child(
                                            div()
                                                .w(px(380.0))
                                                .max_w(gpui::relative(0.45))
                                                .flex_none()
                                                .border_l_1()
                                                .border_color(c(color::SEPARATOR))
                                                .child(self.files_dock(cx)),
                                        )
                                    }),
                            )
                            .child(self.status_bar(window, cx)),
                    ),
            )
            .children(peek)
            .children(edges)
            .when_some(self.editor.clone(), |d, e| d.child(e))
            .when_some(self.pw_sheet.as_ref().map(|s| s.0.clone()), |d, s| {
                d.child(s)
            })
            .when_some(self.close_box(cx), |d, b| d.child(b))
            .children(self.updates_sheet(cx))
            .children(self.tree_confirm_box(cx))
            .children(self.name_sheet_box(cx))
            .children(self.move_picker_box(cx))
            .when_some(self.palette_box(window, cx), |d, b| d.child(b))
            .when_some(self.context_menu(cx), |d, m| d.child(m))
            .children(self.toast_stack(cx))
    }
}

fn demo_store() -> (Option<Store>, Option<String>) {
    let dir = std::env::temp_dir().join(format!("myxterm-demo-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::remove_file(dir.join("sessions.toml"));
    match Store::load(dir.join("sessions.toml")) {
        Ok(mut s) => {
            let _ = s.import(myxterm_sessions::demo::inventory());
            (
                Some(s),
                Some("演示模式：使用文档专用网络中的虚构主机，未加载您保存的会话。".into()),
            )
        }
        Err(e) => (None, Some(format!("Demo store unavailable: {e}"))),
    }
}

/// Loads and installs the custom environment labels. A file that can't be read leaves every custom-labelled session
/// treated as PROD (fail closed) and says so; returns that notice.
pub(crate) fn load_env_labels() -> Option<String> {
    use myxterm_sessions::env_labels;
    let path = env_labels::path()?;
    match env_labels::EnvLabels::load(&path) {
        Ok(l) => {
            env_labels::install(l);
            None
        }
        Err(e) => {
            env_labels::install_fail_closed();
            Some(format!(
                "Environment labels couldn't be read ({e}); environments.toml was left untouched. Until it is fixed, every session with a custom label is treated as PROD."
            ))
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Pattern {
    Solid,
    Hatched,
    Dotted,
}

/// The theme role of a custom label's colour (discussion #86).
pub(crate) fn label_role(colour: myxterm_sessions::env_labels::EnvColour) -> u32 {
    use myxterm_sessions::env_labels::EnvColour;
    match colour {
        EnvColour::Blue => color::ENV_BLUE,
        EnvColour::Violet => color::ENV_VIOLET,
        EnvColour::Green => color::ENV_GREEN,
        EnvColour::Orange => color::ENV_ORANGE,
        EnvColour::Slate => color::ENV_SLATE,
    }
}

/// Whether `role` is a custom label colour.
fn is_label_role(role: u32) -> bool {
    matches!(
        role,
        color::ENV_BLUE
            | color::ENV_VIOLET
            | color::ENV_GREEN
            | color::ENV_ORANGE
            | color::ENV_SLATE
    )
}

/// Environment colour and band pattern. The pattern carries the meaning in greyscale too (UI_SPEC §5, §17). A
/// production-like custom label is PROD here, as for every guard: red means "production" and nothing else.
pub(crate) fn env_style(env: Option<&str>) -> Option<(u32, Pattern)> {
    let env = env?;
    if myxterm_sessions::is_prod_env(env) {
        return Some((color::PROD, Pattern::Solid));
    }
    if let Some(l) = myxterm_sessions::env_labels::installed().get(env) {
        return Some((label_role(l.colour), Pattern::Dotted));
    }
    Some(match env.trim().to_lowercase().as_str() {
        "staging" | "stage" | "stg" => (color::STG, Pattern::Hatched),
        "lab" | "dev" | "test" => (color::LAB, Pattern::Dotted),
        _ => (color::TEXT_TERTIARY, Pattern::Dotted),
    })
}

/// One drawing of "how you get there" (DES-007 R2 S2): jump hosts, then `user@host`, mono 12 — `user@` tertiary,
/// hops secondary with a small chevron, the final host bright. Used on cards and in the selection line.
pub(crate) fn hop_chain(label: &str, jump: Option<&str>) -> gpui::Div {
    hop_chain_in(label, jump, color::TEXT)
}

/// [`hop_chain`] with the final host in `host_col`: cards draw it secondary so the name leads (ENV_COLOUR_R1 §3).
pub(crate) fn hop_chain_in(label: &str, jump: Option<&str>, host_col: u32) -> gpui::Div {
    let mut d = div()
        .flex()
        .items_center()
        .gap(px(4.0))
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .font_family(theme::MONO_FONT)
        .text_size(px(size::UI_SECONDARY));
    for hop in jump
        .into_iter()
        .flat_map(|j| j.split(','))
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        d = d
            .child(
                div()
                    .flex_none()
                    .text_color(c(color::TEXT_SECONDARY))
                    .child(hop.to_string()),
            )
            .child(icon("chevron-right", 10.0, color::TEXT_TERTIARY));
    }
    match label.split_once('@') {
        Some((user, host)) => d
            .child(
                div()
                    .flex_none()
                    .text_color(c(color::TEXT_TERTIARY))
                    .child(format!("{user}@")),
            )
            .child(
                div()
                    .min_w_0()
                    .text_ellipsis()
                    .text_color(c(host_col))
                    .child(host.to_string()),
            ),
        None => d.child(
            div()
                .min_w_0()
                .text_ellipsis()
                .text_color(c(host_col))
                .child(label.to_string()),
        ),
    }
}

/// The mark colour (bands, card edges, summary squares) for an environment's text colour (DES-007 R2 #3).
pub(crate) fn mark_of(col: u32) -> u32 {
    match col {
        color::PROD => color::PROD_MARK,
        color::STG => color::STG_MARK,
        color::LAB => color::LAB_MARK,
        other => other,
    }
}

pub(crate) fn env_label(env: &str) -> String {
    // A custom label is shown as its owner wrote it ("Acme DR").
    if let Some(l) = myxterm_sessions::env_labels::installed().get(env) {
        return l.name.clone();
    }
    // Every other name of production is PROD on the tag too ("live", "prd"): one word for one meaning.
    if myxterm_sessions::is_prod_alias(env) {
        return "PROD".into();
    }
    // Anything else (a custom environment typed in the editor, an imported "qa") in capitals, as typed.
    match env.trim().to_lowercase().as_str() {
        "staging" | "stage" => "STG".into(),
        other => other.to_uppercase(),
    }
}

/// The environment band: 3 px, solid / dashed / dotted. `None` when the host is unclassified.
pub(crate) fn band(env: Option<&str>, vertical: bool) -> Option<gpui::AnyElement> {
    let (col, pattern) = env_style(env)?;
    let base = if vertical {
        div().w(px(size::BAND)).h_full()
    } else {
        div().h(px(size::BAND)).w_full()
    }
    .flex_none()
    .overflow_hidden();
    Some(match pattern {
        Pattern::Solid => base.bg(c(mark_of(col))).into_any_element(),
        Pattern::Hatched | Pattern::Dotted => {
            let (on, off) = if pattern == Pattern::Hatched {
                (6.0, 3.0)
            } else {
                (3.0, 3.0)
            };
            let mut d = base.flex().gap(px(off));
            if vertical {
                d = d.flex_col();
            }
            for _ in 0..48 {
                let seg = if vertical {
                    div().w_full().h(px(on))
                } else {
                    div().h_full().w(px(on))
                };
                d = d.child(seg.flex_none().bg(c(mark_of(col))));
            }
            d.into_any_element()
        }
    })
}

/// Keyboard focus ring (UI review R2 #1): every clickable control is a Tab stop and shows this ring only when it
/// was reached with the keyboard. Enter / Space activate it (GPUI keyboard click).
pub(crate) fn focusable<E: InteractiveElement + StatefulInteractiveElement + Styled>(e: E) -> E {
    // DES-007 §5: a 2 px accent ring drawn as a shadow, so focusing never changes the control's size or reads as
    // "selected" (the old ring was a 2 px border).
    e.tab_index(0)
        .focus_visible(|s| s.shadow(theme::focus_ring()))
}

/// The one plate component for every tag (DES-007 §2.3): **filled** where a keystroke can hurt (identity strips,
/// palette rows, confirmations), **tinted** for PROD in lists and for status chips. Lists draw STG / LAB / custom
/// tags with [`env_marker`] instead (ENV_COLOUR_R1 §2.1). High contrast has no tints: the tinted plate becomes a
/// 2 px outline.
pub(crate) fn plate(text: String, col: u32, filled: bool) -> gpui::Div {
    let text_col = if col == color::PROD {
        color::PROD_TEXT
    } else if col == color::LOCAL {
        // R3 T10: the neutral colour on its own tint is below 4.5:1 at 11 px; its text is secondary instead.
        color::TEXT_SECONDARY
    } else {
        col
    };
    div()
        .h(px(18.0))
        .px(px(5.0))
        .flex_none()
        .flex()
        .items_center()
        .rounded(px(size::R_SM))
        .text_size(px(size::TAG))
        .font_family(theme::UI_FONT)
        .font_weight(FontWeight::SEMIBOLD)
        .when(filled, |d| d.bg(c(col)).text_color(c(color::ON_FILL)))
        .when(!filled && theme::tints(), |d| {
            d.bg(theme::tint(col)).text_color(c(text_col))
        })
        .when(!filled && !theme::tints(), |d| {
            d.border_2().border_color(c(col)).text_color(c(text_col))
        })
        .child(text)
}

pub(crate) fn env_plate(env: &str, filled: bool) -> gpui::Div {
    let (col, _) = env_style(Some(env)).unwrap_or((color::TEXT_TERTIARY, Pattern::Dotted));
    plate(env_label(env), col, filled)
}

/// How an environment is drawn in a list (ENV_COLOUR_R1 §2.1): colour in lists belongs to PROD.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListMark {
    /// PROD: the tinted plate (2 px outline in high contrast).
    Plate,
    /// STG / LAB: the quiet marker, a 6 px square in this mark colour, then the label.
    Square(u32),
    /// A custom tag: the label only, no square.
    Label,
    /// Unclassified: nothing (absence keeps one meaning, §2.5).
    Nothing,
}

/// The list form for an environment. One rule for every list: sidebar tree, Hosts cards and list view, tunnels.
pub(crate) fn list_mark(env: Option<&str>) -> ListMark {
    match env_style(env.map(str::trim).filter(|e| !e.is_empty())) {
        None => ListMark::Nothing,
        Some((color::PROD, _)) => ListMark::Plate,
        Some((col, _)) if col == color::STG || col == color::LAB || is_label_role(col) => {
            ListMark::Square(mark_of(col))
        }
        Some(_) => ListMark::Label,
    }
}

/// The environment in a list row or a card (§2.1): PROD keeps its tinted plate; STG / LAB get the quiet marker
/// (18 px tall, square and label centred, gap 5, right padding 5 so the label ends where a plate's text does);
/// a custom tag is the label alone. No fill, no border, no hover state of its own.
pub(crate) fn env_marker(env: Option<&str>) -> Option<gpui::Div> {
    let form = list_mark(env);
    let env = env?.trim();
    let quiet = |square: Option<u32>| {
        div()
            .h(px(18.0))
            .pr(px(5.0))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(5.0))
            .text_size(px(size::TAG))
            .font_family(theme::UI_FONT)
            .font_weight(FontWeight::MEDIUM)
            // UI_SPEC §9: never 11 px in the tertiary colour. HC: the label in TEXT.
            .text_color(c(if theme::tints() {
                color::TEXT_SECONDARY
            } else {
                color::TEXT
            }))
            .when_some(square, |d, col| {
                d.child(div().size(px(6.0)).flex_none().rounded(px(1.0)).bg(c(col)))
            })
            .child(env_label(env))
    };
    match form {
        ListMark::Nothing => None,
        ListMark::Plate => Some(plate(env_label(env), color::PROD, false)),
        ListMark::Square(col) => Some(quiet(Some(col))),
        ListMark::Label => Some(quiet(None)),
    }
}

/// A card's or list row's 3 px left edge (ENV_COLOUR_R1 §3): PROD only, so a red edge means exactly one thing.
pub(crate) fn card_edge(env: Option<&str>) -> Option<u32> {
    (list_mark(env) == ListMark::Plate).then_some(color::PROD_MARK)
}

/// "This session is open" in a list (ENV_COLOUR_R1 §2.8): a 6 px ring, 1.5 px stroke, secondary. Green stays for
/// "connected ok" in the identity strip.
pub(crate) fn open_mark() -> gpui::Div {
    div()
        .size(px(6.0))
        .flex_none()
        .rounded_full()
        .border(px(1.5))
        .border_color(c(color::TEXT_SECONDARY))
}

/// Severity rank of an environment: PROD 4, staging 3, lab 2, any custom tag 1.
fn env_rank(e: &str) -> u8 {
    match env_style(Some(e)).map(|(col, _)| col) {
        Some(col) if col == color::PROD => 4,
        Some(col) if col == color::STG => 3,
        Some(col) if col == color::LAB => 2,
        _ => 1,
    }
}

/// Severity order for a tab holding several panes: PROD, then staging, then lab, then any custom tag.
pub(crate) fn most_severe_env(envs: impl Iterator<Item = Option<String>>) -> Option<String> {
    envs.flatten().max_by_key(|e| env_rank(e))
}

/// A Hosts group's environment summary: (word, colour, count), most severe first (ENV_COLOUR_R1 §3: PROD first),
/// then in order of appearance. Plain lower-case words ("prod", "staging", "lab", custom tags).
pub(crate) fn env_summary<'a>(
    entries: impl IntoIterator<Item = &'a Entry>,
) -> Vec<(String, u32, usize)> {
    let mut mix: Vec<(String, u32, usize, u8)> = Vec::new();
    for env in entries.into_iter().filter_map(|e| e.environment.as_deref()) {
        let env = env.trim();
        if env.is_empty() {
            continue;
        }
        let (col, _) = env_style(Some(env)).unwrap_or((color::TEXT_TERTIARY, Pattern::Dotted));
        let word = match env_label(env).as_str() {
            "PROD" => "prod".to_string(),
            "STG" => "staging".to_string(),
            other => other.to_lowercase(),
        };
        match mix.iter_mut().find(|(k, ..)| *k == word) {
            Some((_, _, n, _)) => *n += 1,
            None => mix.push((word, col, 1, env_rank(env))),
        }
    }
    // Stable: equal ranks keep their order of appearance.
    mix.sort_by_key(|(.., rank)| std::cmp::Reverse(*rank));
    mix.into_iter().map(|(w, col, n, _)| (w, col, n)).collect()
}

/// Above this many hosts the Hosts page is a list unless the user chose cards. It is also the most cards the
/// page builds: cards are not virtualized, so a larger inventory shown as cards stops here and says so.
const HOME_CARDS_MAX: usize = 200;

/// Where PageDown / PageUp move a scrolled column (GPUI offsets: 0 at the top, `-max` at the end): a page less one
/// row, so the row at the edge stays in sight, never past either end.
fn paged_offset(offset: f32, max: f32, page: f32, down: bool) -> f32 {
    let step = (page - ROW_H).max(ROW_H);
    let y = if down { offset - step } else { offset + step };
    y.clamp(-max.max(0.0), 0.0)
}

/// Below this many hosts the Hosts page shows no "Recent" group (it would repeat cards already visible).
const RECENT_SHORTCUT_MIN: usize = 8;

/// A fact in the status bar (address, shell, port, size): mono, secondary. Prose stays in the UI font (R2 D17).
fn mono_fact(text: impl Into<gpui::SharedString>) -> gpui::Div {
    div()
        .font_family(theme::MONO_FONT)
        .text_color(c(color::TEXT_SECONDARY))
        .child(text.into())
}

pub(crate) fn keycap(k: &'static str) -> gpui::Div {
    // DES-007 §5.11: a quiet fill, no border.
    div()
        .h(px(16.0))
        .min_w(px(16.0))
        .px(px(4.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(size::R_SM))
        .bg(c(color::HOVER))
        .font_family(theme::MONO_FONT)
        .text_size(px(size::TAG))
        .font_weight(FontWeight::MEDIUM)
        .text_color(c(color::TEXT_SECONDARY))
        .child(k)
}

/// A split tab's pane count (design review R3 T6): keycap-shaped, tertiary, so it never reads as an unread badge.
pub(crate) fn count_chip(n: usize) -> gpui::Div {
    div()
        .h(px(16.0))
        .min_w(px(16.0))
        .px(px(4.0))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .rounded(px(size::R_SM))
        .bg(c(color::HOVER))
        .font_family(theme::MONO_FONT)
        .text_size(px(size::TAG))
        .font_weight(FontWeight::MEDIUM)
        .text_color(c(color::TEXT_TERTIARY))
        .child(n.to_string())
}

/// A command's shortcut as keycaps, 4 px apart (R3 P5, M1: one drawing of a shortcut everywhere).
pub(crate) fn shortcut_caps(s: &'static str) -> gpui::Div {
    let mut d = div().flex().flex_none().items_center().gap(px(4.0));
    for k in crate::palette::shortcut_keys(s) {
        d = d.child(keycap(k));
    }
    d
}

/// Keycap plates plus a label, e.g. [⌘][K] Connect (DES-004 §3.4).
pub(crate) fn hint(keys: &[&'static str], label: &'static str) -> gpui::Div {
    let mut d = div().flex().items_center().gap(px(2.0));
    for k in keys {
        d = d.child(keycap(k));
    }
    d.child(
        div()
            .ml(px(4.0))
            .text_color(c(color::TEXT_TERTIARY))
            .child(label),
    )
}

impl Workspace {
    /// The one empty state (DES-007 §5.12, R2 D18): icon disc, title (no full stop), one line of help, the action.
    /// It fills the page below the header and sits at 38 % of that height, not in a fixed top band.
    pub(crate) fn empty_state(
        icon_name: &'static str,
        title: &'static str,
        text: &'static str,
        action: impl IntoElement,
    ) -> gpui::Div {
        let mut above = div();
        above.style().flex_grow = Some(0.38);
        let mut below = div();
        below.style().flex_grow = Some(0.62);
        div()
            .flex_1()
            .min_h(px(240.0))
            .flex()
            .flex_col()
            .items_center()
            .child(above)
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .size(px(48.0))
                            .rounded_full()
                            .bg(c(color::HOVER))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(icon_name, 24.0, color::TEXT_TERTIARY)),
                    )
                    .child(
                        div()
                            .mt_2()
                            .text_size(px(14.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c(color::TEXT))
                            .child(title),
                    )
                    .child(
                        div()
                            .max_w(px(380.0))
                            .text_center()
                            .text_color(c(color::TEXT_SECONDARY))
                            .child(text),
                    )
                    .child(div().mt_3().child(action)),
            )
            .child(below)
    }

    /// Primary (`true`) or secondary (`false`) button; see [`Workspace::button_kind`].
    pub(crate) fn button(
        id: &'static str,
        icon_name: &'static str,
        label: &'static str,
        primary: bool,
    ) -> gpui::Stateful<gpui::Div> {
        Self::button_kind(
            id,
            icon_name,
            label,
            if primary {
                ButtonKind::Primary
            } else {
                ButtonKind::Secondary
            },
        )
    }

    /// The four button kinds (DES-007 §5.1). One primary per view.
    pub(crate) fn button_kind(
        id: impl Into<gpui::ElementId>,
        icon_name: &'static str,
        label: impl Into<gpui::SharedString>,
        kind: ButtonKind,
    ) -> gpui::Stateful<gpui::Div> {
        let label: gpui::SharedString = label.into();
        let (icon_col, text_col) = match kind {
            ButtonKind::Primary => (color::ON_ACCENT, color::ON_ACCENT),
            ButtonKind::Secondary => (color::TEXT_SECONDARY, color::TEXT),
            ButtonKind::Ghost => (color::TEXT_TERTIARY, color::TEXT_SECONDARY),
            ButtonKind::Danger => (color::PROD_TEXT, color::PROD_TEXT),
        };
        focusable(div().id(id))
            .h(px(28.0))
            .px_3()
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .rounded(px(size::R_MD))
            .cursor_pointer()
            .text_size(px(size::UI_TEXT))
            .font_weight(FontWeight::MEDIUM)
            .text_color(c(text_col))
            .map(|d| match kind {
                ButtonKind::Primary => d.bg(c(color::ACCENT_FILL)).hover(|s| s.opacity(0.92)),
                ButtonKind::Secondary | ButtonKind::Danger => d
                    .bg(c(color::RAISED))
                    .border_1()
                    .border_color(c(color::BORDER))
                    .shadow(theme::elevation(1))
                    .hover(|s| s.bg(c(color::HOVER))),
                ButtonKind::Ghost => d.hover(|s| s.bg(c(color::HOVER)).text_color(c(color::TEXT))),
            })
            // An empty icon name means a text-only button (DES-007 R2 #4: only the primary keeps its icon).
            .when(!icon_name.is_empty(), |d| {
                d.child(icon(icon_name, 16.0, icon_col))
            })
            .child(label)
    }

    /// A Hosts card (DES-007 §5.5): 264 × 68. Environment (ENV_COLOUR_R1 §3): PROD has the 3 px left edge and the
    /// tinted plate; STG / LAB the quiet marker only; a custom tag its label. No kind glyph: line 2 names the kind.
    /// Click selects; double-click or Enter connects; Shift connects in a new tab (owner decision D2: a stray
    /// click must never open a production session).
    fn host_card(
        &self,
        key: usize,
        e: &Entry,
        show_folder: bool,
        width: f32,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let open = self.is_open(&e.id);
        let selected = self.selected.as_deref() == Some(e.id.as_str());
        let light = theme::theme() == theme::Theme::Light;
        let entry = e.clone();
        let edge = card_edge(e.environment.as_deref());
        focusable(div().id(("host-card", key)))
            .w(px(width))
            .h(px(68.0))
            .flex_none()
            .flex()
            .rounded(px(size::R_LG))
            .overflow_hidden()
            .bg(c(if selected {
                color::SELECTED
            } else if light {
                color::RAISED
            } else {
                color::SURFACE
            }))
            // ENV_COLOUR_R1 §6.2: Light cards separate by tone and the e1 shadow, no border at rest (a transparent
            // one keeps the size when selection draws the accent); Dark and HC keep BORDER.
            .border_1()
            .border_color(if selected {
                c(color::ACCENT)
            } else if light {
                gpui::transparent_black()
            } else {
                c(color::BORDER)
            })
            .shadow(theme::elevation(1))
            .cursor_pointer()
            .when(!selected, |d| {
                d.hover(|s| s.bg(c(color::RAISED)).shadow(theme::card_hover()))
            })
            .active(|s| s.bg(c(color::HOVER)))
            .on_click(cx.listener(move |ws, ev: &gpui::ClickEvent, window, cx| {
                ws.selected = Some(entry.id.clone());
                let keyboard = matches!(ev, gpui::ClickEvent::Keyboard(_));
                if keyboard || ev.click_count() >= 2 {
                    ws.open_entry(&entry, ev.modifiers().shift, window, cx);
                } else {
                    window.focus(&ws.home_focus, cx);
                }
                cx.notify();
            }))
            .on_mouse_down(MouseButton::Right, {
                let id = e.id.clone();
                cx.listener(move |ws, ev: &MouseDownEvent, _, cx| {
                    ws.selected = Some(id.clone());
                    ws.open_menu(MenuTarget::Session(id.clone()), ev.position, cx)
                })
            })
            .tooltip(crate::files_panel::tip(
                format!(
                    "{}  ·  双击或按 Enter 连接，按住 ⇧ 在新标签页中打开",
                    e.label()
                ),
                &[],
            ))
            .child(
                div()
                    .w(px(3.0))
                    .h_full()
                    .flex_none()
                    .when_some(edge, |d, col| d.bg(c(col))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .pl(px(11.0))
                    .pr(px(12.0))
                    .flex()
                    .flex_col()
                    .justify_center()
                    .gap(px(4.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(c(color::TEXT))
                                    .child(e.name.clone()),
                            )
                            .when(e.origin == myxterm_sessions::Origin::SshConfig, |d| {
                                d.child(icon("lock", 12.0, color::TEXT_TERTIARY))
                            })
                            .children(env_marker(e.environment.as_deref()))
                            .when(open, |d| d.child(open_mark())),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .overflow_hidden()
                            .child(hop_chain_in(
                                &e.label(),
                                e.jump.as_deref(),
                                color::TEXT_SECONDARY,
                            ))
                            .when(show_folder && !e.folder.is_empty(), |d| {
                                d.child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .text_size(px(size::UI_SECONDARY))
                                        .text_color(c(color::TEXT_TERTIARY))
                                        .child(e.folder.join(" / ")),
                                )
                            }),
                    ),
            )
            .into_any_element()
    }

    fn action_tile(
        id: &'static str,
        icon_name: &'static str,
        title: &'static str,
        sub: String,
        enabled: bool,
    ) -> gpui::Stateful<gpui::Div> {
        // The text column wraps inside the tile and the tile grows (lab finding: text ran past the border).
        focusable(div().id(id))
            .w(px(284.0))
            .max_w_full()
            .min_h(px(72.0))
            .px_4()
            .py_3()
            .flex()
            .items_center()
            .gap_3()
            .rounded(px(6.0))
            .bg(c(color::SURFACE))
            .border_1()
            .border_color(c(color::SEPARATOR))
            .when(enabled, |d| {
                d.cursor_pointer()
                    .hover(|s| s.bg(c(color::RAISED)).border_color(c(color::BORDER)))
            })
            .child(
                icon(
                    icon_name,
                    24.0,
                    if enabled {
                        color::TEXT_SECONDARY
                    } else {
                        color::TEXT_TERTIARY
                    },
                )
                .flex_none(),
            )
            // The text column may shrink below its text's width, so the subtitle wraps inside the tile (it spilled
            // past the right edge at ~700 px, owner report); two lines at most, the rest ends in "…".
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(14.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c(if enabled {
                                color::TEXT
                            } else {
                                color::TEXT_SECONDARY
                            }))
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(c(color::TEXT_TERTIARY))
                            .line_clamp(2)
                            .text_ellipsis()
                            .child(sub),
                    ),
            )
    }

    fn first_run(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .pt(px(72.0))
            .flex()
            .flex_col()
            .items_center()
            .gap_2()
            .child(
                div()
                    .text_size(px(20.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c(color::TEXT))
                    .child(about::NAME),
            )
            .child(
                div()
                    .text_color(c(color::TEXT_SECONDARY))
                    .child("您的主机将在此显示，数据仅保存在本机。"),
            )
            .child(
                div()
                    .mt_6()
                    .w(px(584.0))
                    .max_w_full()
                    .flex()
                    .flex_wrap()
                    .gap_4()
                    .child(
                        Self::action_tile(
                            "first-import",
                            "import",
                            "从 MobaXterm 导入",
                            "选择 .mxtsessions 或 MobaXterm.ini 文件…".into(),
                            true,
                        )
                        .on_click(cx.listener(|ws, _, window, cx| ws.import_mobaxterm(window, cx))),
                    )
                    .child(Self::action_tile(
                        "first-sshcfg",
                        "lock",
                        "~/.ssh/config",
                        "未找到主机，发现后会自动在此显示。".into(),
                        false,
                    ))
                    .child(
                        Self::action_tile(
                            "first-new",
                            "plus",
                            "新建 SSH 主机",
                            "主机、用户名、密钥、跳板机、文件夹".into(),
                            true,
                        )
                        .on_click(cx.listener(|ws, _, window, cx| {
                            ws.open_editor(None, Vec::new(), window, cx)
                        })),
                    )
                    .child(
                        Self::action_tile(
                            "first-local",
                            "terminal",
                            "本地终端",
                            shell_name(),
                            true,
                        )
                        .on_click(cx.listener(|ws, _, window, cx| ws.open_local(window, cx))),
                    ),
            )
            .child(
                div()
                    .mt_6()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_color(c(color::TEXT_TERTIARY))
                    .child("或按")
                    .child(hint(
                        crate::platform::keys(&["⌘", "K"], &["Ctrl", "⇧", "K"]),
                        "",
                    ))
                    .child("并输入 user@host"),
            )
            .into_any_element()
    }

    /// Group header (DES-007 §5.5): name, count, and a plain-text environment summary ("1 prod · 4 staging"),
    /// most severe first (ENV_COLOUR_R1 §3).
    fn section_header(title: String, lock: bool, entries: &[&Entry]) -> gpui::Div {
        let mix = env_summary(entries.iter().copied());
        let mut d = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .text_size(px(size::UI_TEXT))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c(color::TEXT))
                    .child(title),
            )
            .when(lock, |d| d.child(icon("lock", 12.0, color::TEXT_TERTIARY)))
            .child(
                div()
                    .text_size(px(size::UI_TEXT))
                    .text_color(c(color::TEXT_TERTIARY))
                    .child(entries.len().to_string()),
            );
        // DES-007 R2 S3: a rule fills the row; the summary sits right, at the grid's edge.
        d = d.child(div().flex_1().h(px(1.0)).mx_2().bg(c(color::SEPARATOR)));
        let mut summary = div()
            .flex()
            .items_center()
            .gap_3()
            .text_size(px(size::CAPTION))
            .text_color(c(color::TEXT_TERTIARY));
        for (word, col, n) in mix {
            summary = summary.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .child(div().size(px(6.0)).rounded(px(1.0)).bg(c(mark_of(col))))
                    .child(format!("{n} {word}")),
            );
        }
        d = d.child(summary);
        d
    }

    fn home(&self, window: &Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let f = self.filter.trim().to_string();
        let focused = self.home_focus.is_focused(window);
        let searching = !f.is_empty();
        let total = self.store.as_ref().map_or(0, |s| s.entries().len()) + self.imported.len();
        // The rows come from the cache: nothing here walks, clones or sorts the inventory per frame.
        let order = self.home_order();
        let matched = order.len();
        let list_mode = self.home_list_mode();

        // Cards: group by top-level folder; while searching, one flat result grid with the folder path on each
        // card. The saved sessions arrive sorted by folder, then name.
        let mut groups: Vec<(String, bool, Vec<&Entry>)> = Vec::new();
        if !list_mode {
            let entries = self.saved_entries();
            let saved: Vec<&Entry> = order
                .saved()
                .iter()
                .map(|&i| &entries[i as usize])
                .collect();
            let imported: Vec<&Entry> = order
                .imported()
                .iter()
                .map(|&i| &self.imported[i as usize])
                .collect();
            if searching {
                let mut all = saved;
                all.extend(imported);
                if !all.is_empty() {
                    groups.push(("结果".into(), false, all));
                }
            } else {
                // Favorites first (they also stay in their folder group, like a pinned shortcut).
                let favs: Vec<&Entry> = saved.iter().copied().filter(|e| e.favorite).collect();
                if !favs.is_empty() {
                    groups.push(("收藏".into(), false, favs));
                }
                // Recent (DES-007 §7 #4): the page's own job next to the sidebar's tree.
                let recent: Vec<&Entry> = self
                    .recent
                    .iter()
                    .filter_map(|id| saved.iter().copied().find(|e| &e.id == id))
                    .collect();
                // With a handful of hosts every card is already on screen: "Recent" would only repeat them.
                if !recent.is_empty() && saved.len() + self.imported.len() > RECENT_SHORTCUT_MIN {
                    groups.push(("最近".into(), false, recent));
                }
                for e in saved {
                    let title = e.folder.first().map_or("其他主机", |f| f.as_str());
                    // Sorted by folder, so a host almost always joins the group before it; the search through
                    // all groups only runs where a new top-level folder starts.
                    let at = match groups.last() {
                        Some((t, _, _)) if t == title => Some(groups.len() - 1),
                        _ => groups.iter().position(|(t, _, _)| t == title),
                    };
                    match at {
                        Some(i) => groups[i].2.push(e),
                        None => groups.push((title.to_string(), false, vec![e])),
                    }
                }
                // Unfiled hosts after the folders.
                if let Some(i) = groups.iter().position(|(t, _, _)| t == "其他主机") {
                    let g = groups.remove(i);
                    groups.push(g);
                }
                if !imported.is_empty() {
                    groups.push(("~/.ssh/config".into(), true, imported));
                }
            }
        }
        drop(order);

        let mut body = div()
            .id("home-scroll")
            .track_scroll(&self.home_scroll)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_6()
            .flex()
            .flex_col();
        if total == 0 {
            body = body.child(self.first_run(cx));
        } else if matched == 0 {
            body = body.child(
                div()
                    .pt_8()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_3()
                    .child(icon("search", 32.0, color::TEXT_TERTIARY))
                    .child(
                        div()
                            .text_color(c(color::TEXT_SECONDARY))
                            .child(format!("没有与“{f}”匹配的主机。")),
                    )
                    .child(
                        Self::button(
                            "nomatch-connect",
                            "bolt",
                            if crate::platform::IS_MAC {
                                "使用 ⌘K 连接"
                            } else {
                                "使用 Ctrl+Shift+K 连接"
                            },
                            false,
                        )
                        // The one box, starting from what was searched (it connects user@host).
                        .on_click(cx.listener(|ws, _, window, cx| {
                            let text = ws.filter.trim().to_string();
                            ws.open_palette_with(CONNECT_PLACEHOLDER, &text, window, cx)
                        })),
                    ),
            );
        }
        if list_mode && matched > 0 {
            // Dense, virtualized list (ENGINEERING_RULES §4: virtualize every list; 10k sessions stay smooth).
            let n = matched;
            // R2 #2: capped at 960 px so a wide window doesn't stretch the address column across the screen.
            let list = div()
                .flex_1()
                .min_h_0()
                .w_full()
                .max_w(px(960.0))
                .px_6()
                .pb(px(HOME_SCROLL_END))
                .pt_3()
                .flex()
                .flex_col()
                .child(
                    div()
                        .h(px(28.0))
                        .flex_none()
                        .px_2()
                        .flex()
                        .items_center()
                        .gap_3()
                        .border_b_1()
                        .border_color(c(color::SEPARATOR))
                        .text_size(px(size::UI_SECONDARY))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(c(color::TEXT_TERTIARY))
                        .child(div().w(px(size::BAND)).flex_none())
                        .child(div().w(px(244.0)).flex_none().child("名称"))
                        .child(div().flex_1().min_w_0().child("地址"))
                        .child(div().w(px(200.0)).flex_none().child("文件夹"))
                        .child(
                            div()
                                .w(px(84.0))
                                .flex_none()
                                .flex()
                                .justify_end()
                                .child("环境"),
                        ),
                )
                .child(
                    gpui::uniform_list(
                        "home-list",
                        n,
                        cx.processor(|ws, range: std::ops::Range<usize>, _window, cx| {
                            ws.home_list_rows(range, cx)
                        }),
                    )
                    .track_scroll(&self.home_list_scroll)
                    .flex_1()
                    .min_h_0(),
                );
            return self
                .home_frame(list.into_any_element(), total, focused, &f, cx)
                .into_any_element();
        }
        // DES-007 R2 #5: columns resolve to the page edge (gap 12, cards 240-340 px).
        let inner = (self.main_width(window, cx) - 48.0).max(240.0);
        let cols = ((inner + 12.0) / (264.0 + 12.0)).floor().max(1.0);
        let card_w = ((inner - 12.0 * (cols - 1.0)) / cols).clamp(240.0, 340.0);
        let cards: usize = groups.iter().map(|(_, _, g)| g.len()).sum();
        let mut key = 0usize;
        for (title, lock, entries) in groups {
            // Cards are not virtualized: never more than `HOME_CARDS_MAX` of them (the note below says so).
            if key == HOME_CARDS_MAX {
                break;
            }
            let mut grid = div().flex().flex_wrap().gap_3();
            for e in entries.iter().take(HOME_CARDS_MAX - key) {
                grid = grid.child(self.host_card(key, e, searching, card_w, cx));
                key += 1;
            }
            body = body.child(
                div()
                    .pt(px(ROW_H))
                    // A section in a scrolling column never shrinks under its cards (they would overflow it and
                    // the scroll extent would stop short of the last row).
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(Self::section_header(title, lock, &entries))
                    .child(grid),
            );
        }
        if key < cards {
            body = body.child(
                div()
                    .pt(px(ROW_H))
                    .flex_none()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_3()
                    .text_color(c(color::TEXT_SECONDARY))
                    .child(format!(
                        "显示前 {key} / {cards} 张卡片。可搜索缩小范围，或切换列表查看全部主机。"
                    ))
                    .child(
                        Self::button("home-cards-more", "list", "以列表显示", false).on_click(
                            cx.listener(|ws, _, _, cx| {
                                ws.home_list = Some(true);
                                cx.notify();
                            }),
                        ),
                    ),
            );
        }
        // ENV_COLOUR_R1 §5.6, APP_REVIEW_R1 #9: scroll room under the last row, so the status bar never clips it.
        body = body.child(div().h(px(HOME_SCROLL_END)).flex_none());

        self.home_frame(body.into_any_element(), total, focused, &f, cx)
            .into_any_element()
    }

    /// The Hosts tab around its body: title, search, view switch and actions.
    fn home_frame(
        &self,
        body: gpui::AnyElement,
        total: usize,
        focused: bool,
        f: &str,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let searching = !f.is_empty();
        let _ = searching;
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(c(color::TERMINAL))
            .child(
                div()
                    .min_h(px(56.0))
                    .mt_2()
                    .py_2()
                    .px_6()
                    .flex_none()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x_4()
                    .gap_y_2()
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap_2()
                            .flex_none()
                            .child(
                                div()
                                    .text_size(px(20.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(color::TEXT))
                                    .child("主机"),
                            )
                            .child(
                                div()
                                    .font_family(theme::MONO_FONT)
                                    .text_color(c(color::TEXT_TERTIARY))
                                    .child(total.to_string()),
                            ),
                    )
                    .child(
                        div()
                            .id("home-search")
                            .tooltip(crate::files_panel::tip(
                                "按名称、地址、用户名、文件夹或环境搜索会话",
                                &[],
                            ))
                            .on_key_down(cx.listener(Self::filter_key))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|ws, _: &MouseDownEvent, window, cx| {
                                    ws.tab_nav = false;
                                    window.focus(&ws.home_focus, cx);
                                    cx.notify();
                                }),
                            )
                            // R3 C6: at most 420 wide; a spacer then pushes the actions flush with the grid. At least
                            // wide enough for the whole placeholder (it was cut to "Search saved sessio").
                            .flex_1()
                            .min_w(px(232.0))
                            .max_w(px(420.0))
                            .h(px(32.0))
                            .px_3()
                            .flex()
                            .items_center()
                            .gap_2()
                            .rounded(px(6.0))
                            .bg(c(color::APP))
                            .border_1()
                            .border_color(c(if focused {
                                color::ACCENT
                            } else {
                                color::SEPARATOR_STRONG
                            }))
                            // R3 C5: focused automatically (tab activation) = the 1 px accent border only; the
                            // ring only when the keyboard moved focus here.
                            .when(focused && self.tab_nav, |d| {
                                d.shadow(vec![gpui::BoxShadow {
                                    color: gpui::Hsla {
                                        a: 0.35,
                                        ..c(color::ACCENT)
                                    },
                                    offset: gpui::point(px(0.0), px(0.0)),
                                    blur_radius: px(0.0),
                                    spread_radius: px(2.0),
                                    inset: false,
                                }])
                            })
                            .child(icon("search", 16.0, color::TEXT_TERTIARY))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .h_full()
                                    .child(self.home_filter.clone()),
                            )
                            .when(searching, |d| d.child(hint(&["↩"], "连接"))),
                    )
                    .child(div().flex_1().h(px(1.0)))
                    .child({
                        let list = self.home_list.unwrap_or(total > HOME_CARDS_MAX);
                        let seg = |id: &'static str,
                                   icon_name: &'static str,
                                   on: bool,
                                   value: bool,
                                   cx: &mut Context<Self>| {
                            focusable(div().id(id))
                                .size(px(28.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(size::R_MD))
                                .cursor_pointer()
                                .when(on, |d| d.bg(c(color::RAISED)).shadow(theme::elevation(1)))
                                .when(!on, |d| d.hover(|s| s.bg(c(color::HOVER))))
                                .tooltip(crate::files_panel::tip(
                                    if value {
                                        "列表视图"
                                    } else {
                                        "卡片视图"
                                    },
                                    &[],
                                ))
                                .on_click(cx.listener(move |ws, _, _, cx| {
                                    ws.home_list = Some(value);
                                    cx.notify();
                                }))
                                .child(icon(
                                    icon_name,
                                    16.0,
                                    if on {
                                        color::ACCENT
                                    } else {
                                        color::TEXT_SECONDARY
                                    },
                                ))
                        };
                        // DES-007 R2 D6: a segmented control, a recessed track with the chosen segment raised.
                        div()
                            .flex()
                            .gap(px(2.0))
                            .p(px(2.0))
                            .rounded(px(size::R_LG))
                            .bg(c(theme::segment_track()))
                            .child(seg("view-cards", "grid", !list, false, cx))
                            .child(seg("view-list", "list", list, true, cx))
                    })
                    .child(
                        Self::button_kind("home-import", "import", "导入", ButtonKind::Ghost)
                            .on_click(cx.listener(|ws, ev: &gpui::ClickEvent, _, cx| {
                                let at = ev.position() + gpui::point(px(-120.0), px(18.0));
                                ws.open_menu(MenuTarget::Import, at, cx)
                            })),
                    )
                    // R3 C1: one noun for the object, "session" (the page keeps "Hosts" as a place name).
                    .child(Self::button("home-new", "plus", "新建会话", true).on_click(
                        cx.listener(|ws, _, window, cx| {
                            ws.open_editor(None, Vec::new(), window, cx)
                        }),
                    )),
            )
            .child(body)
    }

    /// Hosts in list order: saved sessions by folder then name, then ~/.ssh/config, filtered by the search.
    /// Rebuilt only when the store, the imports or the filter changed; a frame reads the stored rows.
    fn home_order(&self) -> std::cell::Ref<'_, crate::host_index::HomeOrder> {
        let key = (
            self.store.as_ref().map_or(0, |s| s.revision()),
            self.tree.imported_gen,
        );
        self.home_order.borrow_mut().refresh(
            key,
            &self.filter,
            self.saved_entries(),
            &self.imported,
        );
        self.home_order.borrow()
    }

    fn home_list_rows(
        &self,
        range: std::ops::Range<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        // Only the rows on screen are cloned.
        let visible: Vec<(usize, Entry)> = {
            use crate::host_index::HomeRow;
            let order = self.home_order();
            let saved = self.saved_entries();
            range
                .filter_map(|i| {
                    let e = match order.row(i)? {
                        HomeRow::Saved(s) => saved.get(s as usize)?,
                        HomeRow::Imported(m) => self.imported.get(m as usize)?,
                    };
                    Some((i, e.clone()))
                })
                .collect()
        };
        visible
            .into_iter()
            .map(|(i, e)| {
                let selected = self.selected.as_deref() == Some(e.id.as_str());
                let open = self.is_open(&e.id);
                let (e1, id2) = (e.clone(), e.id.clone());
                focusable(div().id(("home-row", i)))
                    .w_full()
                    .h(px(32.0))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_3()
                    .rounded(px(size::R_MD))
                    .cursor_pointer()
                    .when(selected, |d| d.bg(c(color::SELECTED)))
                    .when(!selected, |d| d.hover(|s| s.bg(c(color::HOVER))))
                    // Same rule as the cards (owner decision D2): click selects, double-click / Enter connects.
                    .on_click(cx.listener(move |ws, ev: &gpui::ClickEvent, window, cx| {
                        ws.selected = Some(e1.id.clone());
                        if matches!(ev, gpui::ClickEvent::Keyboard(_)) || ev.click_count() >= 2 {
                            ws.open_entry(&e1, ev.modifiers().shift, window, cx);
                        } else {
                            window.focus(&ws.home_focus, cx);
                        }
                        cx.notify();
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |ws, ev: &MouseDownEvent, _, cx| {
                            ws.selected = Some(id2.clone());
                            ws.open_menu(MenuTarget::Session(id2.clone()), ev.position, cx)
                        }),
                    )
                    // Always reserve the band slot so rows with and without an environment line up. A solid 3 px
                    // edge for PROD rows only, like the cards (ENV_COLOUR_R1 §3).
                    .child(
                        div()
                            .w(px(size::BAND))
                            .h(px(20.0))
                            .flex_none()
                            .rounded(px(1.0))
                            .when_some(card_edge(e.environment.as_deref()), |d, col| d.bg(c(col))),
                    )
                    .child(
                        div()
                            .w(px(244.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap_2()
                            .overflow_hidden()
                            // Every list row has its glyph (R1 §3.3: a column with holes reads as missing data).
                            .child(icon(kind_icon(e.kind), 16.0, color::TEXT_TERTIARY))
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(c(color::TEXT))
                                    .child(e.name.clone()),
                            )
                            .when(open, |d| d.child(open_mark())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(hop_chain(&e.label(), e.jump.as_deref())),
                    )
                    .child(
                        div()
                            .w(px(200.0))
                            .flex_none()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(size::UI_SECONDARY))
                            .text_color(c(color::TEXT_SECONDARY))
                            .child(if e.origin == myxterm_sessions::Origin::Saved {
                                e.folder.join(" / ")
                            } else {
                                "~/.ssh/config".to_string()
                            }),
                    )
                    .child(
                        div()
                            .w(px(84.0))
                            .flex_none()
                            .flex()
                            .justify_end()
                            .children(env_marker(e.environment.as_deref())),
                    )
                    .into_any_element()
            })
            .collect()
    }
}

impl Workspace {
    /// Opens the session editor: `id` = edit that session (an `~/.ssh/config` host opens as a new copy, since
    /// that file is read-only to MyXterm); `None` = new session in `folder`.
    fn open_editor(
        &mut self,
        id: Option<String>,
        folder: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.menu = None;
        if self.store.is_none() {
            self.banner = Some("已保存的会话不可用，无法创建或编辑会话。".into());
            cx.notify();
            return;
        }
        let entry = id
            .as_deref()
            .and_then(|id| self.entry_by_id(id))
            .cloned()
            .map(|mut e| {
                if e.origin != myxterm_sessions::Origin::Saved {
                    e.id = String::new();
                }
                e
            });
        let folders = self.store.as_ref().map(|s| s.folders()).unwrap_or_default();
        // Saved SSH sessions that can carry an RDP/VNC tunnel (SESS-111).
        let ssh_hosts: Vec<(String, String)> = self
            .store
            .as_ref()
            .map(|s| s.entries())
            .unwrap_or_default()
            .iter()
            .filter(|e| e.kind == Kind::Ssh)
            .map(|e| (e.id.clone(), e.name.clone()))
            .collect();
        let log_settings = self.log_settings.clone();
        let editor = cx.new(|cx| {
            let creds = crate::credentials_view::labels();
            let mut ed = SessionEditor::new(entry.as_ref(), folder, folders, creds, window, cx);
            ed.set_tunnel_hosts(ssh_hosts);
            ed.set_app_log(log_settings);
            if entry.as_ref().is_some_and(|e| e.id.is_empty()) {
                ed.mark_new();
            }
            ed
        });
        let sub = cx.subscribe_in(
            &editor,
            window,
            |ws, _, ev: &EditorEvent, window, cx| match ev {
                EditorEvent::Cancel => ws.close_editor(window, cx),
                EditorEvent::CredentialsChanged => ws.credentials_changed(cx),
                EditorEvent::Save { entry, connect } => {
                    let entry = (**entry).clone();
                    let Some(store) = ws.store.as_mut() else {
                        return;
                    };
                    let result = if entry.id.is_empty() {
                        store.add(entry.clone())
                    } else {
                        store.update(entry.clone()).map(|_| entry.id.clone())
                    };
                    match result {
                        Ok(id) => {
                            ws.selected = Some(id.clone());
                            if entry.credential.is_some() {
                                // "used by N sessions" on the sign-in cards stays right.
                                ws.credential_usage();
                            }
                            ws.close_editor(window, cx);
                            if *connect && let Some(e) = ws.entry_by_id(&id).cloned() {
                                ws.open_entry(&e, false, window, cx);
                            }
                        }
                        Err(e) => {
                            ws.banner = Some(format!("无法保存会话：{e}"));
                            cx.notify();
                        }
                    }
                }
            },
        );
        self._subs.push(sub);
        self.editor = Some(editor);
        cx.notify();
    }

    fn toggle_favorite(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(store) = self.store.as_mut()
            && let Some(mut e) = store.get(id).cloned()
        {
            e.favorite = !e.favorite;
            if let Err(err) = store.update(e) {
                self.banner = Some(format!("无法更新会话：{err}"));
            }
        }
        cx.notify();
    }

    fn close_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor = None;
        self.activate(self.active, window, cx);
    }

    /// The banner (DES-007 §5.10): Info is a quiet neutral bar; Warn ("couldn't…", "can't…", "failed…") is a
    /// tint with a glyph. Both can be dismissed; neither shouts.
    /// `data`: the start-up notice about the app's own files ([`Workspace::data_notice`]), else the banner.
    fn banner_bar(&self, text: String, data: bool, cx: &mut Context<Self>) -> impl IntoElement {
        // Banners are warnings only; confirmations are toasts (typed at the call site, DES-007 R2).
        let warn = true;
        div()
            // The data notice wraps (it names a file to look at); other banners are one line.
            .map(|d| {
                if data {
                    d.min_h(px(30.0)).py_1()
                } else {
                    d.h(px(30.0))
                }
            })
            .flex_none()
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .text_size(px(size::UI_SECONDARY))
            .border_b_1()
            .border_color(c(color::SEPARATOR))
            .map(|d| {
                if warn {
                    d.bg(theme::tint(color::WARN)).text_color(c(color::TEXT))
                } else {
                    d.bg(c(color::SURFACE)).text_color(c(color::TEXT_SECONDARY))
                }
            })
            .child(icon(
                if warn { "warning" } else { "info" },
                14.0,
                if warn {
                    color::WARN
                } else {
                    color::TEXT_TERTIARY
                },
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .when(!data, |d| d.overflow_hidden().text_ellipsis())
                    .child(text),
            )
            .child(
                focusable(div().id(if data {
                    "data-notice-close"
                } else {
                    "banner-close"
                }))
                .size(px(22.0))
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .rounded(px(size::R_SM))
                .cursor_pointer()
                .hover(|s| s.bg(c(color::HOVER)))
                .tooltip(crate::files_panel::tip("关闭提示", &[]))
                .on_click(cx.listener(move |ws, _, window, cx| {
                    if data {
                        ws.data_notice = None;
                    } else {
                        ws.banner = None;
                    }
                    ws.refocus_active(window, cx);
                    cx.notify();
                }))
                .child(icon("close", 12.0, color::TEXT_TERTIARY)),
            )
    }

    /// "MyXterm closed unexpectedly" (REG-015): a quiet bar on the start after a crash, with the report's place and
    /// a button that shows it in the file manager. Nothing is sent anywhere; dismissing it is the end of it.
    fn crash_bar(&self, report: std::path::PathBuf, cx: &mut Context<Self>) -> impl IntoElement {
        let text = crash_text(&report);
        div()
            .min_h(px(30.0))
            .py_1()
            .flex_none()
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .text_size(px(size::UI_SECONDARY))
            .border_b_1()
            .border_color(c(color::SEPARATOR))
            .bg(c(color::SURFACE))
            .text_color(c(color::TEXT))
            .child(icon("info", 14.0, color::TEXT_SECONDARY))
            .child(div().flex_1().min_w_0().child(text))
            .child(
                Self::button_kind("crash-show", "", "查看报告", ButtonKind::Secondary)
                    .h(px(22.0))
                    .on_click(cx.listener(move |_, _, _, cx| cx.reveal_path(&report))),
            )
            .child(
                focusable(div().id("crash-close"))
                    .size(px(22.0))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded(px(size::R_SM))
                    .cursor_pointer()
                    .hover(|s| s.bg(c(color::HOVER)))
                    .tooltip(crate::files_panel::tip("关闭提示", &[]))
                    .on_click(cx.listener(|ws, _, window, cx| {
                        ws.crash_notice = None;
                        ws.refocus_active(window, cx);
                        cx.notify();
                    }))
                    .child(icon("close", 12.0, color::TEXT_TERTIARY)),
            )
    }

    /// Asks before quitting when sessions are live (same guard as closing tabs), or when tunnels, transfers or file
    /// operations are running (BUG-064: they used to stop without a question). True: nothing live, go ahead.
    fn request_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let all: Vec<usize> = (0..self.tabs.len()).collect();
        if !self.close_asks(&all, cx) && self.quit_work(cx).is_empty() {
            return true;
        }
        let tabs: Vec<usize> = all
            .into_iter()
            .filter(|&i| !matches!(self.tabs[i], Tab::Home))
            .collect();
        self.menu = None;
        self.pending_disconnect = false;
        self.pending_pane = None;
        self.pending_quit = true;
        self.pending_close = Some(self.keys_of(&tabs));
        self.close_on_confirm = false;
        window.focus(&self.close_focus, cx);
        cx.notify();
        false
    }

    /// What quitting (or restarting for an update) stops besides the tabs' sessions: running tunnels (the Tunnels
    /// tab's and the RDP/VNC "via SSH" ones), and transfers and file operations in flight on any connection.
    pub(super) fn quit_work(&self, cx: &App) -> crate::close_sheet::Sharing {
        let mut w = crate::close_sheet::Sharing {
            tunnels: self
                .tunnels
                .as_ref()
                .map_or(0, |t| t.read(cx).running_count())
                + self
                    .desktops
                    .as_ref()
                    .map_or(0, |d| d.read(cx).tunnel_count()),
            ..Default::default()
        };
        let mut seen: Vec<gpui::EntityId> = Vec::new();
        let conns = self.tabs.iter().flat_map(|t| -> Vec<Entity<FileConn>> {
            match t {
                Tab::Terminal(tt) => tt.panes.iter().filter_map(|p| p.conn.clone()).collect(),
                Tab::Commander(v) => vec![v.read(cx).connection().clone()],
                _ => Vec::new(),
            }
        });
        for conn in conns {
            if seen.contains(&conn.entity_id()) {
                continue;
            }
            seen.push(conn.entity_id());
            let c = conn.read(cx);
            w.transfers += c.transfers.active.len();
            w.operations += c.ops_in_flight();
        }
        w
    }

    /// Starts the log of `view` with the app settings and the saved session's own settings over them (the one
    /// resolution path, SESSION_LOGGING_R1 M7); a refusal is a warning banner.
    fn start_pane_log(
        &mut self,
        view: &Entity<TerminalView>,
        session: Option<&str>,
        forced: bool,
        cx: &mut Context<Self>,
    ) {
        let entry = session.and_then(|id| self.entry_by_id(id)).cloned();
        let settings = crate::session_log::effective(
            &self.log_settings,
            entry.as_ref().map(|e| &e.log),
            forced,
        )
        .settings;
        let r = view.update(cx, |v, cx| {
            let names = crate::session_log::names_for(v.identity(), entry.as_ref(), v.title());
            v.start_logging(&settings, names, forced, cx)
        });
        if let Err(e) = r {
            self.banner = Some(e);
            cx.notify();
        }
    }

    /// Pane → Start or stop logging, for the focused pane of the active tab.
    fn toggle_logging(&mut self, cx: &mut Context<Self>) {
        let Some(Tab::Terminal(t)) = self.tabs.get(self.active) else {
            self.banner = Some("请先打开终端标签页，再开始记录日志。".into());
            cx.notify();
            return;
        };
        let (view, session) = (t.pane().view.clone(), t.pane().session.clone());
        if view.read(cx).log_state().is_some() {
            if let Err(e) = view.update(cx, |v, cx| v.stop_logging(cx)) {
                self.banner = Some(e);
            } else {
                self.info = Some("已停止记录日志。".into());
            }
            cx.notify();
            return;
        }
        let prod = self.session_is_prod(session.as_deref());
        let forced = crate::session_log::LogPolicy::current().forces(prod);
        self.start_pane_log(&view, session.as_deref(), forced, cx);
    }

    /// Edit → Save output to file… / as HTML…, palette → Save visible screen…: the focused pane of the active tab.
    fn save_output(
        &mut self,
        scope: myxterm_terminal::export::Scope,
        html: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(Tab::Terminal(t)) = self.tabs.get(self.active) else {
            self.banner = Some("请先打开终端标签页，再保存输出。".into());
            cx.notify();
            return;
        };
        let view = t.pane().view.clone();
        let folder = self.log_settings.base_root().ok();
        view.update(cx, |v, cx| v.save_output(scope, html, folder, cx));
    }

    fn tell_log(&mut self, t: crate::session_log::Tell, cx: &mut Context<Self>) {
        match t {
            crate::session_log::Tell::Warn(m) => self.banner = Some(m),
            crate::session_log::Tell::Info(m) => self.info = Some(m),
        }
        cx.notify();
    }

    fn save_settings(&mut self) {
        let s = crate::app_settings::Settings {
            theme: self.theme_choice,
            command_bar_pinned: self.bar_pinned,
            command_bar_labels: self.bar_labels,
            files_auto_open: self.files_auto,
            files_seen: self.files_seen.clone(),
            highlight_output: self.highlight,
            highlight_rich: self.highlight_rich,
            copy_on_select: self.copy_on_select,
            mouse_paste: self.mouse_paste,
            recent: self.recent.clone(),
            logging: self.log_settings.clone(),
            collapsed_folders: self.tree.collapsed_for_settings(),
            lock_arrangement: self.tree.locked,
            rdp_client: self.rdp_client,
            rdp_clipboard: self.rdp_clipboard,
            restore_last_session: self.restore_last,
            option_as_meta: self.option_as_meta,
            connect_restored: self.connect_restored,
            open_many_cold: self.open_many_cold,
        };
        if let Err(e) = crate::app_settings::save(&s) {
            self.banner = Some(format!("无法保存设置：{e}"));
        }
    }

    /// Why a command can't run right now (greyed in the menus with this as the tooltip), or `None`.
    fn command_blocked(&self, id: &str, cx: &App) -> Option<&'static str> {
        let term = match self.tabs.get(self.active) {
            Some(Tab::Terminal(t)) => Some(t),
            _ => None,
        };
        match id {
            "a-reconnect"
                if term
                    .is_none_or(|t| !t.panes.iter().any(|p| p.view.read(cx).link().is_down())) =>
            {
                Some("此标签页没有已断开的连接")
            }
            "a-split-r" | "a-split-d" | "a-find" | "a-clear" | "a-zoom-in" | "a-zoom-out"
            | "a-zoom-0" | "a-log" | "a-notes"
                if term.is_none() =>
            {
                if matches!(self.tabs.get(self.active), Some(Tab::Cold(_))) {
                    Some("此标签页尚未连接")
                } else {
                    Some("需要终端标签页")
                }
            }
            "a-connect-cold" if self.cold_summary(cx).eligible.is_empty() => {
                Some("没有可批量连接的待连接标签页")
            }
            "a-save-template" if self.snapshot(false, cx).tabs.is_empty() => {
                Some("没有可保存的会话标签页")
            }
            "a-xquartz" if !crate::platform::IS_MAC => Some("XQuartz 仅适用于 macOS"),
            "a-xquartz" if term.is_none() => Some("需要终端标签页"),
            "a-layout" | "a-size-eq" | "a-next" | "a-prev" | "a-multi"
                if term.is_none_or(|t| t.panes.len() < 2) =>
            {
                Some("需要已分屏的终端标签页（至少两个窗格）")
            }
            "a-edit" | "a-dup" | "a-actions"
                if self.selected.as_deref().is_none_or(|s| s == "local") =>
            {
                Some("请先选择已保存的会话")
            }
            // APP_REVIEW_R1 #11: Files needs a focused SSH pane; an open panel can still be closed.
            "a-files" if self.focused_ssh_target(cx).is_none() && !self.dock_visible(cx) => {
                Some(command_bar::FILES_NEEDS_SSH)
            }
            _ => None,
        }
    }

    /// Check mark for toggle commands in the menus.
    fn command_checked(&self, id: &str, cx: &App) -> bool {
        use crate::app_settings::ThemeChoice as T;
        match id {
            "a-sidebar" => self.sidebar_open,
            "a-files" => self.dock_visible(cx),
            "a-files-auto" => self.files_auto,
            "a-bar-pin" => self.bar_pinned,
            "a-bar-labels" => self.bar_labels,
            "a-multi" => {
                matches!(self.tabs.get(self.active), Some(Tab::Terminal(t)) if t.broadcast)
            }
            "a-log" => matches!(self.tabs.get(self.active),
                Some(Tab::Terminal(t)) if t.pane().view.read(cx).log_state().is_some()),
            "a-theme-system" => self.theme_choice == T::System,
            "a-theme-dark" => self.theme_choice == T::Dark,
            "a-theme-light" => self.theme_choice == T::Light,
            "a-theme-hc" => self.theme_choice == T::HighContrast,
            _ => false,
        }
    }

    fn open_menu(
        &mut self,
        target: MenuTarget,
        at: gpui::Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.menu_password = match &target {
            MenuTarget::Session(id) => self.session_password(id).map(|_| id.clone()),
            _ => None,
        };
        self.menu = Some(ContextMenu { target, at });
        cx.notify();
    }

    /// The stored login password saved session `id` signs in with: (credential id, label). Reads the credential
    /// index only (no secret, no keychain).
    pub(super) fn session_password(&self, id: &str) -> Option<(String, String)> {
        let e = self
            .entry_by_id(id)
            .filter(|e| e.origin == myxterm_sessions::Origin::Saved)?;
        let cred = e.credential.clone()?;
        let label = crate::password_change::stored_password(&cred)?;
        Some((cred, label))
    }

    /// "Change saved password…" for saved session `id`: the editor's two masked fields in a small sheet, for the
    /// session's own credential (the same id, so every session using it gets the new password).
    pub(super) fn open_password_sheet(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.menu = None;
        let Some((cred, label)) = self.session_password(id) else {
            self.banner = Some("此会话没有可修改的已保存密码，或密码由密码管理器保存。".into());
            cx.notify();
            return;
        };
        let name = self
            .entry_by_id(id)
            .map(|e| e.name.clone())
            .unwrap_or_default();
        let shared = self.credential_usage().get(&cred).copied().unwrap_or(0);
        let ret = window.focused(cx).filter(|h| *h != self.menu_focus);
        let sheet = cx.new(|cx| {
            crate::password_change::PasswordSheet::new(cred, label, name, shared, window, cx)
        });
        let sub = cx.subscribe_in(
            &sheet,
            window,
            |ws, _, ev: &crate::password_change::SheetEvent, window, cx| {
                if let crate::password_change::SheetEvent::Saved { info } = ev {
                    ws.info = Some(info.clone());
                    // The Credentials tab (REJECTED plate) and the pickers re-read the index.
                    ws.credentials_changed(cx);
                }
                if let Some((_, ret)) = ws.pw_sheet.take() {
                    match ret {
                        Some(f) => window.focus(&f, cx),
                        None => ws.refocus_active(window, cx),
                    }
                }
                cx.notify();
            },
        );
        self._subs.push(sub);
        self.pw_sheet = Some((sheet, ret));
        cx.notify();
    }

    /// One menu row (DES-007 §5.8, R3 M1): a 16 px icon column that is always reserved (empty unless the icon
    /// distinguishes, or holds the check of a toggle), the label, then the shortcut as keycaps at the right
    /// (`shortcut_caps`, appended by the caller). Danger rows in `PROD_TEXT`.
    fn menu_item(
        id: &'static str,
        icon_name: &'static str,
        label: String,
        danger: bool,
    ) -> gpui::Stateful<gpui::Div> {
        let icon_col = if icon_name == "check" {
            color::ACCENT
        } else if danger {
            color::PROD_TEXT
        } else {
            color::TEXT_TERTIARY
        };
        focusable(div().id(id))
            .h(px(28.0))
            .px_2()
            .mx_1()
            .flex()
            .items_center()
            .gap_2()
            .rounded(px(size::R_MD))
            .cursor_pointer()
            .text_size(px(size::UI_TEXT))
            .text_color(c(if danger {
                color::PROD_TEXT
            } else {
                color::TEXT
            }))
            .hover(|s| s.bg(c(color::HOVER)))
            .child(div().w(px(16.0)).flex_none().flex().justify_center().when(
                !icon_name.is_empty(),
                |d| {
                    d.child(icon(
                        icon_name,
                        if icon_name == "check" { 14.0 } else { 16.0 },
                        icon_col,
                    ))
                },
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(label),
            )
    }

    /// A menu row's shortcut, right-aligned keycaps.
    fn menu_shortcut(s: &'static str) -> gpui::Div {
        shortcut_caps(s).pl_4()
    }

    fn context_menu(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let m = self.menu.as_ref()?;
        // The tab and strip menus own the keyboard (TAB_MENU_R1 M3); the others keep their row-focus model.
        let owns_keys = matches!(m.target, MenuTarget::Tab(_) | MenuTarget::Strip);
        // DES-007 §5.8 / R3 M1: as wide as its rows, 200 to 320 px.
        let mut items = div()
            .min_w(px(200.0))
            .max_w(px(320.0))
            .p_1()
            .bg(c(color::RAISED))
            .border_1()
            .border_color(c(color::BORDER))
            .rounded(px(size::R_LG))
            .shadow(theme::elevation(2))
            .flex()
            .flex_col()
            // Clicks on the menu must never reach the card or row underneath (it would connect).
            .occlude()
            .when(owns_keys, |d| {
                // Key bindings run before key listeners: Tab and Shift+F10 must not move focus out of the open
                // menu or open another one. Tab walks the rows, like the arrows.
                d.track_focus(&self.menu_focus)
                    .on_action(
                        cx.listener(|ws, _: &FocusNextControl, _, cx| ws.step_menu_cursor(1, cx)),
                    )
                    .on_action(
                        cx.listener(|ws, _: &FocusPrevControl, _, cx| ws.step_menu_cursor(-1, cx)),
                    )
                    .on_action(cx.listener(|_, _: &SessionActions, _, _| {}))
            })
            .on_mouse_down_out(cx.listener(move |ws, _, window, cx| {
                if owns_keys {
                    // Focus goes back first; the click's own target then takes it if it is focusable.
                    return ws.dismiss_tab_menu(window, cx);
                }
                ws.menu = None;
                cx.notify();
            }))
            .on_key_down(cx.listener(move |ws, ev: &KeyDownEvent, window, cx| {
                if owns_keys {
                    return ws.tab_menu_key(ev, window, cx);
                }
                match ev.keystroke.key.as_str() {
                    "down" => window.focus_next(cx),
                    "up" => window.focus_prev(cx),
                    "escape" => {
                        ws.menu = None;
                        ws.bar_peek = false;
                        ws.refocus_active(window, cx);
                        cx.notify();
                    }
                    _ => return,
                }
                cx.stop_propagation();
            }));
        let sep = || div().h(px(1.0)).my_1().bg(c(color::SEPARATOR));
        match &m.target {
            MenuTarget::Session(id) => {
                let e = self.entry_by_id(id)?.clone();
                let read_only = e.origin != myxterm_sessions::Origin::Saved;
                let (e1, e2, e3) = (e.clone(), e.clone(), e.clone());
                // SESS-102: right-click inside a multi-selection offers the whole selection first.
                if let Some(n) = self.selection_size_with(id) {
                    items = items
                        .child(
                            sidebar_tree::with_access_key(
                                Self::menu_item(
                                    "m-open-sel",
                                    "",
                                    format!("打开所选 {n} 项"),
                                    false,
                                ),
                                "o",
                            )
                            .on_click(cx.listener(
                                move |ws, _, window, cx| {
                                    ws.menu = None;
                                    ws.open_tree_selection(window, cx);
                                },
                            )),
                        )
                        .child(sep());
                }
                items = items
                    .child(
                        sidebar_tree::with_access_key(
                            Self::menu_item("m-connect", "", "连接".into(), false),
                            "c",
                        )
                        .on_click(cx.listener(move |ws, _, window, cx| {
                            ws.menu = None;
                            ws.open_entry(&e1, false, window, cx);
                        })),
                    )
                    .child(
                        sidebar_tree::with_access_key(
                            Self::menu_item("m-new-tab", "", "在新标签页中连接".into(), false),
                            "t",
                        )
                        .on_click(cx.listener(move |ws, _, window, cx| {
                            ws.menu = None;
                            ws.open_entry(&e2, true, window, cx);
                        })),
                    )
                    .child(sep())
                    .child(
                        sidebar_tree::with_access_key(
                            Self::menu_item(
                                "m-edit",
                                "",
                                if read_only {
                                    "复制到已保存的会话…".into()
                                } else {
                                    "编辑…".into()
                                },
                                false,
                            ),
                            "e",
                        )
                        .on_click({
                            let id = id.clone();
                            cx.listener(move |ws, _, window, cx| {
                                ws.open_editor(Some(id.clone()), Vec::new(), window, cx)
                            })
                        }),
                    );
                // Only for a saved session with a stored login password (read when the menu opened).
                if !read_only && self.menu_password.as_deref() == Some(id.as_str()) {
                    items = items.child(
                        sidebar_tree::with_access_key(
                            Self::menu_item(
                                "m-change-password",
                                "",
                                "修改已保存的密码…".into(),
                                false,
                            ),
                            "p",
                        )
                        .on_click({
                            let id = id.clone();
                            cx.listener(move |ws, _, window, cx| {
                                ws.open_password_sheet(&id, window, cx)
                            })
                        }),
                    );
                }
                if e.kind == Kind::Ssh {
                    items = items.child(
                        Self::menu_item("m-copy", "", "复制为 ssh 命令".into(), false).on_click(
                            cx.listener(move |ws, _, _, cx| {
                                match target_of(&e3) {
                                    Ok(t) => {
                                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                            connect::display_command(&t),
                                        ))
                                    }
                                    Err(m) => ws.banner = Some(format!("无法复制 ssh 命令：{m}")),
                                }
                                ws.menu = None;
                                cx.notify();
                            }),
                        ),
                    );
                }
                if !read_only {
                    let (id1, id2, id3, id4, id5) =
                        (id.clone(), id.clone(), id.clone(), id.clone(), id.clone());
                    let fav = e.favorite;
                    items = items.child(
                        Self::menu_item(
                            "m-fav",
                            "",
                            if fav {
                                "取消收藏".into()
                            } else {
                                "添加到收藏".into()
                            },
                            false,
                        )
                        .on_click(cx.listener(move |ws, _, _, cx| {
                            ws.menu = None;
                            ws.toggle_favorite(&id3, cx);
                        })),
                    );
                    items = items
                        .child(
                            Self::menu_item("m-dup", "", "复制会话".into(), false).on_click(
                                cx.listener(move |ws, _, _, cx| {
                                    ws.menu = None;
                                    if let Some(store) = ws.store.as_mut() {
                                        match store.duplicate(&id1) {
                                            Ok(Some(new)) => ws.selected = Some(new),
                                            Ok(None) => {}
                                            Err(e) => ws.banner = Some(format!("无法复制：{e}")),
                                        }
                                    }
                                    cx.notify();
                                }),
                            ),
                        )
                        .child(sep())
                        .child(match self.tree_lock_reason() {
                            Some(why) => sidebar_tree::menu_disabled(
                                "m-rename",
                                "gear",
                                "重命名".into(),
                                why,
                            ),
                            None => sidebar_tree::with_access_key(
                                Self::menu_item("m-rename", "", "重命名".into(), false),
                                "r",
                            )
                            .on_click(cx.listener(move |ws, _, window, cx| {
                                ws.session_menu_key(&id4, "r", window, cx);
                            }))
                            .into_any_element(),
                        })
                        .child(match self.tree_lock_reason() {
                            Some(why) => sidebar_tree::menu_disabled(
                                "m-move",
                                "arrow-right",
                                "移动到…".into(),
                                why,
                            ),
                            None => sidebar_tree::with_access_key(
                                Self::menu_item("m-move", "arrow-right", "移动到…".into(), false),
                                "m",
                            )
                            .on_click(cx.listener(move |ws, _, window, cx| {
                                ws.session_menu_key(&id5, "m", window, cx);
                            }))
                            .into_any_element(),
                        })
                        .child(match self.tree_lock_reason() {
                            Some(why) => sidebar_tree::menu_disabled(
                                "m-delete",
                                "trash",
                                "删除…".into(),
                                why,
                            ),
                            None => sidebar_tree::with_access_key(
                                Self::menu_item("m-delete", "trash", "删除…".into(), true),
                                "d",
                            )
                            .on_click(cx.listener(move |ws, _, window, cx| {
                                ws.session_menu_key(&id2, "d", window, cx);
                            }))
                            .into_any_element(),
                        });
                }
            }
            MenuTarget::Tab(_) | MenuTarget::Strip => {
                items = self.tab_menu_items(items, &m.target, cx);
            }
            MenuTarget::Menu(which) => {
                let which = *which;
                let name = crate::palette::MENUS.get(which).copied().unwrap_or("");
                // Pane-scoped commands act on the focused pane: say which one (DES-006 Q7).
                if name == "窗格"
                    && let Some(Tab::Terminal(t)) = self.tabs.get(self.active)
                {
                    items = items.child(
                        div()
                            .px_3()
                            .pt_1()
                            .pb_1()
                            .text_size(px(size::CAPTION))
                            .text_color(c(color::TEXT_TERTIARY))
                            .child(format!("窗格：{}", t.pane().view.read(cx).title())),
                    );
                }
                for cmd in crate::palette::commands()
                    .into_iter()
                    .filter(|c| c.section == name && c.menu)
                {
                    let action = cmd.action;
                    let checked = self.command_checked(cmd.id, cx);
                    // DES-007 §5.8: the check sits in the left column; a command that can't run now is greyed and
                    // says why instead of silently doing nothing.
                    let blocked = self.command_blocked(cmd.id, cx);
                    // R3 M1: icons only where they distinguish; in a command menu that is the check of a toggle.
                    let row = Self::menu_item(
                        cmd.id,
                        if checked { "check" } else { "" },
                        cmd.label.into(),
                        false,
                    )
                    .child(Self::menu_shortcut(cmd.shortcut));
                    items = items.child(match blocked {
                        Some(why) => row
                            .opacity(0.45)
                            .cursor_default()
                            .tooltip(crate::files_panel::tip(why, &[])),
                        None => row.on_click(cx.listener(move |ws, _, window, cx| {
                            ws.menu = None;
                            ws.bar_peek = false;
                            ws.refocus_active(window, cx);
                            window.dispatch_action(action(), cx);
                            cx.notify();
                        })),
                    });
                }
            }
            MenuTarget::Overflow(from) => {
                let cmds = crate::palette::commands();
                for id in self.overflow_items(*from) {
                    let Some(cmd) = cmds.iter().find(|c| c.id == id) else {
                        continue;
                    };
                    let action = cmd.action;
                    items = items.child(
                        // The bar's own icons: they are what the hidden buttons looked like.
                        Self::menu_item(cmd.id, cmd.icon, cmd.label.into(), false)
                            .child(Self::menu_shortcut(cmd.shortcut))
                            .on_click(cx.listener(move |ws, _, window, cx| {
                                ws.menu = None;
                                ws.bar_peek = false;
                                ws.refocus_active(window, cx);
                                window.dispatch_action(action(), cx);
                                cx.notify();
                            })),
                    );
                }
            }
            MenuTarget::Theme => {
                // DES-007 §7 #7: "Appearance", real icons, the check in the left column.
                items = items.child(
                    div()
                        .px_2()
                        .h(px(24.0))
                        .flex()
                        .items_center()
                        .text_size(px(size::UI_SECONDARY))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(c(color::TEXT_TERTIARY))
                        .child("外观"),
                );
                for (id, ic, label) in [
                    ("a-theme-system", "monitor", "跟随系统"),
                    ("a-theme-dark", "moon", "深色"),
                    ("a-theme-light", "sun", "浅色"),
                    ("a-theme-hc", "contrast", "高对比度"),
                ] {
                    let Some(cmd) = crate::palette::commands().into_iter().find(|c| c.id == id)
                    else {
                        continue;
                    };
                    let action = cmd.action;
                    let checked = self.command_checked(id, cx);
                    items = items.child(
                        focusable(div().id(id))
                            .h(px(28.0))
                            .px_2()
                            .mx_1()
                            .flex()
                            .items_center()
                            .gap_2()
                            .rounded(px(size::R_MD))
                            .cursor_pointer()
                            .text_size(px(size::UI_TEXT))
                            .text_color(c(color::TEXT))
                            .hover(|s| s.bg(c(color::HOVER)))
                            .child(
                                div()
                                    .w(px(16.0))
                                    .flex_none()
                                    .flex()
                                    .justify_center()
                                    .when(checked, |d| d.child(icon("check", 14.0, color::ACCENT))),
                            )
                            .child(icon(ic, 16.0, color::TEXT_TERTIARY))
                            .child(label)
                            .on_click(cx.listener(move |ws, _, window, cx| {
                                ws.menu = None;
                                ws.bar_peek = false;
                                ws.refocus_active(window, cx);
                                window.dispatch_action(action(), cx);
                                cx.notify();
                            })),
                    );
                }
            }
            MenuTarget::Menus => {
                let at = m.at;
                for (i, name) in crate::palette::MENUS.iter().enumerate() {
                    items = items.child(
                        Self::menu_item(MENU_IDS[i], "", (*name).into(), false)
                            .child(icon("chevron-right", 12.0, color::TEXT_TERTIARY))
                            .on_click(cx.listener(move |ws, _, _, cx| {
                                ws.open_menu(MenuTarget::Menu(i), at, cx)
                            })),
                    );
                }
            }
            MenuTarget::Import => {
                items = items
                    .child(
                        Self::menu_item("i-moba", "", "MobaXterm (.mxtsessions)…".into(), false)
                            .on_click(cx.listener(|ws, _, window, cx| {
                                ws.import_sessions(ImportSource::MobaXterm, window, cx)
                            })),
                    )
                    .child(
                        Self::menu_item("i-putty", "", "PuTTY (.reg or folder)…".into(), false)
                            .on_click(cx.listener(|ws, _, window, cx| {
                                ws.import_sessions(ImportSource::Putty, window, cx)
                            })),
                    )
                    .child(
                        Self::menu_item("i-crt", "", "SecureCRT (XML or folder)…".into(), false)
                            .on_click(cx.listener(|ws, _, window, cx| {
                                ws.import_sessions(ImportSource::SecureCrt, window, cx)
                            })),
                    )
                    .child(
                        div()
                            .px_3()
                            .py_1()
                            .text_size(px(size::CAPTION))
                            .text_color(c(color::TEXT_TERTIARY))
                            .child("不会导入密码。"),
                    );
            }
            MenuTarget::Folder(path) => {
                items = self.folder_menu_items(items, path, cx);
            }
        }
        Some(
            gpui::deferred(
                gpui::anchored()
                    .position(m.at)
                    .snap_to_window()
                    .child(items),
            )
            .with_priority(1),
        )
    }
}

impl Workspace {
    /// Renders a terminal tab's panes in its layout. The focused pane gets an accent outline when split; with
    /// multi-input on, every pane gets a broadcast-colour outline and a MULTI-INPUT badge (never the staging amber) so it is impossible to miss.
    fn panes_view(&self, t: &TermTab, cx: &mut Context<Self>) -> gpui::AnyElement {
        let n = t.panes.len();
        if n == 1 && !t.broadcast {
            return t.panes[0].view.clone().into_any_element();
        }
        let cols = t.cols();
        let mut cell =
            |frame: gpui::Stateful<gpui::Div>, i: usize, cx: &mut Context<Self>| {
                let p = &t.panes[i];
                let focused = i == t.focused;
                let receives = self.pane_receives(t, p);
                let excluded = t.broadcast && !receives;
                let view = p.view.clone();
                frame
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |ws, _: &MouseDownEvent, _, cx| {
                            if let Some(Tab::Terminal(t)) = ws.tabs.get_mut(ws.active)
                                && let Some(pi) = t.panes.iter().position(|p| p.view == view)
                                && t.focused != pi
                            {
                                t.focused = pi;
                                ws.settle_dock(cx);
                                cx.notify();
                            }
                        }),
                    )
                    .child(p.view.clone())
                    // Participation (amber) and focus (accent) are separate rings, so focus never disappears. Only with
                    // multi-input on: otherwise the 1 px divider is the only line between panes.
                    .when(t.broadcast, |d| {
                        d.child(div().absolute().inset_0().border_1().border_color(c(
                            if receives {
                                color::BROADCAST
                            } else {
                                color::SEPARATOR
                            },
                        )))
                    })
                    // DES-007 §5.11: the focused pane of a split is marked by a line on top, not a box (a box around a
                    // terminal reads as a form field).
                    .when(focused && n > 1, |d| {
                        d.child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .right_0()
                                .h(px(2.0))
                                .bg(c(color::ACCENT)),
                        )
                    })
                    .when(receives, |d| {
                        d.child(div().absolute().bottom(px(6.0)).right(px(8.0)).child(plate(
                            "MULTI-INPUT".into(),
                            color::BROADCAST,
                            true,
                        )))
                    })
                    .when(excluded, |d| {
                        d.child(div().absolute().bottom(px(6.0)).right(px(8.0)).child(plate(
                            "不接收输入 · 生产环境".into(),
                            color::PROD,
                            false,
                        )))
                    })
            };
        // APP_REVIEW_R1 #4: rows and panes with their shares, 1 px grabbable dividers and the grab zones.
        let grid =
            pane_split::pane_layout(&t.splits, cols, n, t.uid, t.area.clone(), &mut cell, cx);
        if !t.broadcast {
            return grid.into_any_element();
        }
        // Persistent multi-input strip (not the shared banner: nothing can overwrite it while it is on).
        let receiving = t.panes.iter().filter(|p| self.pane_receives(t, p)).count();
        let prod = t.panes.iter().filter(|p| self.pane_is_prod(p)).count();
        let armed = self.broadcast_armed;
        let strip = div()
            .h(px(28.0))
            .flex_none()
            .px_3()
            .flex()
            .items_center()
            .gap_3()
            .bg(c(color::BROADCAST))
            .text_color(c(color::ON_FILL))
            .text_size(px(size::UI_SECONDARY))
            .child(icon("multi-input", 14.0, color::ON_FILL))
            .child(
                div()
                    .flex_1()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!("同步输入：将输入发送到 {receiving} / {n} 个窗格")),
            )
            .when(prod > 0, |d| {
                let label = if t.broadcast_prod {
                    format!("已包含 {prod} 个生产窗格 · 排除")
                } else if armed {
                    format!("再次点击以包含 {prod} 个生产窗格")
                } else {
                    format!("已排除 {prod} 个生产窗格 · 包含…")
                };
                d.child(
                    div()
                        .id("mi-prod")
                        .px_2()
                        .h(px(22.0))
                        .flex()
                        .items_center()
                        .rounded(px(size::R_SM))
                        .cursor_pointer()
                        .border_1()
                        .border_color(c(color::ON_FILL))
                        .on_click(cx.listener(|ws, _, window, cx| {
                            ws.toggle_broadcast_prod(cx);
                            ws.refocus_active(window, cx);
                        }))
                        .child(label),
                )
            })
            .child(
                div()
                    .id("mi-stop")
                    .px_2()
                    .h(px(22.0))
                    .flex()
                    .items_center()
                    .rounded(px(size::R_SM))
                    .cursor_pointer()
                    .bg(c(color::ON_FILL))
                    .text_color(c(color::WARN))
                    .font_weight(FontWeight::SEMIBOLD)
                    .on_click(cx.listener(|ws, _, window, cx| {
                        ws.toggle_broadcast(cx);
                        ws.refocus_active(window, cx);
                    }))
                    .child("停止"),
            );
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(strip)
            .child(div().flex_1().min_h_0().child(grid))
            .into_any_element()
    }
}

impl Workspace {
    fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_palette_with(PALETTE_PLACEHOLDER, "", window, cx)
    }

    /// The open-tab list (APP_REVIEW_R1 #6): the palette restricted to open tabs, every one of them in tab-bar
    /// order, the current tab selected. Enter or a click switches to the tab; Esc closes it.
    fn open_tab_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_palette_with("筛选已打开的标签页", "", window, cx);
        let current = self
            .tab_list_rows(cx)
            .iter()
            .position(|t| t.index == self.active);
        if let Some(p) = self.palette.as_mut() {
            p.tabs_only = true;
            p.selected = current.or(Some(0)).filter(|_| self.tabs.len() > 1);
        }
        cx.notify();
    }

    /// Every open tab but Hosts, for the open-tab list (the current one included).
    fn tab_list_rows(&self, cx: &App) -> Vec<crate::palette::TabRow> {
        self.tabs
            .iter()
            .enumerate()
            .filter(|(_, t)| !matches!(t, Tab::Home))
            .map(|(i, t)| crate::palette::TabRow {
                index: i,
                title: self.tab_label(t, cx),
                host: self.tab_host(t, cx),
                env: self.tab_env(t, cx),
                recency: 0,
            })
            .collect()
    }

    /// Opens the one box (UI_SPEC §3.2, §6: ⌘K / Ctrl+Shift+K) with a placeholder and optional starting text.
    fn open_palette_with(
        &mut self,
        placeholder: &str,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.menu = None;
        // Saved workspaces are listed when typed (WS-001); a small file, read once, never while typing. An error
        // shows on the Workspaces page, not here.
        let _ = self.saved_workspaces();
        let input = cx.new(|cx| {
            TextInput::new(placeholder, text, cx)
                .bare()
                .text_px(15.0)
                .first_line_paste()
                .max_len(512)
        });
        window.focus(&input.focus_handle(cx), cx);
        self._subs.push(cx.subscribe(
            &input,
            |ws, input, _: &crate::text_input::InputEvent, cx| {
                let q = input.read(cx).text();
                let sel = ws.palette_preselect(&q, cx);
                if let Some(p) = ws.palette.as_mut() {
                    p.selected = sel;
                }
                cx.notify();
            },
        ));
        let selected = self.palette_preselect(text, cx);
        self.palette = Some(PaletteState {
            input,
            selected,
            tabs_only: false,
            session: self.selected.clone(),
        });
        cx.notify();
    }

    /// The row Enter acts on for `query` (`palette::preselect`): a lone saved host only when it is not PROD.
    fn palette_preselect(&self, query: &str, cx: &App) -> Option<usize> {
        let prod = |id: &str| {
            self.entry_by_id(id).is_some_and(|e| {
                env_style(e.environment.as_deref()).is_some_and(|(col, _)| col == color::PROD)
            })
        };
        crate::palette::preselect(&self.palette_items(query, cx).0, query, &prod)
    }

    /// Ranked palette rows for `query` and the number that matched (see `palette::items`).
    fn palette_items(&self, query: &str, cx: &App) -> (Vec<PaletteItem>, usize) {
        if self.palette.as_ref().is_some_and(|p| p.tabs_only) {
            return crate::palette::tab_inventory(query, &self.tab_list_rows(cx));
        }
        let tabs = self.palette_tabs(cx);
        let hosts: Vec<&Entry> = self
            .store
            .iter()
            .flat_map(|s| s.entries())
            .chain(self.imported.iter())
            .collect();
        let cmds = crate::palette::commands();
        let hidden = |id: &str| self.command_blocked(id, cx).is_some();
        let workspaces = self.palette_workspaces();
        // The hosts are scored once per query: the input's change, every arrow key and every frame ask here,
        // and all but the first read the stored hits.
        let hits = if query.trim().is_empty() {
            crate::host_index::HostHits::default()
        } else {
            let key = (
                self.store.as_ref().map_or(0, |s| s.revision()),
                self.tree.imported_gen,
            );
            let mut scored = self.palette_hosts.borrow_mut();
            scored.refresh(key, hosts.iter().copied());
            scored.hits(query, crate::palette::MAX_ROWS).clone()
        };
        crate::palette::items_with(
            query,
            &crate::palette::Sources {
                tabs: &tabs,
                hosts: &hosts,
                recent: &self.recent,
                cmds: &cmds,
                hidden: &hidden,
                workspaces: &workspaces,
            },
            &hits,
        )
    }

    /// Runs a row. `alt`: ⇧↩ on a host opens another tab; ⌘↩ (Ctrl+↩) on a typed destination saves it first.
    fn run_palette_item(
        &mut self,
        item: PaletteItem,
        new_tab: bool,
        save: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let at_open = self.palette.as_ref().and_then(|p| p.session.clone());
        self.palette = None;
        if let PaletteItem::Tab(i) = item {
            self.activate(i, window, cx);
            return;
        }
        self.activate(self.active, window, cx);
        match item {
            PaletteItem::Command(i) => {
                if let Some(c) = crate::palette::commands().get(i) {
                    // Session commands act on the session selected when the palette opened, run here and now
                    // (not through a deferred dispatch that depends on where focus lands after the palette).
                    let target = crate::palette::session_target(
                        at_open.as_deref(),
                        self.selected.as_deref(),
                    );
                    match (c.id, target) {
                        ("a-edit", Some(id)) => {
                            self.selected = Some(id.clone());
                            self.open_editor(Some(id), Vec::new(), window, cx);
                        }
                        ("a-dup" | "a-actions", Some(id)) => {
                            self.selected = Some(id);
                            window.dispatch_action((c.action)(), cx);
                        }
                        _ => window.dispatch_action((c.action)(), cx),
                    }
                }
            }
            PaletteItem::Host(id) => {
                if let Some(e) = self.entry_by_id(&id).cloned() {
                    self.selected = Some(id);
                    // An open host focuses its tab (never duplicated, UI_SPEC §3); ⇧↩ asks for another.
                    self.open_entry(&e, new_tab, window, cx);
                }
            }
            PaletteItem::Connect(text) => {
                if let Some(e) = crate::palette::desktop_entry(&text) {
                    self.open_entry(&e, new_tab, window, cx);
                } else if let Ok(target) = connect::parse(&text) {
                    let mut session = None;
                    if save {
                        match self.save_target(&target) {
                            Ok(id) => session = Some(id),
                            Err(e) => self.banner = Some(format!("无法保存会话：{e}")),
                        }
                    }
                    self.open_ssh(target, session, window, cx);
                }
            }
            PaletteItem::Workspace(id) => self.open_saved_workspace(&id, window, cx),
            PaletteItem::Template(id) => self.open_template(&id, window, cx),
            PaletteItem::Tab(_) => {}
        }
        cx.notify();
    }

    fn palette_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.palette.as_ref() else {
            return;
        };
        let query = p.input.read(cx).text();
        let (items, _) = self.palette_items(&query, cx);
        let n = items.len();
        let k = &ev.keystroke;
        match k.key.as_str() {
            "escape" => {
                self.palette = None;
                self.activate(self.active, window, cx);
            }
            "down" => {
                if let Some(p) = self.palette.as_mut()
                    && n > 0
                {
                    p.selected = Some(p.selected.map_or(0, |i| (i + 1).min(n - 1)));
                }
            }
            "up" => {
                if let Some(p) = self.palette.as_mut() {
                    p.selected = p.selected.map(|i| i.saturating_sub(1));
                }
            }
            "enter" => {
                let sel = self.palette.as_ref().and_then(|p| p.selected);
                if let Some(sel) = sel
                    && let Some(item) = items.into_iter().nth(sel)
                {
                    let (new_tab, save) = (k.modifiers.shift, k.modifiers.secondary(cx));
                    self.run_palette_item(item, new_tab, save, window, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn palette_box(&self, window: &Window, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let p = self.palette.as_ref()?;
        let query = p.input.read(cx).text();
        let empty_query = query.trim().is_empty();
        let (items, total) = self.palette_items(&query, cx);
        let selected = p.selected.and_then(|i| items.get(i).map(|it| (i, it)));
        let prod_highlighted = selected
            .and_then(|(_, it)| match it {
                PaletteItem::Host(id) => self.entry_by_id(id),
                _ => None,
            })
            .is_some_and(|e| {
                env_style(e.environment.as_deref()).is_some_and(|(col, _)| col == color::PROD)
            });
        let cmds = crate::palette::commands();
        // DES-007 §5.13: list padding 6, rows 34 high, at most 12 at a time.
        const VISIBLE: usize = 12;
        let mut list = div()
            .flex()
            .flex_col()
            .py(px(6.0))
            .max_h(px(440.0))
            .overflow_hidden();
        // A typed destination that doesn't parse says why, where the connect row would be.
        if !p.tabs_only
            && crate::palette::looks_like_connect(&query)
            && let Err(e) = connect::parse(&query)
        {
            list = list.child(
                div()
                    .h(px(30.0))
                    .px(px(14.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .text_size(px(size::UI_SECONDARY))
                    .text_color(c(color::TEXT_SECONDARY))
                    .child(icon("warning", 16.0, color::WARN))
                    .child(format!("无法连接：{e}")),
            );
        }
        let first = p.selected.unwrap_or(0).saturating_sub(VISIBLE - 1);
        let mut last_group: Option<&'static str> = None;
        let mut shown = 0usize;
        for (row, item) in items.iter().enumerate().skip(first).take(VISIBLE) {
            let on = p.selected == Some(row);
            // Captions where the kind of result changes.
            let group = item.group(empty_query);
            if group.is_some() && group != last_group {
                last_group = group;
                list = list.child(
                    div()
                        .h(px(24.0))
                        .px(px(14.0))
                        .flex()
                        .items_end()
                        .pb(px(2.0))
                        .text_size(px(size::UI_SECONDARY))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(c(color::TEXT_TERTIARY))
                        .child(group.unwrap_or_default()),
                );
            }
            // icon · label · "open" · plate · detail (mono, right) · shortcut keycaps
            let mut keys: &'static str = "";
            let mut open = false;
            let (icon_name, label, detail, env): (&'static str, String, String, Option<String>) =
                match item {
                    PaletteItem::Command(i) => {
                        let c = &cmds[*i];
                        keys = c.shortcut;
                        (c.icon, c.label.to_string(), String::new(), None)
                    }
                    PaletteItem::Host(id) => match self.entry_by_id(id) {
                        Some(e) => {
                            open = self.is_open(id);
                            (
                                kind_icon(e.kind),
                                e.name.clone(),
                                e.label(),
                                e.environment.clone(),
                            )
                        }
                        None => continue,
                    },
                    PaletteItem::Tab(i) => match self.tabs.get(*i) {
                        Some(t) => {
                            let host = match t {
                                Tab::Terminal(tt) => {
                                    tt.pane().view.read(cx).identity().default_title()
                                }
                                _ => String::new(),
                            };
                            (t.icon(cx), self.tab_title(t, cx), host, self.tab_env(t, cx))
                        }
                        None => continue,
                    },
                    PaletteItem::Connect(t) => ("bolt", format!("连接到 {t}"), String::new(), None),
                    // R1 Q8: the row says what Enter does and how much.
                    PaletteItem::Workspace(id) | PaletteItem::Template(id) => {
                        match self
                            .palette_workspace_row(id, matches!(item, PaletteItem::Template(_)))
                        {
                            Some(r) => r,
                            None => continue,
                        }
                    }
                };
            let pane_count = match item {
                PaletteItem::Tab(i) => match self.tabs.get(*i) {
                    Some(Tab::Terminal(t)) if t.panes.len() > 1 => t.panes.len(),
                    _ => 0,
                },
                _ => 0,
            };
            shown += 1;
            let caps = shortcut_caps(keys);
            list = list.child(
                div()
                    .id(("pal", row))
                    .h(px(34.0))
                    .flex_none()
                    .mx(px(6.0))
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .rounded(px(size::R_MD))
                    .cursor_pointer()
                    .when(on, |d| d.bg(c(color::HOVER)))
                    .when(!on, |d| d.hover(|s| s.bg(c(color::HOVER))))
                    .on_click(cx.listener(move |ws, ev: &gpui::ClickEvent, window, cx| {
                        let q = ws
                            .palette
                            .as_ref()
                            .map(|p| p.input.read(cx).text())
                            .unwrap_or_default();
                        if let Some(item) = ws.palette_items(&q, cx).0.into_iter().nth(row) {
                            let m = ev.modifiers();
                            ws.run_palette_item(item, m.shift, m.secondary(cx), window, cx);
                        }
                    }))
                    .child(icon(
                        icon_name,
                        16.0,
                        if on {
                            color::TEXT_SECONDARY
                        } else {
                            color::TEXT_TERTIARY
                        },
                    ))
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(280.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(c(color::TEXT))
                            .child(label),
                    )
                    .when(pane_count > 1, |d| d.child(count_chip(pane_count)))
                    // An open host focuses its tab: say so (design review R3 P1).
                    .when(open, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .text_size(px(size::UI_SECONDARY))
                                .text_color(c(color::TEXT_TERTIARY))
                                .child("open"),
                        )
                    })
                    // Filled for PROD (Enter would connect there), tinted for the rest.
                    .children(env.as_deref().map(|e| {
                        let prod = env_style(Some(e)).is_some_and(|(col, _)| col == color::PROD);
                        env_plate(e, prod)
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .flex()
                            .justify_end()
                            .font_family(theme::MONO_FONT)
                            .text_size(px(size::CAPTION))
                            .text_color(c(color::TEXT_TERTIARY))
                            .child(detail),
                    )
                    .child(caps),
            );
        }
        if items.is_empty() {
            list = list.child(
                div()
                    .px(px(14.0))
                    .py_2()
                    .text_color(c(color::TEXT_TERTIARY))
                    .child(if p.tabs_only {
                        "没有匹配的已打开标签页。"
                    } else {
                        "没有匹配结果，可输入 user@host 连接。"
                    }),
            );
        }
        // R3 P3/P8: hints say only what the keys do now, capitalised like the status bar.
        let mut hints = div().flex().items_center().gap_3();
        match selected.map(|(_, it)| it) {
            None => hints = hints.child(hint(&["↓"], "选择")),
            Some(it) => {
                hints = hints.child(hint(&["↑", "↓"], "选择"));
                hints = match it {
                    // DES-007 §5.13: say it when Enter would connect to production.
                    PaletteItem::Host(_) if prod_highlighted => hints.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .child(keycap("↩"))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(color::PROD_TEXT))
                                    .child("连接生产环境"),
                            ),
                    ),
                    PaletteItem::Host(_) | PaletteItem::Tab(_) => hints.child(hint(&["↩"], "打开")),
                    PaletteItem::Command(_) => hints.child(hint(&["↩"], "运行")),
                    PaletteItem::Connect(_) => hints.child(hint(&["↩"], "连接")),
                    PaletteItem::Workspace(_) | PaletteItem::Template(_) => {
                        hints.child(hint(&["↩"], "添加标签页，暂不连接"))
                    }
                };
                hints = match it {
                    PaletteItem::Host(_) => hints.child(hint(&["⇧", "↩"], "新建标签页")),
                    PaletteItem::Connect(_) => hints.child(hint(
                        crate::platform::keys(&["⌘", "↩"], &["Ctrl", "↩"]),
                        "保存并连接",
                    )),
                    _ => hints,
                };
                hints = hints.child(hint(&["esc"], "关闭"));
            }
        }
        let vh = f32::from(window.viewport_size().height);
        Some(
            div()
                .absolute()
                .inset_0()
                .flex()
                .justify_center()
                .items_start()
                // DES-007 §5.13: the panel's top at 18 % of the window height.
                .pt(px((vh * 0.18).round()))
                .bg(theme::scrim())
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|ws, _: &MouseDownEvent, window, cx| {
                        ws.palette = None;
                        ws.activate(ws.active, window, cx);
                    }),
                )
                .child(
                    div()
                        .on_key_down(cx.listener(Self::palette_key))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .w(px(640.0))
                        .max_w(gpui::relative(0.92))
                        .max_h(px(560.0))
                        .bg(c(color::RAISED))
                        .border_1()
                        .border_color(c(color::BORDER))
                        .rounded(px(size::R_XL))
                        .shadow(theme::elevation(3))
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .text_size(px(size::UI_TEXT))
                        // R3 P2: a bare 48 px input row (no field border, no ring), a rule under it.
                        .child(
                            div()
                                .h(px(48.0))
                                .flex_none()
                                .px(px(16.0))
                                .flex()
                                .items_center()
                                .gap(px(10.0))
                                .border_b_1()
                                .border_color(c(color::SEPARATOR))
                                .child(icon("search", 16.0, color::TEXT_TERTIARY))
                                .child(div().flex_1().min_w_0().h_full().child(p.input.clone())),
                        )
                        .child(list)
                        .child(
                            div()
                                .h(px(30.0))
                                .flex_none()
                                .px(px(14.0))
                                .flex()
                                .items_center()
                                .border_t_1()
                                .border_color(c(color::SEPARATOR))
                                .text_size(px(size::CAPTION))
                                .text_color(c(color::TEXT_TERTIARY))
                                .child(hints)
                                // R3 P7: say that more exists.
                                .when(total > shown, |d| {
                                    d.child(
                                        div()
                                            .ml_auto()
                                            .text_color(c(color::TEXT_TERTIARY))
                                            .child(format!("{shown} / {total}")),
                                    )
                                }),
                        ),
                ),
        )
    }
}

/// What the open panes' PROD state was derived from: the saved sessions' revision, the imported sessions'
/// generation and the installed environment labels (held, so a later set can never sit at the same address).
struct SafetySeen {
    store: u64,
    imported: u64,
    labels: std::sync::Arc<myxterm_sessions::env_labels::EnvLabels>,
}

impl SafetySeen {
    /// Whether nothing a pane's PROD state derives from changed since. Labels compare by identity: every install
    /// is a change, whatever it contains.
    fn is(
        &self,
        store: u64,
        imported: u64,
        labels: &std::sync::Arc<myxterm_sessions::env_labels::EnvLabels>,
    ) -> bool {
        self.store == store
            && self.imported == imported
            && std::sync::Arc::ptr_eq(&self.labels, labels)
    }
}

/// What an open pane or tab enforces for its saved session (UI_SPEC §5): whether it is PROD, and the environment
/// its identity strip shows.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Safety {
    pub prod: bool,
    pub env: Option<String>,
}

impl Safety {
    /// The state of saved session `entry` as it is now, with the labels installed now.
    pub(crate) fn of(entry: &Entry) -> Safety {
        Safety {
            prod: entry.is_prod(),
            env: entry.environment.clone(),
        }
    }

    /// What a pane bound with `self` must switch to, given its saved session as it is now (`None`: nothing changed).
    /// Both directions: a session edited to PROD, or one whose label became production-like, starts guarding; one
    /// that left PROD stops. A pane whose session can't be found keeps what it has, and still becomes PROD if the
    /// label it carries is production-like now: a missing record never removes a guard.
    pub(crate) fn now(&self, entry: Option<&Entry>) -> Option<Safety> {
        let next = match entry {
            Some(e) => Safety::of(e),
            None => Safety {
                prod: self.prod || myxterm_sessions::is_prod_tag(self.env.as_deref()),
                env: self.env.clone(),
            },
        };
        (next != *self).then_some(next)
    }
}

/// Reconnect (SSH-012): the workspace side of the pane's reconnect bar.
impl Workspace {
    fn session_is_prod(&self, session: Option<&str>) -> bool {
        session
            .and_then(|id| self.entry_by_id(id))
            .and_then(|e| e.environment.as_deref())
            .is_some_and(myxterm_sessions::is_prod_env)
    }

    /// Telnet / serial: the credential "Send saved password" offers in a pane of `session`. Never on PROD.
    fn saved_password_for(
        &self,
        session: Option<&str>,
        prod: bool,
    ) -> Option<crate::terminal_view::SavedPassword> {
        if prod {
            return None;
        }
        session
            .and_then(|id| self.entry_by_id(id))
            .and_then(saved_password_of)
    }

    /// BUG-072: the PROD state of everything open follows the saved sessions and the environment labels. A pane
    /// used to keep what it was created with, so a session edited to PROD (or a label marked production-like) left
    /// its open panes without the paste guard and the reconnect confirmation while the tab bar already said PROD.
    /// Cheap unless something changed: called after every workspace change and before every draw.
    pub(crate) fn sync_safety(&mut self, cx: &mut Context<Self>) {
        self.sync_credential_usage(cx);
        let store = self.store.as_ref().map_or(0, |s| s.revision());
        let imported = self.tree.imported_gen;
        let labels = myxterm_sessions::env_labels::installed();
        if self
            .safety_seen
            .as_ref()
            .is_some_and(|s| s.is(store, imported, &labels))
        {
            return;
        }
        self.safety_seen = Some(SafetySeen {
            store,
            imported,
            labels,
        });
        self.rebind_open(cx);
    }

    /// Re-derives the PROD state and environment of every open terminal pane (with its Files dock and Commander)
    /// and every RDP tab from their saved sessions as they are now.
    fn rebind_open(&mut self, cx: &mut Context<Self>) {
        let mut panes = Vec::new();
        let mut desktops = Vec::new();
        for tab in &self.tabs {
            match tab {
                Tab::Terminal(t) => {
                    for p in &t.panes {
                        let Some(id) = p.session.as_deref() else {
                            continue;
                        };
                        let bound = {
                            let v = p.view.read(cx);
                            Safety {
                                prod: v.link().prod(),
                                env: v.environment().map(str::to_string),
                            }
                        };
                        if let Some(next) = bound.now(self.entry_by_id(id)) {
                            let saved = self.saved_password_for(Some(id), next.prod);
                            panes.push((
                                p.view.clone(),
                                p.conn.clone(),
                                id.to_string(),
                                next,
                                saved,
                            ));
                        }
                    }
                }
                Tab::Rdp(v) => {
                    let entry = self
                        .rdp_ids
                        .get(&v.entity_id())
                        .and_then(|id| self.entry_by_id(id));
                    if let Some(e) = entry {
                        desktops.push((v.clone(), e.environment.clone()));
                    }
                }
                _ => {}
            }
        }
        for (view, conn, id, next, saved) in panes {
            let became_prod = next.prod && !view.read(cx).link().prod();
            let env = next.env.clone();
            view.update(cx, |v, cx| {
                v.rebind_safety(next.prod, next.env, cx);
                v.set_saved_password(saved);
            });
            if let Some(fc) = conn {
                fc.update(cx, |f, cx| f.set_environment(env, cx));
            }
            // TERM-014: a policy that logs PROD starts the log of a pane that has just become PROD.
            if became_prod
                && !self.demo
                && crate::session_log::LogPolicy::current().forces(true)
                && view.read(cx).log_state().is_none()
            {
                self.start_pane_log(&view, Some(&id), true, cx);
            }
        }
        for (view, env) in desktops {
            view.update(cx, |v, cx| v.set_environment(env, cx));
        }
    }

    /// Re-opens the pane's bound session into the same pane: resolved from the stored session id (an unsaved tab:
    /// the identity it was opened with) and refused when the saved session now points elsewhere.
    fn reconnect_pane(
        &mut self,
        view: &Entity<TerminalView>,
        req: &crate::reconnect::Request,
        cx: &mut Context<Self>,
    ) {
        let entry = req
            .session
            .as_deref()
            .and_then(|id| self.entry_by_id(id))
            .cloned();
        let (bound_prod, current, size) = {
            let v = view.read(cx);
            (v.link().prod(), v.identity().clone(), v.grid_size())
        };
        if !bound_prod && self.session_is_prod(req.session.as_deref()) {
            // Marked PROD since the pane last looked (`sync_safety` normally got there first): the pane asks twice,
            // starting with this reconnect.
            let env = self.session_env(req.session.as_deref());
            view.update(cx, |v, cx| {
                v.rebind_safety(true, env, cx);
                v.reconnect_failed(
                    "此会话现已标记为生产环境，请再次点击“重新连接”以确认".into(),
                    cx,
                );
            });
            return;
        }
        let sessions = match &current {
            Identity::Ssh(t) => self.jump_sessions(t.jump.as_deref()),
            _ => Vec::new(),
        };
        let planned = crate::reconnect::plan(
            &current,
            req.session.as_deref(),
            entry.as_ref(),
            target_of,
            || local_command(None),
        )
        .and_then(|r| crate::reconnect::launch(r, entry.as_ref(), &sessions, bound_prod, size));
        let new_link = view.update(cx, |v, cx| {
            let started = planned.and_then(|(launch, identity, link)| {
                v.restart(launch, identity, cx)
                    .map(|_| link)
                    .map_err(|e| e.to_string())
            });
            match started {
                Ok(link) => link,
                Err(e) => {
                    v.reconnect_failed(e, cx);
                    None
                }
            }
        });
        if let Some(link) = new_link {
            self.rebind_files(view, link, cx);
        } else if !view.read(cx).exited() {
            // A system-ssh pane the user disconnected: its Files start again on the new connection.
            self.restart_disconnected_files(view, cx);
        }
        cx.notify();
    }

    /// A built-in-engine pane reconnected: its Files connection (the dock and any Commander tab share it) moves to
    /// the new connection once its shell is up, instead of staying bound to the ended one.
    fn rebind_files(
        &mut self,
        view: &Entity<TerminalView>,
        link: myxterm_sshterm::EngineLink,
        cx: &mut Context<Self>,
    ) {
        let pane = self.tabs.iter_mut().find_map(|t| match t {
            Tab::Terminal(tt) => tt.panes.iter_mut().find(|p| &p.view == view),
            _ => None,
        });
        let Some(pane) = pane else { return };
        pane.link = Some(link.clone());
        let Some(conn) = pane.conn.as_ref().map(|c| c.downgrade()) else {
            return; // Files never opened on this pane: it will use the new seat when it does.
        };
        cx.spawn(async move |_, cx| {
            if link.up().await {
                let _ = conn.update(cx, |c, cx| c.rebind(link, cx));
            }
        })
        .detach();
    }

    /// "Duplicate as new tab" on a pane's reconnect bar: the same destination in a new tab (this pane stays).
    fn duplicate_pane(
        &mut self,
        view: &Entity<TerminalView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let found = self.tabs.iter().enumerate().find_map(|(ti, t)| match t {
            Tab::Terminal(tt) => tt
                .panes
                .iter()
                .position(|p| &p.view == view)
                .map(|pi| (ti, pi)),
            _ => None,
        });
        let Some((ti, pi)) = found else { return };
        if let Some(Tab::Terminal(t)) = self.tabs.get_mut(ti) {
            t.focused = pi;
        }
        self.duplicate_tab(ti, window, cx);
    }

    /// "Reconnect this tab": every dropped pane of the active tab. PROD panes arm on the first run and
    /// reconnect on the second (or on R in the pane), like PROD multi-input.
    fn reconnect_dropped(&mut self, cx: &mut Context<Self>) {
        let Some(Tab::Terminal(t)) = self.tabs.get(self.active) else {
            self.banner = Some("请先打开终端标签页。".into());
            cx.notify();
            return;
        };
        let down: Vec<Entity<TerminalView>> = t
            .panes
            .iter()
            .filter(|p| p.view.read(cx).link().is_down())
            .map(|p| p.view.clone())
            .collect();
        if down.is_empty() {
            self.info = Some("此标签页没有已断开的会话。".into());
            cx.notify();
            return;
        }
        let mut armed = 0;
        for v in down {
            let p = v.update(cx, |v, cx| v.press(crate::reconnect::Ask::Reconnect, cx));
            if matches!(p, crate::reconnect::Press::Armed(_)) {
                armed += 1;
            }
        }
        if armed > 0 {
            self.banner = Some(format!(
                "{armed} PROD pane{} not reconnected yet: run \"Reconnect this tab\" again, or press R in the pane.",
                if armed == 1 { "" } else { "s" }
            ));
        }
        cx.notify();
    }
}

/// How an RDP session opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RdpOpen {
    SystemClient,
    Tab,
    /// "As in Settings" with the switch off, but no system client is installed and the helper is: a tab rather
    /// than a "No RDP client found" error.
    TabNoSystemClient,
}

/// The session's own "Open in" choice wins; else Settings > RDP client: the built-in tab when the RDP engine is
/// installed (the system client when it isn't), or the system client when one is installed (a tab when none is and
/// the engine is; `system_client` is probed only then).
fn rdp_opens_in_tab(
    session: Option<bool>,
    setting: crate::app_settings::RdpClient,
    helper: bool,
    system_client: impl FnOnce() -> bool,
) -> RdpOpen {
    use crate::app_settings::RdpClient;
    match (session, setting) {
        (Some(true), _) => RdpOpen::Tab,
        (Some(false), _) => RdpOpen::SystemClient,
        (None, RdpClient::Builtin) if helper => RdpOpen::Tab,
        (None, RdpClient::Builtin) => RdpOpen::SystemClient,
        (None, RdpClient::System) if helper && !system_client() => RdpOpen::TabNoSystemClient,
        (None, RdpClient::System) => RdpOpen::SystemClient,
    }
}

/// Whether a remote desktop opens outside MyXterm: VNC always does; RDP when its tab can't carry it (`tab_ok`: a
/// tunnelled session) or when the session or Settings choose the system client. Never probes for a client.
fn desktop_leaves_app(
    rdp: bool,
    session: Option<bool>,
    setting: crate::app_settings::RdpClient,
    helper: bool,
    tab_ok: bool,
) -> bool {
    !rdp || !tab_ok || rdp_opens_in_tab(session, setting, helper, || true) == RdpOpen::SystemClient
}

/// Whether a session no system RDP client could open goes to the built-in tab. `Err` carries the sentence to add to
/// the launcher's error (None: nothing to add).
fn no_client_fallback(
    session_exists: bool,
    helper: bool,
    tab_supported: Option<Result<(), String>>,
) -> Result<(), Option<String>> {
    if !session_exists {
        return Err(None);
    }
    if !helper {
        return Err(Some(format!(
            "MyXterm's own RDP engine ({}) isn't installed next to the app either.",
            myxterm_rdp::ENGINE_NAME
        )));
    }
    match tab_supported {
        Some(Ok(())) => Ok(()),
        Some(Err(m)) => Err(Some(m)),
        None => Err(None),
    }
}

/// Serializes the desktop tests that install environment labels (they are process-wide and tests run in parallel).
#[cfg(test)]
pub(crate) fn labels_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

#[cfg(test)]
mod tests {
    /// BUG-089: every kind of saved session counts for the credential it signs in with (the report: a Telnet
    /// session), and a proxy password is a use too; a session counts once per credential.
    #[test]
    fn credential_usage_counts_every_kind_and_the_proxy() {
        let with = |kind: Kind, cred: Option<&str>, proxy: Option<&str>| {
            let mut e = Entry {
                kind,
                credential: cred.map(str::to_string),
                ..Entry::default()
            };
            e.ssh.proxy = proxy.map(|p| myxterm_sessions::Proxy {
                kind: myxterm_sessions::ProxyKind::Socks5,
                host: "proxy.lab.example".into(),
                port: 1080,
                username: None,
                credential: Some(p.into()),
            });
            e
        };
        let entries = [
            with(Kind::Telnet, Some("c-a"), None),
            with(Kind::Ssh, Some("c-a"), Some("c-p")),
            with(Kind::Serial, Some("c-a"), None),
            with(Kind::Rdp, Some("c-b"), None),
            with(Kind::Ssh, Some("c-p"), Some("c-p")),
            with(Kind::Local, None, None),
        ];
        let m = super::credential_usage_of(&entries);
        assert_eq!(m.get("c-a"), Some(&3));
        assert_eq!(m.get("c-b"), Some(&1));
        assert_eq!(m.get("c-p"), Some(&2), "once per session");
        assert_eq!(m.len(), 3);
        // The counts are taken again whenever the sessions file changes, before the next draw, and reach an open
        // Credentials tab as well as the sign-in cards.
        let src = include_str!("workspace.rs");
        let code = src.split("\n#[cfg(test)]\nmod tests").next().unwrap_or(src);
        let sync = &code[code.find("fn sync_safety(").unwrap()..];
        assert!(
            sync[..sync.find("\n    }\n").unwrap()].contains("self.sync_credential_usage(cx);")
        );
        let usage = &code[code.find("fn sync_credential_usage(").unwrap()..];
        let usage = &usage[..usage.find("\n    }\n").unwrap()];
        assert!(usage.contains("s.revision()") && usage.contains("v.set_usage("));
    }

    /// REG-126 (BUG-072): open panes are looked at again exactly when something their PROD state derives from
    /// changed: the saved sessions' revision, or the installed labels (any install, even of equal labels), and the
    /// look happens after every workspace change and before every draw, for terminal panes, their file views and
    /// RDP tabs.
    #[test]
    fn open_panes_are_rebound_when_sessions_or_labels_change() {
        use myxterm_sessions::env_labels::{self, EnvLabels};
        let _labels = super::labels_test_lock();
        let seen = super::SafetySeen {
            store: 7,
            imported: 0,
            labels: env_labels::installed(),
        };
        assert!(seen.is(7, 0, &env_labels::installed()));
        assert!(
            !seen.is(8, 0, &env_labels::installed()),
            "a session was edited"
        );
        assert!(!seen.is(7, 1, &env_labels::installed()));
        env_labels::install(EnvLabels::default());
        assert!(
            !seen.is(7, 0, &env_labels::installed()),
            "labels were installed"
        );

        let src = include_str!("workspace.rs");
        let code = src.split("\n#[cfg(test)]\nmod tests").next().unwrap_or(src);
        let body = |name: &str| -> &str {
            let start = code
                .find(&format!("fn {name}("))
                .unwrap_or_else(|| panic!("fn {name}"));
            &code[start..start + code[start..].find("\n    }\n").expect("end")]
        };
        assert!(code.contains("cx.observe_self(|ws, cx| ws.sync_safety(cx))"));
        assert!(body("render").contains("self.sync_safety(cx);"));
        assert!(
            include_str!("env_labels_page.rs").contains("self.sync_safety(cx);"),
            "a label change reaches open panes at once"
        );
        let sync = body("sync_safety");
        assert!(sync.contains("s.revision()") && sync.contains("env_labels::installed()"));
        assert!(sync.contains("self.rebind_open(cx);"));
        let rebind = body("rebind_open");
        for part in [
            "bound.now(self.entry_by_id(id))",
            "v.rebind_safety(next.prod, next.env, cx);",
            "v.set_saved_password(saved);",
            "f.set_environment(env, cx)",
            "Tab::Rdp(v)",
            "v.set_environment(env, cx)",
        ] {
            assert!(rebind.contains(part), "{part}");
        }
        // Multi-input asks the saved session itself at every keystroke, so it never had a copy to go stale.
        assert!(body("pane_is_prod").contains("self.entry_by_id(id)"));
    }

    /// REG-126: an RDP tab's and a file connection's PROD rules follow the environment they are given.
    #[test]
    fn safety_is_the_sessions_state_now() {
        use super::Safety;
        use myxterm_sessions::Entry;
        let _labels = super::labels_test_lock();
        let mut e = Entry {
            id: "s-1".into(),
            environment: Some("staging".into()),
            ..Entry::default()
        };
        let bound = Safety::of(&e);
        assert_eq!(
            bound,
            Safety {
                prod: false,
                env: Some("staging".into())
            }
        );
        assert_eq!(bound.now(Some(&e)), None);
        e.environment = Some(" PROD ".into());
        let prod = bound.now(Some(&e)).expect("changed");
        assert!(prod.prod);
        // Only the name changed (staging to lab): the strip follows, the guards stay off.
        e.environment = Some("lab".into());
        assert_eq!(
            bound.now(Some(&e)),
            Some(Safety {
                prod: false,
                env: Some("lab".into())
            })
        );
        assert_eq!(prod.now(Some(&e)).map(|s| s.prod), Some(false), "and back");
        e.environment = None;
        assert_eq!(prod.now(Some(&e)), Some(Safety::default()));
        assert_eq!(prod.now(None), None, "a missing session keeps its guards");
    }

    /// REG-127 (BUG-073): which remote desktops would leave MyXterm, decided without looking for a client.
    #[test]
    fn remote_desktops_that_leave_the_app_are_known_without_probing() {
        use super::desktop_leaves_app;
        use crate::app_settings::RdpClient::{Builtin, System};
        // VNC always opens in the system client.
        assert!(desktop_leaves_app(false, None, Builtin, true, true));
        // RDP in a tab: the session says so, or Settings with the engine installed.
        assert!(!desktop_leaves_app(true, Some(true), System, true, true));
        assert!(!desktop_leaves_app(true, None, Builtin, true, true));
        // The session or Settings choose the system client, or there is no engine.
        assert!(desktop_leaves_app(true, Some(false), Builtin, true, true));
        assert!(desktop_leaves_app(true, None, System, true, true));
        assert!(desktop_leaves_app(true, None, Builtin, false, true));
        // A tunnelled session can't be dialled from a tab: the system client opens it.
        assert!(desktop_leaves_app(true, Some(true), Builtin, true, false));
    }

    /// Discussion #86: a custom label is drawn in its own colour with the quiet list marker; a production-like one
    /// is PROD everywhere (red plate, red edge, the PROD test), and its own name is shown, never upper-cased.
    #[test]
    fn custom_labels_take_their_colour_and_production_like_ones_are_prod() {
        use myxterm_sessions::env_labels::{self, EnvColour, EnvLabel, EnvLabels};
        let _labels = super::labels_test_lock();
        // Names no other test uses (the installed labels are process-wide).
        let (calm, prodlike) = ("Zz Calm Label", "Zz Prod Label");
        let labels = EnvLabels::new(vec![
            EnvLabel {
                name: calm.into(),
                colour: EnvColour::Violet,
                production_like: false,
            },
            EnvLabel {
                name: prodlike.into(),
                colour: EnvColour::Orange,
                production_like: true,
            },
        ])
        .unwrap();
        assert_eq!(super::list_mark(Some(calm)), super::ListMark::Label);
        env_labels::install(labels);
        let style = super::env_style(Some(" zz calm label "));
        assert!(matches!(
            style,
            Some((color::ENV_VIOLET, super::Pattern::Dotted))
        ));
        assert_eq!(
            super::list_mark(Some(calm)),
            super::ListMark::Square(color::ENV_VIOLET)
        );
        assert_eq!(super::env_label("ZZ CALM LABEL"), calm);
        assert!(super::card_edge(Some(calm)).is_none());
        assert!(matches!(
            super::env_style(Some(prodlike)),
            Some((color::PROD, super::Pattern::Solid))
        ));
        assert_eq!(super::list_mark(Some(prodlike)), super::ListMark::Plate);
        assert_eq!(super::card_edge(Some(prodlike)), Some(color::PROD_MARK));
        assert!(myxterm_sessions::is_prod_env(prodlike));
        assert_eq!(
            super::most_severe_env(
                [Some(calm.to_string()), Some(prodlike.to_string())].into_iter()
            ),
            Some(prodlike.to_string())
        );
        env_labels::install(EnvLabels::default());
        assert_eq!(super::list_mark(Some(calm)), super::ListMark::Label);
        assert!(!myxterm_sessions::is_prod_env(prodlike));
    }

    /// RC1 S7.04: Tab / Shift+Tab are workspace bindings (FocusNextControl / FocusPrevControl) that run before key
    /// handlers, so the close sheet must take those actions itself to move between Cancel and Close.
    #[test]
    fn the_close_sheet_takes_tab_and_shift_tab() {
        let src = include_str!("workspace.rs");
        let code = src.split("#[cfg(test)]\nmod tests").next().unwrap_or(src);
        let sheet = code
            .split("fn close_box(&self")
            .nth(1)
            .and_then(|b| b.split("\n    fn ").next())
            .expect("fn close_box");
        assert!(sheet.contains("_: &FocusNextControl"));
        assert!(sheet.contains("_: &FocusPrevControl"));
        // Cancel is selected first; Enter presses the selected button only.
        assert!(sheet.contains("if ws.close_on_confirm {"));
    }

    /// REG-015: the note after a crash says where the report is and that nothing was sent; it promises nothing else.
    #[test]
    fn the_crash_note_names_the_report_and_says_nothing_was_sent() {
        let p = std::path::Path::new("/data/logs/crash-reports/crash-20261202T101112Z-1-0.txt");
        let t = super::crash_text(p);
        assert!(t.starts_with("MyXterm 中文版 上次意外退出。"), "{t}");
        assert!(t.contains("crash-20261202T101112Z-1-0.txt"));
        assert!(t.contains("保存在本机"));
        assert!(t.ends_with("未向外部发送任何内容。"));
    }

    #[test]
    fn rdp_open_rule() {
        use crate::app_settings::RdpClient::{Builtin, System};
        let never = || -> bool { panic!("system client probed") };
        // The session's own choice wins, whatever is installed.
        assert_eq!(
            rdp_opens_in_tab(Some(true), System, false, never),
            RdpOpen::Tab
        );
        assert_eq!(
            rdp_opens_in_tab(Some(false), Builtin, true, never),
            RdpOpen::SystemClient
        );
        // Settings > RDP client > Built-in (the default): a tab wherever the engine is installed, whatever system
        // client exists (never probed) ...
        assert_eq!(rdp_opens_in_tab(None, Builtin, true, never), RdpOpen::Tab);
        // ... and the system client where it isn't.
        assert_eq!(
            rdp_opens_in_tab(None, Builtin, false, never),
            RdpOpen::SystemClient
        );
        // System app: the system client if there is one ...
        assert_eq!(
            rdp_opens_in_tab(None, System, true, || true),
            RdpOpen::SystemClient
        );
        // ... else a tab, but only with the engine installed (else the launcher's "install ..." message).
        assert_eq!(
            rdp_opens_in_tab(None, System, true, || false),
            RdpOpen::TabNoSystemClient
        );
        assert_eq!(
            rdp_opens_in_tab(None, System, false, never),
            RdpOpen::SystemClient
        );
    }

    /// Discussion #89: "No app on this Mac opens .rdp files" is only the final answer when the built-in engine
    /// can't open the session either, and then the message says why.
    #[test]
    fn a_missing_system_rdp_client_falls_back_to_the_tab() {
        assert_eq!(no_client_fallback(true, true, Some(Ok(()))), Ok(()));
        let no_engine = no_client_fallback(true, false, Some(Ok(()))).unwrap_err();
        assert!(no_engine.is_some_and(|m| m.contains(myxterm_rdp::ENGINE_NAME)));
        // A tunnelled session can't use the tab yet: its reason is shown.
        assert_eq!(
            no_client_fallback(true, true, Some(Err("tunnel".into()))),
            Err(Some("tunnel".into()))
        );
        // The session was deleted meanwhile.
        assert_eq!(no_client_fallback(false, true, None), Err(None));
    }

    use super::*;

    /// VAULT_R1 §5: "Remember this password" writes the secret to the OS store only; the sessions file gets the
    /// credential id (one update) and no file under the data folder ever holds the secret.
    #[test]
    fn a_remembered_password_is_assigned_by_id_and_never_written_to_a_file() {
        const CANARY: &str = "CANARY-remember-7f3a-never-on-disk";
        let dir =
            std::env::temp_dir().join(format!("myxterm-remember-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut sessions = Store::load(dir.join("sessions.toml")).expect("sessions");
        let id = sessions
            .add(Entry {
                name: "db1".into(),
                host: "db1.lab.example".into(),
                user: Some("ops".into()),
                ..Entry::default()
            })
            .expect("add");
        let mut creds = myxterm_vault::CredentialStore::load(
            dir.join("credentials.toml"),
            myxterm_vault::MemoryStore::new(),
        )
        .expect("creds");
        let held = myxterm_vault::remember::Held::new(
            myxterm_vault::Secret::from_slice(CANARY.as_bytes()),
            Some("ops"),
            "db1.lab.example",
            "ops@db1.lab.example",
            false,
        );
        let (cred, _) = held.store(&mut creds).expect("store");
        assign_credential(&mut sessions, &id, &cred).expect("assign");
        let reloaded = Store::load(dir.join("sessions.toml")).expect("reload");
        assert_eq!(
            reloaded.get(&id).and_then(|e| e.credential.clone()),
            Some(cred.clone())
        );
        // The secret is in the (memory) OS store only.
        assert_eq!(
            creds
                .release_for_host(&cred, "db1.lab.example")
                .expect("release")
                .secret
                .expose(),
            CANARY.as_bytes()
        );
        for f in std::fs::read_dir(&dir).expect("ls").flatten() {
            let bytes = std::fs::read(f.path()).expect("read");
            assert!(
                !bytes.windows(CANARY.len()).any(|w| w == CANARY.as_bytes()),
                "{} holds the secret",
                f.path().display()
            );
        }
        assert!(matches!(
            assign_credential(&mut sessions, "missing", &cred),
            Err(e) if e.contains("已不存在")
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Telnet / serial: "Send saved password" is offered only for a flagged, keychain-stored login password, and
    /// the scope host is the Telnet host or the serial device name.
    #[test]
    fn saved_password_offer_and_scope_host() {
        let telnet = Entry {
            kind: Kind::Telnet,
            host: " sw1.lab ".into(),
            ..Entry::default()
        };
        assert_eq!(
            crate::terminal_view::saved_password_host(&telnet).as_deref(),
            Some("sw1.lab")
        );
        let mut serial = Entry {
            kind: Kind::Serial,
            ..Entry::default()
        };
        serial.serial.port = "/dev/ttyUSB0".into();
        assert_eq!(
            crate::terminal_view::saved_password_host(&serial).as_deref(),
            Some("serial:ttyUSB0")
        );
        serial.serial.port = "COM3".into();
        assert_eq!(
            crate::terminal_view::saved_password_host(&serial).as_deref(),
            Some("serial:COM3")
        );
        let ssh = Entry {
            host: "db1".into(),
            ..Entry::default()
        };
        assert!(crate::terminal_view::saved_password_host(&ssh).is_none());
        assert_eq!(
            crate::terminal_view::saved_password_bytes(b"pw"),
            b"pw\r".to_vec()
        );
    }

    /// SSH_PROXIES_R1 B2: a proxy session that fails validation never becomes a direct target; other broken entries
    /// keep the old display fallback.
    #[test]
    fn an_invalid_proxy_session_never_opens_directly() {
        let mut e = myxterm_sessions::entry("db", "db.example", Some("ops"), None);
        e.ssh.engine = myxterm_sessions::Engine::System;
        let bad_proxy = |e: &mut Entry| {
            e.ssh.proxy = Some(myxterm_sessions::Proxy {
                kind: myxterm_sessions::ProxyKind::Socks5,
                host: "$(bad)".into(),
                port: 1080,
                username: None,
                credential: None,
            })
        };
        let cases: [fn(&mut Entry); 3] = [
            bad_proxy,
            |e| e.ssh.proxy_command = vec!["-oProxyCommand=x".into()],
            |e| {
                e.ssh.proxy_command = vec!["nc".into(), "%h".into()];
                e.jump = Some("bastion.example".into());
            },
        ];
        for f in cases {
            let mut x = e.clone();
            f(&mut x);
            let err = target_from_entry(&x).unwrap_err();
            assert!(err.contains("proxy"), "{err}");
        }
        // No proxy: the plain fallback stays (its error shows in the editor).
        let mut x = e.clone();
        x.ssh.keepalive_secs = Some(0);
        let t = target_from_entry(&x).unwrap();
        assert!(!t.has_proxy());
    }

    /// R3 T6: a local tab is named after its working directory, stably.
    #[test]
    fn local_tab_titles_use_the_last_directory_component() {
        let home = Some("/Users/ops");
        assert_eq!(dir_label("/Users/ops/src/myxterm", home), "myxterm");
        assert_eq!(dir_label("/Users/ops/src/myxterm/", home), "myxterm");
        assert_eq!(dir_label("/Users/ops", home), "~");
        assert_eq!(dir_label("/Users/ops/", home), "~");
        assert_eq!(dir_label("/", home), "/");
        assert_eq!(dir_label("/var/log", None), "log");
        assert_eq!(dir_label("/Users/ops", None), "ops");
    }

    #[test]
    fn every_kind_has_its_own_embedded_glyph() {
        use gpui::AssetSource;
        use myxterm_sessions::Kind::*;
        // Listing every variant through a match keeps this test exhaustive when a kind is added.
        let all = [Ssh, Local, Serial, Telnet, Rdp, Vnc, Mosh];
        for k in all {
            match k {
                Ssh | Local | Serial | Telnet | Rdp | Vnc | Mosh => {}
            }
        }
        let names: Vec<&str> = all.iter().map(|k| kind_icon(*k)).collect();
        for (i, n) in names.iter().enumerate() {
            assert!(
                n.starts_with("kind-"),
                "{n}: kind glyphs are their own family"
            );
            assert!(!names[..i].contains(n), "{n} is shared by two kinds");
            assert!(
                crate::assets::Assets
                    .load(&format!("icons/{n}.svg"))
                    .expect("load")
                    .is_some(),
                "{n} is not embedded"
            );
        }
        assert_eq!(kind_note(Telnet), Some("Telnet · 未加密"));
        assert_eq!(kind_note(Ssh), None);
    }

    #[test]
    fn a_split_tab_carries_its_most_severe_environment() {
        let envs = |v: &[Option<&str>]| v.iter().map(|e| e.map(str::to_string)).collect::<Vec<_>>();
        // Lab focused on the left, PROD unfocused on the right: the tab still says PROD (PREMIUM_R3 T2).
        assert_eq!(
            most_severe_env(envs(&[Some("lab"), Some("prod")]).into_iter()).as_deref(),
            Some("prod")
        );
        assert_eq!(
            most_severe_env(envs(&[None, Some("staging"), Some("lab")]).into_iter()).as_deref(),
            Some("staging")
        );
        assert_eq!(
            most_severe_env(envs(&[Some("dmz"), Some("lab")]).into_iter()).as_deref(),
            Some("lab")
        );
        assert_eq!(most_severe_env(envs(&[None, None]).into_iter()), None);
        assert_eq!(
            most_severe_env(envs(&[Some("production")]).into_iter()).as_deref(),
            Some("production")
        );
    }

    #[test]
    fn files_take_the_environment_of_their_own_pane_not_the_tab() {
        // APP_REVIEW_R1 #1: the tab's environment is the most severe across its panes, which is right for the tab bar
        // and wrong for one pane's Files connection.
        let src = code(include_str!("workspace.rs"));
        let start = src
            .find("fn ensure_files_for(")
            .expect("ensure_files_for exists");
        let body = &src[start..start + src[start..].find("\n    }\n").expect("end of fn")];
        assert!(
            !body.contains("tab_env("),
            "Files must not use the tab's aggregate environment"
        );
        assert!(
            body.contains("session_env(p.session"),
            "Files use the matching pane's own session"
        );
    }

    /// A source file without its test module (so a needle in a test never matches itself).
    fn code(src: &'static str) -> &'static str {
        src.split("#[cfg(test)]\nmod tests").next().unwrap_or(src)
    }

    /// The argument lists of every `env_plate(` call in `src`.
    fn env_plate_calls(src: &str) -> Vec<&str> {
        src.match_indices("env_plate(")
            .filter_map(|(at, _)| {
                let rest = &src[at + "env_plate(".len()..];
                rest.find(')').map(|end| &rest[..end])
            })
            .collect()
    }

    /// ENV_COLOUR_R1 §8.2: one list form per environment, chosen by one function every list uses.
    #[test]
    fn lists_draw_prod_as_a_plate_and_everything_else_quietly() {
        for v in ["prod", "production", "PROD", " Production "] {
            assert_eq!(list_mark(Some(v)), ListMark::Plate, "{v}");
        }
        for v in ["staging", "stage", "stg"] {
            assert_eq!(list_mark(Some(v)), ListMark::Square(color::STG_MARK), "{v}");
        }
        for v in ["lab", "dev", "test", "LAB"] {
            assert_eq!(list_mark(Some(v)), ListMark::Square(color::LAB_MARK), "{v}");
        }
        for v in ["dmz", "customer-a"] {
            assert_eq!(list_mark(Some(v)), ListMark::Label, "{v}");
        }
        assert_eq!(list_mark(None), ListMark::Nothing);
        assert_eq!(
            list_mark(Some("  ")),
            ListMark::Nothing,
            "blank = unclassified"
        );

        // Every list goes through `env_marker`; no list draws a tinted `env_plate` any more.
        let lists = [
            ("sidebar_tree.rs", code(include_str!("sidebar_tree.rs"))),
            ("tunnels_view.rs", code(include_str!("tunnels_view.rs"))),
            ("workspace.rs", code(include_str!("workspace.rs"))),
        ];
        for (file, src) in lists {
            assert!(src.contains("env_marker("), "{file} lists use env_marker");
            for args in env_plate_calls(src) {
                assert!(
                    !args.trim_end().ends_with("false"),
                    "{file}: tinted env_plate({args}) in a list; use env_marker"
                );
            }
        }
    }

    /// ENV_COLOUR_R1 §8.3: the filled PROD surfaces are unchanged (strip, tab, palette, confirmations, auth card,
    /// editor header, status bar).
    #[test]
    fn filled_environment_surfaces_are_unchanged() {
        let sites: [(&str, &str, &str); 9] = [
            (
                "identity strip",
                code(include_str!("terminal_view.rs")),
                "crate::workspace::env_plate(&env, true)",
            ),
            (
                "reconnect card",
                code(include_str!("terminal_view.rs")),
                "crate::workspace::env_plate(\"prod\", true)",
            ),
            // The tab's PROD plate was tinted before ENV_COLOUR_R1 and stays exactly as it was.
            (
                "tab",
                code(include_str!("workspace.rs")),
                ".when(prod, |d| d.child(plate(\"PROD\".into(), color::PROD, false)))",
            ),
            // Palette rows: filled for PROD (Enter would connect there).
            (
                "palette",
                code(include_str!("workspace.rs")),
                "env_plate(e, prod)",
            ),
            (
                "close confirmation",
                code(include_str!("workspace.rs")),
                ".when(prod, |d| d.child(env_plate(\"prod\", true)))",
            ),
            (
                "status bar",
                code(include_str!("workspace.rs")),
                "left.child(env_plate(&env, true))",
            ),
            (
                "tree confirmation",
                code(include_str!("sidebar_tree.rs")),
                ".when(prod, |d| d.child(env_plate(\"prod\", true)))",
            ),
            (
                "auth card",
                code(include_str!("auth_card.rs")),
                "crate::workspace::env_plate(\"prod\", true)",
            ),
            (
                "editor header",
                code(include_str!("session_editor.rs")),
                "self.env.as_deref().map(|e| env_plate(e, true))",
            ),
        ];
        for (what, src, needle) in sites {
            assert!(src.contains(needle), "{what}: expected `{needle}`");
        }
    }

    /// ENV_COLOUR_R1 §8.5: the card edge is PROD-only; the group summary lists PROD first.
    #[test]
    fn only_prod_cards_have_an_edge_and_the_summary_leads_with_prod() {
        assert_eq!(card_edge(Some("prod")), Some(color::PROD_MARK));
        assert_eq!(card_edge(Some("production")), Some(color::PROD_MARK));
        for v in [Some("staging"), Some("lab"), Some("dmz"), None] {
            assert_eq!(card_edge(v), None, "{v:?}");
        }
        let host = |name: &str, env: Option<&str>| {
            let mut e = myxterm_sessions::entry(name, "192.0.2.1", None, None);
            e.environment = env.map(str::to_string);
            e
        };
        // DC-West read "4 staging · 1 prod" before.
        let west = [
            host("api-gw-1", Some("staging")),
            host("api-gw-2", Some("staging")),
            host("dmz-1", Some("dmz")),
            host("k8s-node-04", Some("prod")),
            host("lab-1", Some("lab")),
            host("mosh-edge", Some("stg")),
            host("plain", None),
        ];
        let words: Vec<(String, usize)> = env_summary(&west)
            .into_iter()
            .map(|(w, _, n)| (w, n))
            .collect();
        assert_eq!(
            words,
            [
                ("prod".to_string(), 1),
                ("staging".to_string(), 3),
                ("lab".to_string(), 1),
                ("dmz".to_string(), 1)
            ]
        );
    }
}

/// The Hosts page as a user sees it: the real workspace in GPUI's test window, with saved sessions in a throw-away
/// profile (HOME and the config folders of the test process point at a temporary directory; nextest runs each test
/// in its own process).
#[cfg(test)]
mod hosts_ui_tests {
    use super::*;
    use gpui::{
        Modifiers, ScrollDelta, ScrollEvent, TestAppContext, TouchPhase, VisualTestContext,
    };

    /// The environment variable that marks the child process running in a throw-away profile.
    const PROFILE: &str = "MYXTERM_TEST_PROFILE";

    /// Runs test `name` of this binary in a child process whose home and config folders are a fresh temporary
    /// directory, so the workspace reads nothing of the user's own profile and writes nothing into it.
    pub(super) fn in_profile(name: &str) {
        let leaf = name.rsplit("::").next().unwrap_or(name);
        let dir =
            std::env::temp_dir().join(format!("myxterm-hosts-ui-{}-{leaf}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp profile");
        let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                name,
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(PROFILE, &dir)
            .env("HOME", &dir)
            .env("USERPROFILE", &dir)
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env("APPDATA", dir.join("appdata"))
            .env("LOCALAPPDATA", dir.join("localappdata"))
            .output()
            .expect("run the test in a child process");
        let _ = std::fs::remove_dir_all(&dir);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.status.success() && text.contains("1 passed"),
            "{name}:\n{text}"
        );
    }

    fn profile(sessions: usize) {
        let dir = std::path::PathBuf::from(
            std::env::var_os(PROFILE).expect("run by in_profile, never on its own"),
        );
        let data = myxterm_sessions::data_dir().expect("data dir");
        assert!(
            data.starts_with(&dir),
            "not the throw-away profile: {data:?}"
        );
        std::fs::create_dir_all(&data).expect("data dir");
        let mut store = Store::load(data.join("sessions.toml")).expect("store");
        for i in 0..sessions {
            store
                .add(Entry {
                    name: format!("imported-{i:03}"),
                    host: format!("10.0.{}.{}", i / 200, i % 200 + 1),
                    folder: vec![format!("Imported {}", i / 100)],
                    ..Entry::default()
                })
                .expect("add");
        }
    }

    pub(super) fn open(
        cx: &mut TestAppContext,
        sessions: usize,
    ) -> (Entity<Workspace>, &mut VisualTestContext) {
        profile(sessions);
        let (ws, cx) = cx.add_window_view(Workspace::new);
        cx.simulate_resize(gpui::size(px(1024.0), px(700.0)));
        cx.run_until_parked();
        (ws, cx)
    }

    #[test]
    fn the_hosts_cards_scroll_with_the_wheel() {
        in_profile("workspace::hosts_ui_tests::cards_scroll");
    }

    /// REG-134 (BUG-080), B14: 300 saved sessions in Cards view (200 cards drawn): the wheel over the cards moves
    /// them. QA saw them stay put over RDP on Windows; drawn here by the real workspace, they scroll.
    #[gpui::test]
    #[ignore = "runs in a throw-away profile, started by the_hosts_cards_scroll_with_the_wheel"]
    fn cards_scroll(cx: &mut TestAppContext) {
        let (ws, cx) = open(cx, 300);
        ws.update(cx, |ws, cx| {
            ws.home_list = Some(false);
            cx.notify();
        });
        cx.run_until_parked();
        let at = gpui::point(px(640.0), px(400.0));
        cx.simulate_mouse_move(at, None, Modifiers::none());
        let (offset, max, bounds) = ws.read_with(cx, |ws, _| {
            (
                ws.home_scroll.offset(),
                ws.home_scroll.max_offset(),
                ws.home_scroll.bounds(),
            )
        });
        eprintln!("before: offset {offset:?} max {max:?} bounds {bounds:?}");
        cx.simulate_event(ScrollEvent {
            position: at,
            delta: ScrollDelta::Lines(gpui::point(0.0, -5.0)),
            modifiers: Modifiers::none(),
            touch_phase: TouchPhase::Moved,
            ..Default::default()
        });
        cx.run_until_parked();
        let after = ws.read_with(cx, |ws, _| ws.home_scroll.offset());
        eprintln!("after wheel: {after:?}");
        assert!(after.y < px(0.0), "the wheel moves the cards");
    }

    /// The scroll position of the Hosts page's cards (or of its list), its end, and the visible height.
    fn scrolled(ws: &Entity<Workspace>, cx: &mut VisualTestContext, list: bool) -> (f32, f32, f32) {
        ws.read_with(cx, |ws, _| {
            let h = if list {
                ws.home_list_scroll.0.borrow().base_handle.clone()
            } else {
                ws.home_scroll.clone()
            };
            (
                f32::from(h.offset().y),
                f32::from(h.max_offset().y),
                f32::from(h.bounds().size.height),
            )
        })
    }

    fn press(cx: &mut VisualTestContext, key: &str) {
        cx.simulate_keystrokes(key);
        cx.run_until_parked();
    }

    /// REG-134 (BUG-080), B14: with 300 imported sessions in Cards view, PageDown did nothing (the search box has the
    /// keyboard on the Hosts page and nothing paged). The wheel moves the cards (QA saw it stay put over RDP on
    /// Windows; here it scrolls), and PageDown / PageUp in the search box move the cards, or the list, by a page,
    /// never past either end. End and Home stay the search box's caret keys.
    #[gpui::test]
    #[ignore = "runs in a throw-away profile, started by the_hosts_page_keys_page_the_cards_and_the_list"]
    fn cards_page_keys(cx: &mut TestAppContext) {
        let (ws, cx) = open(cx, 300);
        for list in [false, true] {
            ws.update_in(cx, |ws, window, cx| {
                ws.home_list = Some(list);
                window.focus(&ws.home_focus, cx);
                cx.notify();
            });
            cx.run_until_parked();
            let (top, max, page) = scrolled(&ws, cx, list);
            assert!(
                top == 0.0 && max > page && page > 100.0,
                "{list}: {top} {max} {page}"
            );
            press(cx, "pagedown");
            let (one, _, _) = scrolled(&ws, cx, list);
            assert_eq!(one, -(page - ROW_H), "{list}: one page less a row");
            press(cx, "pageup");
            assert_eq!(scrolled(&ws, cx, list).0, 0.0, "{list}: back at the top");
            for _ in 0..200 {
                cx.simulate_keystrokes("pagedown");
            }
            cx.run_until_parked();
            assert_eq!(scrolled(&ws, cx, list).0, -max, "{list}: stops at the end");
            press(cx, "pageup");
            assert!(scrolled(&ws, cx, list).0 > -max, "{list}");
        }
        assert!(
            ws.read_with(cx, |ws, cx| ws.home_filter.read(cx).text().is_empty()),
            "the page keys type nothing into the search"
        );
    }

    #[test]
    fn the_credentials_tab_counts_follow_the_sessions_file() {
        in_profile("workspace::hosts_ui_tests::usage_follows_the_sessions_file");
    }

    /// BUG-089: with the Credentials tab open, a Telnet session saved with a credential left its row at "used by 0
    /// sessions" (the counts were taken only when the tab was opened from the menu). Every change of the sessions
    /// file now reaches the open tab and the sign-in cards' count.
    #[gpui::test]
    #[ignore = "runs in a throw-away profile, started by the_credentials_tab_counts_follow_the_sessions_file"]
    fn usage_follows_the_sessions_file(cx: &mut TestAppContext) {
        let (ws, cx) = open(cx, 0);
        ws.update_in(cx, |ws, window, cx| ws.open_credentials(window, cx));
        cx.run_until_parked();
        let shown = |cx: &mut VisualTestContext| {
            ws.read_with(cx, |ws, cx| {
                ws.tabs
                    .iter()
                    .find_map(|t| match t {
                        Tab::Credentials(v) => Some(v.read(cx).used_by("c-telnet")),
                        _ => None,
                    })
                    .expect("the Credentials tab")
            })
        };
        assert_eq!(shown(cx), 0);
        let id = ws.update(cx, |ws, cx| {
            let e = Entry {
                name: "sw1".into(),
                host: "192.0.2.7".into(),
                kind: Kind::Telnet,
                credential: Some("c-telnet".into()),
                ..Entry::default()
            };
            let id = ws.store.as_mut().expect("store").add(e).expect("add");
            cx.notify();
            id
        });
        cx.run_until_parked();
        assert_eq!(shown(cx), 1, "the open tab counts the Telnet session");
        assert_eq!(crate::vault_io::sessions_using("c-telnet"), 1);
        ws.update(cx, |ws, cx| {
            let store = ws.store.as_mut().expect("store");
            let mut e = store.get(&id).expect("saved").clone();
            e.credential = None;
            store.update(e).expect("update");
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(
            shown(cx),
            0,
            "and forgets it when the session stops using it"
        );
        assert_eq!(crate::vault_io::sessions_using("c-telnet"), 0);
    }

    #[test]
    fn the_hosts_page_keys_page_the_cards_and_the_list() {
        in_profile("workspace::hosts_ui_tests::cards_page_keys");
    }

    #[test]
    fn page_offsets_stay_within_the_column() {
        assert_eq!(paged_offset(0.0, 1000.0, 400.0, true), -(400.0 - ROW_H));
        assert_eq!(paged_offset(-900.0, 1000.0, 400.0, true), -1000.0);
        assert_eq!(paged_offset(-100.0, 1000.0, 400.0, false), 0.0);
        assert_eq!(
            paged_offset(0.0, 0.0, 400.0, true),
            0.0,
            "nothing to scroll"
        );
        assert_eq!(
            paged_offset(0.0, 1000.0, 10.0, true),
            -ROW_H,
            "a tiny window still moves"
        );
    }
}

/// REG-146 (BUG-091): the close sheet names, and closes, exactly the tabs the user asked to close, whatever happens to
/// the other tabs while it is open. The real workspace in GPUI's test window, in a throw-away profile; the live tabs
/// are SSH panes whose stream never opens (no network).
/// QA (build 6704788): dragging the scrollbar thumb of a terminal tab in the real workspace.
#[cfg(test)]
mod scrollbar_ui_tests {
    use super::hosts_ui_tests::{in_profile, open};
    use super::*;
    use gpui::{Modifiers, MouseButton, TestAppContext};

    #[test]
    fn the_thumb_drags_in_a_workspace_tab() {
        in_profile("workspace::scrollbar_ui_tests::thumb_drag_child");
    }

    #[gpui::test]
    #[ignore = "runs in a throw-away profile, started by the_thumb_drags_in_a_workspace_tab"]
    fn thumb_drag_child(cx: &mut TestAppContext) {
        let (ws, cx) = open(cx, 0);
        let out: Vec<u8> = (1..=500)
            .map(|i| format!("{i}\r\n"))
            .collect::<String>()
            .into_bytes();
        let term = ws.update_in(cx, |ws, window, cx| {
            // A stream that never opens (see close_guard_ui_tests::live_tab): only the seeded output is shown.
            let spec = StreamSpec {
                connecting: None,
                connect: Box::new(|| {
                    loop {
                        std::thread::park();
                    }
                }),
            };
            let view = TerminalView::open_stream_seeded(
                spec,
                Identity::Telnet {
                    host: "127.0.0.1".into(),
                    port: 23,
                },
                &out,
                cx,
            )
            .expect("view");
            let pane = Pane {
                view: view.clone(),
                session: None,
                files: None,
                conn: None,
                link: None,
                dock: Some(false),
                auto_dock: false,
            };
            ws.tabs.push(Tab::Terminal(TermTab::single(pane, cx)));
            let i = ws.tabs.len() - 1;
            ws.activate(i, window, cx);
            view
        });
        cx.run_until_parked();
        let (offset, thumb, _) = term.read_with(cx, |t, _| t.scrollbar_probe());
        assert_eq!(offset, 0);
        let thumb = thumb.expect("a thumb: the tab has history");
        cx.simulate_mouse_move(thumb, None, Modifiers::none());
        cx.simulate_mouse_down(thumb, MouseButton::Left, Modifiers::none());
        assert!(
            term.read_with(cx, |t, _| t.scrollbar_probe().2),
            "the press grabs the thumb"
        );
        let mut y = thumb.y;
        let mut last = 0;
        for step in 0..5 {
            y -= px(20.0);
            cx.simulate_mouse_move(
                gpui::point(thumb.x, y),
                MouseButton::Left,
                Modifiers::none(),
            );
            let now = term.read_with(cx, |t, _| t.scrollbar_probe().0);
            assert!(now > last, "step {step} up: {last} -> {now}");
            last = now;
        }
        for step in 0..3 {
            y += px(20.0);
            cx.simulate_mouse_move(
                gpui::point(thumb.x, y),
                MouseButton::Left,
                Modifiers::none(),
            );
            let now = term.read_with(cx, |t, _| t.scrollbar_probe().0);
            assert!(now < last, "step {step} down: {last} -> {now}");
            last = now;
        }
        cx.simulate_mouse_up(
            gpui::point(thumb.x, y),
            MouseButton::Left,
            Modifiers::none(),
        );
        assert!(
            !term.read_with(cx, |t, _| t.scrollbar_probe().2),
            "released"
        );
        cx.simulate_mouse_move(gpui::point(thumb.x, y - px(100.0)), None, Modifiers::none());
        assert_eq!(term.read_with(cx, |t, _| t.scrollbar_probe().0), last);
    }
}

#[cfg(test)]
mod close_guard_ui_tests {
    use super::hosts_ui_tests::{in_profile, open};
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};

    /// Opens a live SSH tab for a new saved session `name` (environment `env`) at the end; returns its key.
    fn live_tab(
        ws: &mut Workspace,
        name: &str,
        env: Option<&str>,
        cx: &mut Context<Workspace>,
    ) -> u64 {
        let host = format!("{name}.example.test");
        let id = ws
            .store
            .as_mut()
            .expect("store")
            .add(Entry {
                name: name.into(),
                host: host.clone(),
                environment: env.map(str::to_string),
                ..Entry::default()
            })
            .expect("add");
        // A stream that never opens: the session's reader thread waits in `connect` for good, so it never posts a
        // notice. A notice (output, or the end of stream once the tab closes) would wake the view's task from a
        // thread GPUI's test scheduler doesn't own, which it rejects as non-deterministic. The pane stays live (not
        // exited) until the tab closes; the parked thread ends with this child test process.
        let spec = StreamSpec {
            connecting: None,
            connect: Box::new(|| {
                loop {
                    std::thread::park();
                }
            }),
        };
        let target = crate::connect::parse(&format!("ops@{host}")).expect("target");
        let view = TerminalView::open_stream(spec, Identity::Ssh(target), cx).expect("view");
        let pane = Pane {
            view,
            session: Some(id),
            files: None,
            conn: None,
            link: None,
            dock: Some(false),
            auto_dock: false,
        };
        let tab = TermTab::single(pane, cx);
        let key = tab.uid;
        ws.tabs.push(Tab::Terminal(tab));
        key
    }

    fn index(ws: &Entity<Workspace>, cx: &mut VisualTestContext, key: u64) -> Option<usize> {
        ws.read_with(cx, |ws, _| ws.tab_index(key))
    }

    /// The open sheet's title and whether it is a PROD sheet; `None`: no sheet is shown.
    fn sheet(ws: &Entity<Workspace>, cx: &mut VisualTestContext) -> Option<(String, bool)> {
        ws.read_with(cx, |ws, cx| {
            let tabs = ws.pending_tabs()?;
            let s = ws.close_sheet_text(&tabs, cx);
            Some((s.title, s.prod))
        })
    }

    fn keys(ws: &Entity<Workspace>, cx: &mut VisualTestContext) -> Vec<u64> {
        ws.read_with(cx, |ws, _| ws.tabs.iter().map(Tab::key).collect())
    }

    fn close_at(ws: &Entity<Workspace>, cx: &mut VisualTestContext, key: u64) {
        let i = index(ws, cx, key).expect("open");
        ws.update_in(cx, |ws, window, cx| ws.request_close(vec![i], window, cx));
        cx.run_until_parked();
    }

    fn confirm(ws: &Entity<Workspace>, cx: &mut VisualTestContext) {
        ws.update_in(cx, |ws, window, cx| ws.confirm_pending(window, cx));
        cx.run_until_parked();
    }

    /// A tab that goes by itself (its shell exited, closed from elsewhere): `Workspace::close`.
    fn gone_by_itself(ws: &Entity<Workspace>, cx: &mut VisualTestContext, key: u64) {
        let i = index(ws, cx, key).expect("open");
        ws.update_in(cx, |ws, window, cx| ws.close(i, window, cx));
        cx.run_until_parked();
    }

    #[test]
    fn no_two_tabs_share_a_key() {
        in_profile("workspace::close_guard_ui_tests::keys_child");
    }

    /// QA (Linux): About was opened first (to read the build), later terminal tabs; closing the live PROD tab showed
    /// "Close “About MyXterm”?" with no live session. The fifth terminal tab's key used to be About's.
    #[gpui::test]
    #[ignore = "runs in a throw-away profile, started by no_two_tabs_share_a_key"]
    fn keys_child(cx: &mut TestAppContext) {
        let (ws, cx) = open(cx, 0);
        ws.update_in(cx, |ws, window, cx| ws.open_about(window, cx));
        let mut prod = Vec::new();
        for n in 0..12 {
            ws.update_in(cx, |ws, window, cx| {
                prod.push(live_tab(ws, &format!("prod-{n}"), Some("prod"), cx));
                if n == 3 {
                    ws.open_credentials(window, cx);
                }
                if n == 7 {
                    ws.open_keys(window, cx);
                }
            });
        }
        cx.run_until_parked();
        let all = keys(&ws, cx);
        let mut unique = all.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(
            unique.len(),
            all.len(),
            "every tab has its own key: {all:x?}"
        );
        // A key handed out later is never one of an open tab's.
        let later: Vec<u64> = ws.update(cx, |_, cx| (0..500).map(|_| next_tab_uid(cx)).collect());
        assert!(later.iter().all(|k| !all.contains(k)));
        for (n, key) in prod.into_iter().enumerate() {
            close_at(&ws, cx, key);
            let (title, is_prod) = sheet(&ws, cx).expect("a live tab asks first");
            assert!(title.contains(&format!("prod-{n}")), "{n}: {title}");
            assert!(is_prod, "{n}");
            confirm(&ws, cx);
            assert_eq!(index(&ws, cx, key), None, "{n}: the PROD tab closed");
            assert!(
                ws.read_with(cx, |ws, _| ws
                    .tabs
                    .iter()
                    .any(|t| matches!(t, Tab::About(_)))),
                "{n}: About stays"
            );
        }
    }

    #[test]
    fn the_sheet_closes_its_tab_after_other_tabs_change() {
        in_profile("workspace::close_guard_ui_tests::others_change_child");
    }

    /// Sheet open for the PROD tab; meanwhile a tab before it closes by itself (indices shift), a live tab opens and
    /// the PROD tab is dragged to another place. The sheet still names the PROD tab; confirming closes it and only it.
    #[gpui::test]
    #[ignore = "runs in a throw-away profile, started by the_sheet_closes_its_tab_after_other_tabs_change"]
    fn others_change_child(cx: &mut TestAppContext) {
        let (ws, cx) = open(cx, 0);
        let (stg, quiet, prod) = ws.update_in(cx, |ws, window, cx| {
            ws.open_about(window, cx);
            let stg = live_tab(ws, "stg-web", Some("staging"), cx);
            let quiet = live_tab(ws, "lab-sw", Some("lab"), cx);
            let prod = live_tab(ws, "prod-db", Some("prod"), cx);
            (stg, quiet, prod)
        });
        cx.run_until_parked();
        close_at(&ws, cx, prod);
        assert!(sheet(&ws, cx).expect("asks").0.contains("prod-db"));
        // A tab before it goes by itself: every index after it shifts.
        gone_by_itself(&ws, cx, quiet);
        let (title, is_prod) = sheet(&ws, cx).expect("still asks");
        assert!(title.contains("prod-db") && is_prod, "{title}");
        // A live tab opens, and the PROD tab is dragged to the front.
        let new = ws.update(cx, |ws, cx| live_tab(ws, "prod-new", Some("prod"), cx));
        let from = index(&ws, cx, prod).expect("open");
        ws.update(cx, |ws, cx| ws.move_tab(from, 1, cx));
        cx.run_until_parked();
        let (title, _) = sheet(&ws, cx).expect("still asks");
        assert!(title.contains("prod-db"), "{title}");
        confirm(&ws, cx);
        assert_eq!(
            index(&ws, cx, prod),
            None,
            "the PROD tab asked about closed"
        );
        assert!(index(&ws, cx, stg).is_some(), "the other live tab stays");
        assert!(
            index(&ws, cx, new).is_some(),
            "a tab opened meanwhile stays"
        );
        assert!(ws.read_with(cx, |ws, _| {
            ws.tabs.iter().any(|t| matches!(t, Tab::About(_)))
        }));
        assert!(sheet(&ws, cx).is_none());

        // "Close other tabs" style: two tabs asked; one goes by itself, the sheet now names the other and closes it.
        let a = ws.update(cx, |ws, cx| live_tab(ws, "prod-a", Some("prod"), cx));
        let (ia, inew) = (index(&ws, cx, a).unwrap(), index(&ws, cx, new).unwrap());
        ws.update_in(cx, |ws, window, cx| {
            ws.request_close(vec![ia, inew], window, cx)
        });
        cx.run_until_parked();
        gone_by_itself(&ws, cx, a);
        let (title, _) = sheet(&ws, cx).expect("still asks for the other one");
        assert!(title.contains("prod-new"), "{title}");
        confirm(&ws, cx);
        assert_eq!(index(&ws, cx, new), None);
        assert!(index(&ws, cx, stg).is_some(), "never closed: not asked");
    }

    #[test]
    fn the_sheet_goes_away_when_its_tab_is_gone() {
        in_profile("workspace::close_guard_ui_tests::target_gone_child");
    }

    /// Sheet open for the PROD tab; the PROD tab goes by itself. The sheet goes away, and a confirm that still
    /// arrives (a click already on its way) closes nothing.
    #[gpui::test]
    #[ignore = "runs in a throw-away profile, started by the_sheet_goes_away_when_its_tab_is_gone"]
    fn target_gone_child(cx: &mut TestAppContext) {
        let (ws, cx) = open(cx, 0);
        let (stg, prod) = ws.update_in(cx, |ws, window, cx| {
            let stg = live_tab(ws, "stg-web", Some("staging"), cx);
            let prod = live_tab(ws, "prod-db", Some("prod"), cx);
            ws.open_about(window, cx);
            (stg, prod)
        });
        cx.run_until_parked();
        close_at(&ws, cx, prod);
        assert!(sheet(&ws, cx).is_some());
        gone_by_itself(&ws, cx, prod);
        assert!(sheet(&ws, cx).is_none(), "nothing left to ask about");
        assert!(ws.read_with(cx, |ws, _| ws.pending_close.is_none()));
        let before = keys(&ws, cx);
        confirm(&ws, cx);
        assert_eq!(keys(&ws, cx), before, "nothing closes");
        assert!(index(&ws, cx, stg).is_some());

        // A quit's sheet counts the tabs open now, a PROD tab opened after the question included.
        let ok = ws.update_in(cx, |ws, window, cx| ws.request_quit(window, cx));
        assert!(!ok, "a live tab asks before quitting");
        let p2 = ws.update(cx, |ws, cx| live_tab(ws, "prod-late", Some("prod"), cx));
        cx.run_until_parked();
        let hosts = ws.read_with(cx, |ws, cx| {
            let s = ws.close_sheet_text(&ws.pending_tabs().expect("quit sheet"), cx);
            assert!(s.prod, "the PROD tab opened meanwhile is counted");
            s.hosts.len()
        });
        assert_eq!(hosts, 2);
        // The PROD tab goes again: the quit stays a quit (Cancel / Quit), never silently dropped.
        gone_by_itself(&ws, cx, p2);
        assert!(sheet(&ws, cx).is_some());
        assert!(ws.read_with(cx, |ws, _| ws.pending_quit));
    }
}
