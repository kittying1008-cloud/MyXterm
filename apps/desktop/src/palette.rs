//! The command list shared by the command bar, the menus (in-window and macOS) and the command palette, and the
//! palette's fuzzy matcher. One list, so they can never disagree about what exists or which shortcut it has.

use crate::host_index::HostHits;
use crate::platform::key;
use crate::*;

pub struct Cmd {
    pub id: &'static str,
    pub section: &'static str,
    pub icon: &'static str,
    pub label: &'static str,
    /// Shortcut text for this platform ("" when none).
    pub shortcut: &'static str,
    pub action: fn() -> Box<dyn gpui::Action>,
    /// Shown in its menu. `false`: palette only (a menu is at its 12-row cap).
    pub menu: bool,
}

/// The in-window menus (Windows/Linux) and the native macOS menus, in menu-bar order (DES-006).
pub const MENUS: [&str; 6] = ["会话", "编辑", "视图", "窗格", "工具", "帮助"];

/// Every app command, grouped by `section` (one of [`MENUS`]) in menu order. The command bar, the menus, the macOS
/// menu bar and the palette are all built from this one list.
pub fn commands() -> Vec<Cmd> {
    macro_rules! c {
        ($id:literal, $sec:literal, $icon:literal, $label:literal, $short:expr, $action:expr) => {
            Cmd {
                id: $id,
                section: $sec,
                icon: $icon,
                label: $label,
                shortcut: $short,
                action: || Box::new($action),
                menu: true,
            }
        };
    }
    // Palette only: same row, not in the menu.
    macro_rules! p {
        ($($t:tt)*) => {
            Cmd {
                menu: false,
                ..c!($($t)*)
            }
        };
    }
    vec![
        c!(
            "a-new",
            "会话",
            "plus",
            "新建会话…",
            key("⌘N", "Ctrl+Shift+N"),
            NewSession
        ),
        c!("a-connect", "会话", "bolt", "连接…", "", QuickConnect),
        c!(
            "a-local",
            "会话",
            "terminal",
            "新建本地终端",
            key("⌘T", "Ctrl+Shift+T"),
            NewTab
        ),
        c!(
            "a-hosts",
            "会话",
            "home",
            "转到主机列表",
            key("⌘⇧H", "Ctrl+Shift+H"),
            ShowHosts
        ),
        c!(
            "a-edit",
            "会话",
            "gear",
            "编辑所选会话…",
            key("⌘E", "Ctrl+Shift+E"),
            EditSession
        ),
        c!(
            "a-dup",
            "会话",
            "copy",
            "复制所选会话",
            "",
            DuplicateSession
        ),
        c!(
            "a-actions",
            "会话",
            "list",
            "会话操作…",
            "⇧F10",
            SessionActions
        ),
        c!(
            "a-imp-moba",
            "会话",
            "import",
            "从 MobaXterm 导入…",
            "",
            ImportMobaXterm
        ),
        c!(
            "a-imp-putty",
            "会话",
            "import",
            "从 PuTTY 导入…",
            "",
            ImportPutty
        ),
        c!(
            "a-imp-crt",
            "会话",
            "import",
            "从 SecureCRT 导入…",
            "",
            ImportSecureCrt
        ),
        c!(
            "a-reconnect",
            "会话",
            "refresh",
            "重新连接此标签页",
            "",
            ReconnectDropped
        ),
        c!(
            "a-close",
            "会话",
            "close",
            "关闭标签页或窗格",
            key("⌘W", "Ctrl+Shift+W"),
            CloseTab
        ),
        c!(
            "a-copy",
            "编辑",
            "copy",
            "复制",
            key("⌘C", "Ctrl+Shift+C"),
            Copy
        ),
        c!(
            "a-paste",
            "编辑",
            "file",
            "粘贴",
            key("⌘V", "Ctrl+Shift+V"),
            Paste
        ),
        c!(
            "a-find",
            "编辑",
            "search",
            "搜索终端历史",
            key("⌘F", "Ctrl+Shift+F"),
            Find
        ),
        // TERM-014: save the output on demand, right above Clear scrollback (people save, then clear; R1 Q7).
        c!(
            "a-save-out",
            "编辑",
            "download",
            "保存输出到文件…",
            "",
            SaveOutput
        ),
        c!(
            "a-save-html",
            "编辑",
            "download",
            "将输出保存为 HTML…",
            "",
            SaveOutputHtml
        ),
        p!(
            "a-save-screen",
            "编辑",
            "download",
            "保存当前屏幕到文件…",
            "",
            SaveScreen
        ),
        c!(
            "a-prev-prompt",
            "编辑",
            "arrow-up",
            "上一个命令提示符",
            key("⌘↑", "Ctrl+Shift+PgUp"),
            PrevPrompt
        ),
        c!(
            "a-next-prompt",
            "编辑",
            "arrow-down",
            "下一个命令提示符",
            key("⌘↓", "Ctrl+Shift+PgDn"),
            NextPrompt
        ),
        c!(
            "a-copy-output",
            "编辑",
            "copy",
            "复制上一条命令的输出",
            "",
            CopyLastOutput
        ),
        c!("a-links", "编辑", "link", "屏幕中的链接…", "", FocusLinks),
        c!(
            "a-clear",
            "编辑",
            "refresh",
            "清空终端历史",
            key("⌘⇧K", "Ctrl+Alt+K"),
            ClearScrollback
        ),
        c!(
            "a-palette",
            "编辑",
            "search",
            "搜索或连接…",
            key("⌘K", "Ctrl+Shift+K"),
            OpenPalette
        ),
        // Tab order (the Pane menu is full at 12 rows).
        // Palette only (Edit is at its 12-row cap): also in the tab menu and on their shortcuts.
        p!(
            "a-tab-left",
            "编辑",
            "chevron-left",
            "标签页向左移动",
            crate::tab_menu::MOVE_LEFT_SHORTCUT,
            MoveTabLeft
        ),
        p!(
            "a-tab-right",
            "编辑",
            "chevron-right",
            "标签页向右移动",
            crate::tab_menu::MOVE_RIGHT_SHORTCUT,
            MoveTabRight
        ),
        c!(
            "a-sidebar",
            "视图",
            "sidebar",
            "会话侧栏",
            key("⌘B", "Ctrl+Shift+B"),
            ToggleSidebar
        ),
        c!(
            "a-files",
            "视图",
            "panel-right",
            "文件面板",
            key("⌘⇧L", "Ctrl+Shift+L"),
            ToggleFiles
        ),
        c!(
            "a-files-auto",
            "视图",
            "panel-right",
            "自动打开文件面板",
            "",
            ToggleFilesAuto
        ),
        c!(
            "a-bar-pin",
            "视图",
            "pin",
            "固定或取消固定命令栏",
            "",
            ToggleCommandBar
        ),
        c!(
            "a-bar-labels",
            "视图",
            "list",
            "命令栏按钮文字",
            "",
            ToggleCommandBarLabels
        ),
        c!(
            "a-zoom-in",
            "视图",
            "plus",
            "放大",
            key("⌘=", "Ctrl+="),
            ZoomIn
        ),
        c!(
            "a-zoom-out",
            "视图",
            "minus",
            "缩小",
            key("⌘-", "Ctrl+-"),
            ZoomOut
        ),
        c!(
            "a-zoom-0",
            "视图",
            "refresh",
            "实际大小",
            key("⌘0", "Ctrl+0"),
            ZoomReset
        ),
        c!(
            "a-theme-system",
            "视图",
            "eye",
            "主题：跟随系统",
            "",
            ThemeSystem
        ),
        c!("a-theme-dark", "视图", "eye", "主题：深色", "", ThemeDark),
        c!("a-theme-light", "视图", "eye", "主题：浅色", "", ThemeLight),
        c!(
            "a-theme-hc",
            "视图",
            "eye",
            "主题：高对比度",
            "",
            ThemeHighContrast
        ),
        c!(
            "a-split-r",
            "窗格",
            "split-right",
            "向右分屏",
            crate::tab_menu::SPLIT_RIGHT_SHORTCUT,
            SplitRight
        ),
        c!(
            "a-split-d",
            "窗格",
            "split-down",
            "向下分屏",
            crate::tab_menu::SPLIT_DOWN_SHORTCUT,
            SplitDown
        ),
        c!("a-layout", "窗格", "grid", "更改分屏布局", "", CycleLayout),
        // Palette only: the Pane menu is at its 12-row cap; double-click on a divider is the pointer route.
        p!(
            "a-size-eq",
            "窗格",
            "columns",
            "平均分配窗格大小",
            "",
            EqualPaneSizes
        ),
        // Keyboard resize of the focused pane's divider (5 % a step). ⌃⌘ arrows on macOS; Windows and Linux have no safe
        // chord for it (UI_SPEC §6 amendment, BUG-048), so these rows and dragging the divider are the routes there.
        p!(
            "a-size-l",
            "窗格",
            "chevron-left",
            "分隔线向左移动",
            key("⌃⌘←", ""),
            ResizePaneLeft
        ),
        p!(
            "a-size-r",
            "窗格",
            "chevron-right",
            "分隔线向右移动",
            key("⌃⌘→", ""),
            ResizePaneRight
        ),
        p!(
            "a-size-u",
            "窗格",
            "chevron-up",
            "分隔线向上移动",
            key("⌃⌘↑", ""),
            ResizePaneUp
        ),
        p!(
            "a-size-d",
            "窗格",
            "chevron-down",
            "分隔线向下移动",
            key("⌃⌘↓", ""),
            ResizePaneDown
        ),
        c!(
            "a-next",
            "窗格",
            "chevron-right",
            "下一个窗格",
            key("⌘]", "Alt+]"),
            NextPane
        ),
        c!(
            "a-prev",
            "窗格",
            "chevron-left",
            "上一个窗格",
            key("⌘[", "Alt+["),
            PrevPane
        ),
        // TERM-014: per pane; the strip shows LOG while it runs.
        c!(
            "a-log",
            "窗格",
            "file",
            "开始或停止记录日志",
            "",
            ToggleLogging
        ),
        c!(
            "a-next-tab",
            "窗格",
            "chevron-right",
            "下一个标签页",
            key("⌘⇧]", "Ctrl+PageDown"),
            NextTab
        ),
        c!(
            "a-prev-tab",
            "窗格",
            "chevron-left",
            "上一个标签页",
            key("⌘⇧[", "Ctrl+PgUp"),
            PrevTab
        ),
        c!(
            "a-tabs",
            "窗格",
            "list",
            "转到已打开的标签页…",
            "",
            ShowOpenTabs
        ),
        c!(
            "a-notes",
            "窗格",
            "close",
            "关闭窗格提示",
            "",
            DismissPaneNotes
        ),
        c!(
            "a-rename-tab",
            "窗格",
            "file",
            "重命名标签页…",
            crate::tab_menu::RENAME_SHORTCUT,
            RenameTab
        ),
        // TAB_MENU_R1: the active tab's context menu from the keyboard (inside a terminal Shift+F10 is the shell's).
        c!(
            "a-tab-actions",
            "窗格",
            "list",
            "标签页操作…",
            "",
            TabActions
        ),
        c!("a-creds", "工具", "key", "凭据", "", OpenCredentials),
        c!(
            "a-keys",
            "工具",
            "lock",
            "SSH 密钥与已知主机",
            "",
            OpenSshKeys
        ),
        c!("a-tunnels", "工具", "link", "隧道", "", OpenTunnels),
        c!("a-nettools", "工具", "globe", "网络工具", "", OpenNetTools),
        // AUTO-002: opens the tab with the sidebar selection; nothing runs from here.
        c!(
            "a-run-on",
            "工具",
            "server",
            "在多台主机上运行命令…",
            "",
            RunOnHosts
        ),
        c!(
            "a-multi",
            "工具",
            "multi-input",
            "同步输入",
            key("⌘⌥I", "Ctrl+Shift+I"),
            ToggleMultiInput
        ),
        c!(
            "a-xquartz",
            "工具",
            "monitor",
            "启动 XQuartz（X11）",
            "",
            StartXQuartz
        ),
        c!(
            "a-settings",
            "工具",
            "gear",
            "设置…",
            key("⌘,", "Ctrl+Shift+,"),
            OpenSettings
        ),
        // WS-001 (WORKSPACES_R1 Q8): Tools has room; the rest is palette only.
        c!(
            "a-save-ws",
            "工具",
            "download",
            "保存工作区…",
            "",
            SaveWorkspace
        ),
        c!(
            "a-workspaces",
            "工具",
            "grid",
            "工作区…",
            "",
            OpenWorkspaces
        ),
        p!(
            "a-save-template",
            "工具",
            "copy",
            "将标签页保存为模板…",
            "",
            SaveTemplate
        ),
        p!(
            "a-connect-cold",
            "工具",
            "plug",
            "连接所有符合条件的标签页",
            "",
            ConnectColdTabs
        ),
        // SFTP-005: the Session menu is at its 12-row cap, so this lives in Tools (and the palette, the dock header).
        c!(
            "a-commander",
            "工具",
            "columns",
            "在双栏文件管理器中打开",
            "",
            OpenCommander
        ),
        c!("a-updates", "帮助", "arrow-down", "更新…", "", OpenUpdates),
        c!(
            "a-check-updates",
            "帮助",
            "refresh",
            "检查更新",
            "",
            CheckForUpdates
        ),
        c!("a-about", "帮助", "info", "关于 MyXterm", "", OpenAbout),
    ]
}

/// Fuzzy score of `query` against `text` (higher is better), or `None` when some query word does not match.
/// Each space-separated word must appear as an ordered subsequence; contiguous runs and word starts score higher.
pub fn fuzzy_score(query: &str, text: &str) -> Option<i32> {
    fuzzy_lowered(&query.to_lowercase(), text)
}

/// [`fuzzy_score`] for a query that is already lower-cased (one query scored against many texts).
fn fuzzy_lowered(query: &str, text: &str) -> Option<i32> {
    let hay = text.to_lowercase();
    crate::host_index::score_lowered(query.split_whitespace(), &hay, hay.chars().count())
}

/// One palette row (UI_SPEC §3.2: one box, fixed groups).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    /// An open tab (index into the workspace's tabs): activating it switches to the tab.
    Tab(usize),
    /// A saved or imported session, by id. An open one focuses its tab, never a duplicate.
    Host(String),
    /// A command, by index into [`commands`].
    Command(usize),
    /// Connect to what was typed (`user@host`, an `ssh …` command or an `ssh://` URL).
    Connect(String),
    /// A saved workspace, by id: opens its tabs as cold tabs after the open ones (WS-001; nothing connects).
    Workspace(String),
    /// A template, by id: a new set of cold tabs from it.
    Template(String),
}

impl Item {
    /// The group caption the palette draws where the kind of row changes.
    pub fn group(&self, empty_query: bool) -> Option<&'static str> {
        match self {
            Item::Tab(_) => Some("已打开的标签页"),
            Item::Host(_) if empty_query => Some("最近主机"),
            Item::Host(_) => Some("主机"),
            Item::Command(_) => Some("命令"),
            Item::Workspace(_) | Item::Template(_) => Some("工作区"),
            Item::Connect(_) => None,
        }
    }
}

/// An open tab as the palette sees it (the workspace fills these in; the current tab and Hosts are left out).
#[derive(Clone, Debug, Default)]
pub struct TabRow {
    pub index: usize,
    pub title: String,
    /// `user@host`, or the shell for a local tab: what the tab is connected to.
    pub host: String,
    pub env: Option<String>,
    /// 0 = activated most recently.
    pub recency: usize,
}

/// What the palette lists from (borrowed from the workspace for one query).
pub struct Sources<'a> {
    pub tabs: &'a [TabRow],
    /// Saved sessions, then ~/.ssh/config imports.
    pub hosts: &'a [&'a myxterm_sessions::Entry],
    /// Recently opened session ids, newest first.
    pub recent: &'a [String],
    pub cmds: &'a [Cmd],
    /// Commands that can't act right now: hidden (a row that silently does nothing teaches distrust, R3 P6).
    pub hidden: &'a dyn Fn(&str) -> bool,
    /// Saved workspaces and templates (typed queries only; ranked after everything else, WORKSPACES_R1 Q8).
    pub workspaces: &'a [WorkspaceRow],
}

/// A saved workspace or template as the palette sees it.
#[derive(Clone, Debug, Default)]
pub struct WorkspaceRow {
    pub id: String,
    pub name: String,
    pub template: bool,
}

/// The curated commands of the empty state (design review R3 P1), in this order.
pub const EMPTY_COMMANDS: [&str; 6] = [
    "a-new",
    "a-local",
    "a-split-r",
    "a-files",
    "a-find",
    "a-settings",
];
/// Rows per group in the empty state.
pub const EMPTY_TABS: usize = 5;
pub const EMPTY_HOSTS: usize = 5;
/// At most this many rows for a typed query.
pub const MAX_ROWS: usize = 50;

/// The saved session a palette command ("Edit selected session…", "Duplicate…", "Session actions…") acts on: the one
/// selected when the palette opened, else the current selection; never the local shell row.
pub fn session_target(at_open: Option<&str>, now: Option<&str>) -> Option<String> {
    at_open
        .filter(|id| *id != "local")
        .or(now.filter(|id| *id != "local"))
        .map(str::to_string)
}

/// Commands that open the palette itself: never listed inside it.
const SELF_COMMANDS: [&str; 2] = ["a-palette", "a-connect"];

/// Text the palette offers to connect to: `user@host`, `ssh …` or `ssh://…`.
/// `rdp://[user@]host[:port]` or `vnc://host[:port]` typed in the Connect box: an unsaved RDP/VNC session
/// (lab finding 2026-11-29: the box took only SSH). IPv6 hosts in brackets. `None` for anything else.
pub fn desktop_entry(query: &str) -> Option<myxterm_sessions::Entry> {
    use myxterm_sessions::Kind;
    let q = query.trim();
    let (kind, rest) = match q.strip_prefix("rdp://") {
        Some(r) => (Kind::Rdp, r),
        None => (Kind::Vnc, q.strip_prefix("vnc://")?),
    };
    let rest = rest.trim_end_matches('/');
    let (user, hostport) = match rest.rsplit_once('@') {
        Some((u, h)) if kind == Kind::Rdp && !u.is_empty() => (Some(u), h),
        Some(_) => return None,
        None => (None, rest),
    };
    let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
        let (h, tail) = v6.split_once(']')?;
        let port = match tail.strip_prefix(':') {
            Some(p) => Some(p.parse::<u16>().ok().filter(|p| *p != 0)?),
            None if tail.is_empty() => None,
            None => return None,
        };
        (h, port)
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (h, Some(p.parse::<u16>().ok().filter(|p| *p != 0)?)),
            None => (hostport, None),
        }
    };
    let host_ok = !host.is_empty()
        && host.len() <= 253
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '_'));
    // A Windows account may hold spaces and any letters (`rdp://CORP\John Smith@host`): the RDP rules, not SSH's.
    let user = user.map(str::trim);
    if !host_ok || user.is_some_and(|u| !crate::remote_desktop::valid_desktop_user(u)) {
        return None;
    }
    let mut e = myxterm_sessions::entry(host, host, user, port);
    e.kind = kind;
    Some(e)
}

pub fn looks_like_connect(query: &str) -> bool {
    let q = query.trim();
    q.contains('@') || q.starts_with("ssh ") || q.starts_with("ssh://")
}

/// Rows for `query`, best first, and how many matched in all (the footer's "N of M").
///
/// Empty query: open tabs (most recent first, at most 5) → recent hosts (at most 5; favourites when there is no
/// history) → the six curated commands. Never the whole inventory in store order, and imports only when typed.
/// Typed: tabs (title, host, environment), commands and hosts fuzzy-scored together, ties in that order; a parsable
/// `user@host` or `ssh` command is offered first.
///
/// Scores the hosts on every call: the tests' way in. The app keeps the scored hosts and calls [`items_with`].
#[cfg(test)]
pub fn items(query: &str, src: &Sources) -> (Vec<Item>, usize) {
    if query.trim().is_empty() {
        return items_with(query, src, &HostHits::default());
    }
    let mut index = crate::host_index::PaletteHosts::default();
    index.refresh((0, 0), src.hosts.iter().copied());
    items_with(query, src, index.hits(query, MAX_ROWS))
}

/// [`items`] with the hosts already scored (`host_index::PaletteHosts::hits` for this `query` and [`MAX_ROWS`];
/// host numbers index `src.hosts`). The workspace keeps those hits, so the hosts are scored once per query and
/// not again for every frame and arrow key. `hosts` is not read for an empty query.
pub fn items_with(query: &str, src: &Sources, hosts: &HostHits) -> (Vec<Item>, usize) {
    let listed = |c: &Cmd| !SELF_COMMANDS.contains(&c.id) && !(src.hidden)(c.id);
    if query.trim().is_empty() {
        let mut out = Vec::new();
        let mut tabs: Vec<&TabRow> = src.tabs.iter().collect();
        tabs.sort_by_key(|t| t.recency);
        out.extend(tabs.iter().take(EMPTY_TABS).map(|t| Item::Tab(t.index)));
        let by_id = |id: &str| src.hosts.iter().find(|e| e.id == id);
        let mut hosts: Vec<&str> = src
            .recent
            .iter()
            .filter_map(|id| by_id(id).map(|e| e.id.as_str()))
            .take(EMPTY_HOSTS)
            .collect();
        if hosts.is_empty() {
            hosts = src
                .hosts
                .iter()
                .filter(|e| e.favorite)
                .map(|e| e.id.as_str())
                .take(EMPTY_HOSTS)
                .collect();
        }
        out.extend(hosts.into_iter().map(|id| Item::Host(id.to_string())));
        for id in EMPTY_COMMANDS {
            if let Some(i) = src.cmds.iter().position(|c| c.id == id && listed(c)) {
                out.push(Item::Command(i));
            }
        }
        let n = out.len();
        return (out, n);
    }
    let lowered = query.to_lowercase();
    let fz = |_: &str, text: &str| fuzzy_lowered(&lowered, text);
    let best = |xs: [Option<i32>; 3]| xs.into_iter().flatten().max();
    let mut scored: Vec<(i32, Item)> = Vec::new();
    for t in src.tabs {
        if let Some(sc) = best([
            fz(query, &t.title).map(|s| s + 4),
            fz(query, &t.host).map(|s| s + 2),
            t.env.as_deref().and_then(|e| fz(query, e)),
        ]) {
            scored.push((sc, Item::Tab(t.index)));
        }
    }
    for (i, c) in src.cmds.iter().enumerate() {
        if !listed(c) {
            continue;
        }
        if let Some(sc) = best([
            fz(query, c.label),
            fz(query, c.section).map(|s| s - 6),
            None,
        ]) {
            scored.push((sc, Item::Command(i)));
        }
    }
    // Only the best hosts can reach the list (it is cut to `MAX_ROWS` below); the rest count in the total.
    for &(sc, i) in &hosts.top {
        if let Some(e) = src.hosts.get(i as usize) {
            scored.push((sc, Item::Host(e.id.clone())));
        }
    }
    // Stable: on equal scores tabs stay before commands, commands before hosts.
    scored.sort_by_key(|a| std::cmp::Reverse(a.0));
    // Workspaces after every tab, command and host, so typing a host name never puts "open a workspace" first.
    let mut ws: Vec<(i32, Item)> = src
        .workspaces
        .iter()
        .filter_map(|w| {
            let words = if w.template {
                "template workspace new"
            } else {
                "workspace open"
            };
            best([
                fz(query, &w.name).map(|s| s + 2),
                fz(query, &format!("{words} {}", w.name)),
                None,
            ])
            .map(|sc| {
                let item = if w.template {
                    Item::Template(w.id.clone())
                } else {
                    Item::Workspace(w.id.clone())
                };
                (sc, item)
            })
        })
        .collect();
    ws.sort_by_key(|a| std::cmp::Reverse(a.0));
    scored.extend(ws);
    let mut total = (scored.len() + hosts.matched).saturating_sub(hosts.top.len());
    let mut out: Vec<Item> = scored.into_iter().take(MAX_ROWS).map(|(_, i)| i).collect();
    if desktop_entry(query).is_some()
        || (looks_like_connect(query) && crate::connect::parse(query).is_ok())
    {
        out.insert(0, Item::Connect(query.trim().to_string()));
        total += 1;
    }
    (out, total)
}

/// The open-tab list behind the tab bar's "N open" button (APP_REVIEW_R1 #6): only tabs, never hosts or commands,
/// so Enter can only switch tabs. Empty query: every tab in tab-bar order. Typed: the tabs whose title, host or
/// environment match, best first (ties keep tab-bar order). Uncapped: the list scrolls with the selection.
pub fn tab_inventory(query: &str, tabs: &[TabRow]) -> (Vec<Item>, usize) {
    let mut rows: Vec<&TabRow> = tabs.iter().collect();
    rows.sort_by_key(|t| t.index);
    let out: Vec<Item> = if query.trim().is_empty() {
        rows.iter().map(|t| Item::Tab(t.index)).collect()
    } else {
        let mut scored: Vec<(i32, usize)> = rows
            .iter()
            .filter_map(|t| {
                [
                    fuzzy_score(query, &t.title).map(|s| s + 4),
                    fuzzy_score(query, &t.host).map(|s| s + 2),
                    t.env.as_deref().and_then(|e| fuzzy_score(query, e)),
                ]
                .into_iter()
                .flatten()
                .max()
                .map(|s| (s, t.index))
            })
            .collect();
        scored.sort_by_key(|a| std::cmp::Reverse(a.0));
        scored.into_iter().map(|(_, i)| Item::Tab(i)).collect()
    };
    let n = out.len();
    (out, n)
}

/// The row Enter acts on right after the list changes (design review R3 P3). A tab, a command or a typed `user@host` is
/// preselected. A saved host is preselected only when the typed filter narrowed the list to that one host and it is
/// not PROD (S5.07: type a name, Enter opens it); otherwise nothing is selected and the footer says only "↓ Choose"
/// (UI_SPEC §5: Enter right after opening must never connect anywhere, and Enter never opens a PROD host by itself).
/// An empty box selects nothing at all (RC1 S5.07: Enter right after ⌘K switched to the first listed tab): Enter does
/// nothing until the user types or presses an arrow.
pub fn preselect(items: &[Item], query: &str, prod: &dyn Fn(&str) -> bool) -> Option<usize> {
    if query.trim().is_empty() {
        return None;
    }
    match items.first()? {
        Item::Host(id) => {
            let only_host = items
                .iter()
                .skip(1)
                .all(|i| matches!(i, Item::Command(_) | Item::Connect(_)));
            (!query.trim().is_empty() && only_host && !prod(id)).then_some(0)
        }
        Item::Workspace(_) | Item::Template(_) => None,
        Item::Tab(_) | Item::Command(_) | Item::Connect(_) => Some(0),
    }
}

/// A shortcut's keys, one keycap each: "⌘⇧P" → ⌘ ⇧ P, "⇧F10" → ⇧ F10, "Ctrl+Shift+N" → Ctrl Shift N.
pub fn shortcut_keys(s: &'static str) -> Vec<&'static str> {
    if s.len() > 1 && s.contains('+') {
        return s.split('+').filter(|k| !k.is_empty()).collect();
    }
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(ch) = rest.chars().next() {
        if matches!(ch, '⌘' | '⇧' | '⌥' | '⌃') {
            let (k, r) = rest.split_at(ch.len_utf8());
            out.push(k);
            rest = r;
        } else {
            out.push(rest);
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(id: &str, name: &str, env: Option<&str>, fav: bool) -> myxterm_sessions::Entry {
        let mut e =
            myxterm_sessions::entry(name, &format!("{name}.example.test"), Some("ops"), None);
        e.id = id.into();
        e.environment = env.map(str::to_string);
        e.favorite = fav;
        e
    }

    fn tab(index: usize, title: &str, recency: usize) -> TabRow {
        TabRow {
            index,
            title: title.into(),
            host: format!("ops@{title}"),
            env: None,
            recency,
        }
    }

    fn ids(items: &[Item], cmds: &[Cmd]) -> Vec<String> {
        items
            .iter()
            .map(|i| match i {
                Item::Tab(t) => format!("tab:{t}"),
                Item::Host(h) => format!("host:{h}"),
                Item::Command(c) => cmds[*c].id.to_string(),
                Item::Connect(t) => format!("connect:{t}"),
                Item::Workspace(w) => format!("ws:{w}"),
                Item::Template(w) => format!("tpl:{w}"),
            })
            .collect()
    }

    /// WORKSPACES_R1 Q8: a workspace never outranks a host or tab with the same words, and is never preselected.
    #[test]
    fn workspaces_rank_after_hosts_and_are_never_preselected() {
        let hosts = [host("h1", "core-sw", None, false)];
        let hosts: Vec<&myxterm_sessions::Entry> = hosts.iter().collect();
        let ws = [
            WorkspaceRow {
                id: "w1".into(),
                name: "core".into(),
                template: false,
            },
            WorkspaceRow {
                id: "t1".into(),
                name: "core rack".into(),
                template: true,
            },
        ];
        let none = |_: &str| false;
        let src = Sources {
            tabs: &[],
            hosts: &hosts,
            recent: &[],
            cmds: &[],
            hidden: &none,
            workspaces: &ws,
        };
        let (found, _) = items("core", &src);
        assert_eq!(ids(&found, &[]), ["host:h1", "ws:w1", "tpl:t1"]);
        let (only_ws, _) = items_for_workspace_only("rack", &src);
        assert_eq!(preselect(&only_ws, "rack", &|_| false), None);
        let (empty, _) = items("", &src);
        assert!(
            !empty
                .iter()
                .any(|i| matches!(i, Item::Workspace(_) | Item::Template(_))),
            "not in the empty state"
        );
    }

    fn items_for_workspace_only(q: &str, src: &Sources) -> (Vec<Item>, usize) {
        let (v, n) = items(q, src);
        (
            v.into_iter()
                .filter(|i| matches!(i, Item::Workspace(_) | Item::Template(_)))
                .collect(),
            n,
        )
    }

    #[test]
    fn rdp_and_vnc_addresses_parse_strictly() {
        use myxterm_sessions::Kind;
        let e = desktop_entry("rdp://LAB\\admin@win.example.test:3390").unwrap();
        assert_eq!(
            (e.kind, e.host.as_str(), e.user.as_deref(), e.port),
            (
                Kind::Rdp,
                "win.example.test",
                Some("LAB\\admin"),
                Some(3390)
            )
        );
        let e = desktop_entry(" vnc://[2001:db8::7]:5901/ ").unwrap();
        assert_eq!(
            (e.kind, e.host.as_str(), e.port),
            (Kind::Vnc, "2001:db8::7", Some(5901))
        );
        assert_eq!(desktop_entry("rdp://192.0.2.5").unwrap().port, None);
        // Windows account names (user feedback 2026-12-03): spaces, other scripts, UPN.
        for (q, user) in [
            ("rdp://John Smith@win.example.test", "John Smith"),
            (
                "rdp://CORP\\John Smith@win.example.test",
                "CORP\\John Smith",
            ),
            ("rdp://Иван Петров@192.0.2.5:3390", "Иван Петров"),
            (
                "rdp://john.smith@corp.example@win.example.test",
                "john.smith@corp.example",
            ),
        ] {
            assert_eq!(desktop_entry(q).unwrap().user.as_deref(), Some(user), "{q}");
        }
        for bad in [
            "rdp://a|b@host",
            "rdp://a\"b@host",
            "rdp://",
            "rdp://host:0",
            "rdp://host:99999",
            "rdp://host:abc",
            "vnc://user@host",
            "rdp://ho st",
            "rdp://host;rm",
            "rdp://[2001:db8::7",
            "ssh://host",
            "rdp://@host",
        ] {
            assert!(desktop_entry(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn tab_inventory_lists_every_tab_in_bar_order_and_filters_only_tabs() {
        let mut tabs: Vec<TabRow> = (1..=30)
            .rev()
            .map(|i| tab(i, &format!("host{i:02}"), i))
            .collect();
        tabs[3].env = Some("prod".into()); // host27
        let (all, n) = tab_inventory("", &tabs);
        assert_eq!(n, 30, "uncapped: 100 tabs stay reachable");
        assert_eq!(all.first(), Some(&Item::Tab(1)));
        assert_eq!(all.last(), Some(&Item::Tab(30)));
        let (hit, n) = tab_inventory("host27", &tabs);
        assert_eq!(n, 1);
        assert_eq!(hit, [Item::Tab(27)]);
        // The environment matches too; nothing but tabs is ever listed.
        let (prod, _) = tab_inventory("prod", &tabs);
        assert_eq!(prod, [Item::Tab(27)]);
        let (none, n) = tab_inventory("zzzz", &tabs);
        assert!(none.is_empty() && n == 0);
        // Enter on the first row switches tabs; it never connects.
        assert_eq!(preselect(&hit, "x", &|_| false), Some(0));
    }

    #[test]
    fn empty_query_lists_tabs_by_recency_then_recent_hosts_then_six_commands() {
        let cmds = commands();
        let entries: Vec<_> = (0..8)
            .map(|i| host(&format!("h{i}"), &format!("web{i}"), None, i == 7))
            .collect();
        let refs: Vec<&_> = entries.iter().collect();
        // Seven other tabs: only the five most recently used, most recent first.
        let tabs: Vec<TabRow> = (1..8).map(|i| tab(i, &format!("t{i}"), 7 - i)).collect();
        let recent: Vec<String> = ["h3", "gone", "h1", "h0", "h2", "h4", "h5"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let none = |_: &str| false;
        let src = Sources {
            tabs: &tabs,
            hosts: &refs,
            recent: &recent,
            cmds: &cmds,
            hidden: &none,
            workspaces: &[],
        };
        let (got, total) = items("", &src);
        assert_eq!(total, got.len());
        assert_eq!(
            ids(&got, &cmds),
            [
                "tab:7",
                "tab:6",
                "tab:5",
                "tab:4",
                "tab:3",
                "host:h3",
                "host:h1",
                "host:h0",
                "host:h2",
                "host:h4",
                "a-new",
                "a-local",
                "a-split-r",
                "a-files",
                "a-find",
                "a-settings",
            ]
        );
        assert!(!ids(&got, &cmds).iter().any(|i| i.starts_with("a-imp")));
        // RC1 S5.07: an empty box selects nothing, not even the tab listed first, so Enter right after ⌘K does
        // nothing (fails while the first tab is preselected); typing a filter that puts a tab first selects it.
        assert_eq!(
            preselect(&got, "", &|_| false),
            None,
            "an empty box selects nothing"
        );
        assert_eq!(preselect(&got, "   ", &|_| false), None, "blanks only");
        let (typed, _) = items("t7", &src);
        assert_eq!(typed.first(), Some(&Item::Tab(7)));
        assert_eq!(preselect(&typed, "t7", &|_| false), Some(0));
    }

    #[test]
    fn empty_query_without_history_shows_favourites_and_hides_inapplicable_commands() {
        let cmds = commands();
        let entries = [
            host("a", "alpha", None, false),
            host("b", "beta", None, true),
        ];
        let refs: Vec<&_> = entries.iter().collect();
        // On the Hosts tab there is no terminal: split and find can't act.
        let hidden = |id: &str| matches!(id, "a-split-r" | "a-find");
        let src = Sources {
            tabs: &[],
            hosts: &refs,
            recent: &[],
            cmds: &cmds,
            hidden: &hidden,
            workspaces: &[],
        };
        let (got, _) = items("", &src);
        assert_eq!(
            ids(&got, &cmds),
            ["host:b", "a-new", "a-local", "a-files", "a-settings"]
        );
        // A host first: nothing is preselected, Enter does nothing until the user chooses.
        assert_eq!(preselect(&got, "", &|_| false), None);
    }

    #[test]
    fn typed_query_finds_tabs_by_title_host_and_environment() {
        let cmds = commands();
        let entries = [host("p", "db01", Some("prod"), false)];
        let refs: Vec<&_> = entries.iter().collect();
        let mut prod_tab = tab(2, "db01", 0);
        prod_tab.env = Some("prod".into());
        let tabs = vec![tab(1, "web07", 1), prod_tab];
        let none = |_: &str| false;
        let src = Sources {
            tabs: &tabs,
            hosts: &refs,
            recent: &[],
            cmds: &cmds,
            hidden: &none,
            workspaces: &[],
        };
        let (got, _) = items("web07", &src);
        assert_eq!(got.first(), Some(&Item::Tab(1)));
        assert_eq!(preselect(&got, "web07", &|_| false), Some(0));
        let (got, _) = items("ops@web", &src);
        assert!(got.contains(&Item::Tab(1)), "matched on the host");
        let (got, _) = items("prod", &src);
        assert!(got.contains(&Item::Tab(2)), "matched on the environment");
        // A tab and a host with the same name: the tab ranks first (switching beats a second connection).
        let (got, _) = items("db01", &src);
        assert_eq!(ids(&got, &cmds)[..2], ["tab:2", "host:p"]);
    }

    #[test]
    fn typed_user_at_host_or_ssh_command_connects_and_is_preselected() {
        // R3 P4: the palette replaces the quick-connect box, so it must connect what that box connected.
        let cmds = commands();
        let none = |_: &str| false;
        let src = Sources {
            tabs: &[],
            hosts: &[],
            recent: &[],
            cmds: &cmds,
            hidden: &none,
            workspaces: &[],
        };
        for q in [
            "admin@192.0.2.10",
            "ssh -p 2222 root@192.0.2.11",
            "ssh://ops@198.51.100.7:2200",
            "ssh lab01.example.test",
        ] {
            let (got, total) = items(q, &src);
            assert_eq!(got.first(), Some(&Item::Connect(q.to_string())), "{q}");
            assert_eq!(preselect(&got, q, &|_| false), Some(0), "{q}");
            assert!(total >= 1);
            let target = crate::connect::parse(q).expect(q);
            assert!(!target.host.is_empty(), "{q}");
        }
        let t = crate::connect::parse("ssh -p 2222 root@192.0.2.11").expect("parses");
        assert_eq!(
            (t.user.as_deref(), t.host.as_str(), t.port),
            (Some("root"), "192.0.2.11", Some(2222))
        );
        // Not a destination: no connect row.
        let (got, _) = items("split", &src);
        assert!(!got.iter().any(|i| matches!(i, Item::Connect(_))));
        // RDP and VNC addresses get a connect row too.
        for q in [
            "rdp://192.0.2.5",
            "rdp://LAB\\admin@win.example.test:3390",
            "vnc://[2001:db8::7]:5901",
        ] {
            let (got, _) = items(q, &src);
            assert_eq!(got.first(), Some(&Item::Connect(q.to_string())), "{q}");
        }
    }

    #[test]
    fn the_palette_never_lists_itself_and_imports_rank_when_typed() {
        let cmds = commands();
        let none = |_: &str| false;
        let src = Sources {
            tabs: &[],
            hosts: &[],
            recent: &[],
            cmds: &cmds,
            hidden: &none,
            workspaces: &[],
        };
        let (got, _) = items("conn", &src);
        let got = ids(&got, &cmds);
        assert!(!got.iter().any(|i| i == "a-connect" || i == "a-palette"));
        let (got, _) = items("导入 putty", &src);
        assert_eq!(
            ids(&got, &cmds).first().map(String::as_str),
            Some("a-imp-putty")
        );
    }

    #[test]
    fn a_host_first_is_never_preselected() {
        let cmds = commands();
        let entries = [host("p", "zzprod", Some("prod"), false)];
        let refs: Vec<&_> = entries.iter().collect();
        let none = |_: &str| false;
        let src = Sources {
            tabs: &[],
            hosts: &refs,
            recent: &[],
            cmds: &cmds,
            hidden: &none,
            workspaces: &[],
        };
        let (got, _) = items("zzprod", &src);
        assert_eq!(got.first(), Some(&Item::Host("p".into())));
        let prod = |id: &str| id == "p";
        assert_eq!(
            preselect(&got, "zzprod", &prod),
            None,
            "PROD: never by Enter alone"
        );
    }

    /// S5.07: a filter that leaves one saved (non-PROD) host selects it, so Enter opens it; two hosts, an empty box
    /// or a PROD host keep "↓ Choose". Fails while hosts are never preselected.
    #[test]
    fn a_filter_down_to_one_host_preselects_it_unless_prod() {
        let cmds = commands();
        let entries = [
            host("a", "web07", None, false),
            host("b", "web08", None, false),
            host("p", "db01", Some("prod"), false),
        ];
        let refs: Vec<&_> = entries.iter().collect();
        let none = |_: &str| false;
        let src = Sources {
            tabs: &[],
            hosts: &refs,
            recent: &[],
            cmds: &cmds,
            hidden: &none,
            workspaces: &[],
        };
        let prod = |id: &str| id == "p";
        let (got, _) = items("web07", &src);
        assert_eq!(got.first(), Some(&Item::Host("a".into())));
        assert_eq!(preselect(&got, "web07", &prod), Some(0));
        let (got, _) = items("web", &src);
        assert!(got.iter().filter(|i| matches!(i, Item::Host(_))).count() > 1);
        assert_eq!(
            preselect(&got, "web", &prod),
            None,
            "two hosts: the user chooses"
        );
        let (got, _) = items("db01", &src);
        assert_eq!(got.first(), Some(&Item::Host("p".into())));
        assert_eq!(preselect(&got, "db01", &prod), None, "PROD");
    }

    #[test]
    fn shortcuts_split_into_keycaps() {
        assert_eq!(shortcut_keys("⌘⇧P"), ["⌘", "⇧", "P"]);
        assert_eq!(shortcut_keys("⇧F10"), ["⇧", "F10"]);
        assert_eq!(shortcut_keys("⌘="), ["⌘", "="]);
        assert_eq!(shortcut_keys("Ctrl+Shift+N"), ["Ctrl", "Shift", "N"]);
        assert_eq!(shortcut_keys("Alt+Shift+-"), ["Alt", "Shift", "-"]);
        assert_eq!(shortcut_keys("Ctrl+PgUp"), ["Ctrl", "PgUp"]);
        assert!(shortcut_keys("").is_empty());
        for c in commands() {
            assert!(
                shortcut_keys(c.shortcut).iter().all(|k| !k.is_empty()),
                "{}",
                c.id
            );
        }
    }

    #[test]
    fn fuzzy_matches_words_in_order_and_prefers_word_starts() {
        assert!(fuzzy_score("spl dn", "Split down").is_some());
        assert!(fuzzy_score("sd", "Split down").is_some());
        assert!(fuzzy_score("zz", "Split down").is_none());
        assert!(
            fuzzy_score("down split", "Split down").is_some(),
            "words match independently"
        );
        let start = fuzzy_score("cred", "Credentials").unwrap_or(0);
        let middle = fuzzy_score("cred", "Secret credentials store").unwrap_or(0);
        assert!(start > middle, "{start} vs {middle}");
        assert_eq!(fuzzy_score("", "anything").map(|s| s >= -100), Some(true));
    }

    #[test]
    fn every_tool_tab_is_reachable_without_a_native_menu_bar() {
        // Windows/Linux have no native menu bar: the ☰ menu and the palette are the only way in (design review R2 F2.1).
        let ids: Vec<&str> = commands().iter().map(|c| c.id).collect();
        for id in [
            "a-creds",
            "a-keys",
            "a-tunnels",
            "a-nettools",
            "a-commander",
            "a-new",
            "a-connect",
            "a-split-r",
            "a-multi",
            "a-about",
            "a-reconnect",
        ] {
            assert!(ids.contains(&id), "{id} missing from the command list");
        }
    }

    /// TERM-014: saving output is in Edit above Clear scrollback; "visible screen" is palette-only (Edit is near its
    /// cap) and still found by "save" and "screen".
    #[test]
    fn save_output_commands_are_in_edit_and_the_palette() {
        let cmds = commands();
        let get = |id: &str| cmds.iter().find(|c| c.id == id).expect(id);
        for id in ["a-save-out", "a-save-html", "a-save-screen"] {
            assert_eq!(get(id).section, "编辑", "{id}");
        }
        assert!(get("a-save-out").menu && get("a-save-html").menu);
        assert!(!get("a-save-screen").menu, "palette only");
        let pos = |id: &str| cmds.iter().position(|c| c.id == id).expect(id);
        assert!(pos("a-save-out") < pos("a-clear"));
        assert!(fuzzy_score("保存", get("a-save-screen").label).is_some());
        assert!(fuzzy_score("屏幕", get("a-save-screen").label).is_some());
        assert!(fuzzy_score("html", get("a-save-html").label).is_some());
        // Every palette-only command is still reachable: it builds its action like any other.
        for c in cmds.iter().filter(|c| !c.menu) {
            let _ = (c.action)();
        }
    }

    /// TERM-014: Start or stop logging is in the Pane menu (and so in the palette and the macOS menu bar).
    #[test]
    fn logging_is_a_pane_command() {
        let cmds = commands();
        let log = cmds.iter().find(|c| c.id == "a-log").expect("a-log");
        assert_eq!(log.section, "窗格");
        assert!(fuzzy_score("日志", log.label).is_some());
        assert!(fuzzy_score("停止 记录", log.label).is_some());
    }

    #[test]
    fn command_ids_are_unique_and_every_command_builds_its_action() {
        let cmds = commands();
        let mut ids: Vec<_> = cmds.iter().map(|c| c.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), cmds.len());
        for c in &cmds {
            let _ = (c.action)();
            assert!(!c.label.is_empty());
            if !crate::platform::IS_MAC {
                assert!(!c.shortcut.contains('⌘'), "{}", c.id);
            }
        }
    }

    #[test]
    fn session_commands_act_on_the_selection_from_when_the_palette_opened() {
        assert_eq!(session_target(Some("web1"), None), Some("web1".into()));
        assert_eq!(
            session_target(Some("web1"), Some("db2")),
            Some("web1".into())
        );
        assert_eq!(session_target(None, Some("db2")), Some("db2".into()));
        assert_eq!(
            session_target(Some("local"), Some("db2")),
            Some("db2".into())
        );
        assert_eq!(session_target(Some("local"), None), None);
        assert_eq!(session_target(None, None), None);
        // The palette lists the entry exactly when the menu bar would run it.
        let c = commands();
        assert!(
            c.iter()
                .any(|c| c.id == "a-edit" && c.label == "编辑所选会话…")
        );
        assert!(c.iter().any(|c| c.id == "a-tab-actions"));
    }

    /// DES-006: short menus that never scroll, every command in exactly one of them, in menu order.
    #[test]
    fn menus_are_short_contiguous_and_cover_every_command() {
        let cmds = commands();
        let mut seen = Vec::new();
        for c in &cmds {
            assert!(
                MENUS.contains(&c.section),
                "{} is in unknown menu {}",
                c.id,
                c.section
            );
            if seen.last() != Some(&c.section) {
                assert!(!seen.contains(&c.section), "{} is split in two", c.section);
                seen.push(c.section);
            }
        }
        assert_eq!(
            seen,
            MENUS.to_vec(),
            "every menu has commands, in menu-bar order"
        );
        for m in MENUS {
            let n = cmds.iter().filter(|c| c.section == m && c.menu).count();
            assert!(n <= 12, "{m} has {n} rows: menus must not scroll");
        }
        for c in &cmds {
            assert!(
                c.label.chars().count() <= 28,
                "{}: label too long for a menu row",
                c.id
            );
        }
    }
}
