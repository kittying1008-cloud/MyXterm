//! The tab context menu and the tab-strip menu (TAB_MENU_R1): which rows a tab gets, in which order, with which
//! access key and shortcut, and the index logic behind "Close other tabs" / "Close tabs to the right". Pure, so the
//! applicability rules are tested without a window.
//!
//! Rules (review R1): a row the tab's *kind* can't do is hidden; a row only the current *state* blocks is greyed with
//! the reason. Pane-scoped commands (split down, multi-input, logging) stay in the Pane menu and the strip. At most
//! 12 rows: a tab whose rows would pass that folds its two Copy rows into a "Copy ›" section. Shortcuts show only on
//! the active tab's menu (on a background tab they would act on another tab).

use crate::platform::key;

/// What kind of tab the menu is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TabKind {
    /// A terminal tab whose panes are all local shells.
    Local,
    /// A terminal tab with a remote session in its focused pane (SSH, Telnet, mosh, serial).
    Remote,
    Rdp,
    /// Two-panel Commander: its title is its host binding, so it is never renamed.
    Commander,
    /// Tunnels, Credentials, Settings, Updates, About, Network tools, Run on hosts.
    Tool,
    /// A saved tab not connected yet (WS-001): Connect, rename, move, edit, close.
    Cold,
}

/// What the menu needs to know about the tab (gathered by the workspace at render time).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Facts {
    pub kind: TabKind,
    /// The tab is the active one: shortcuts are shown.
    pub active: bool,
    /// A pane of the tab is dropped (its reconnect bar shows).
    pub dropped: bool,
    /// Duplicate: `Err(reason)` greys it (serial port, unsaved Telnet).
    pub duplicate: Result<(), &'static str>,
    /// Edit session…: `Err(reason)` greys it (not a saved session).
    pub edit: Result<(), &'static str>,
    /// Open Files: `None` hides it (not SSH), `Err` greys it.
    pub files: Option<Result<(), &'static str>>,
    /// Copy host address: `None` hides it (local, serial).
    pub address: bool,
    /// Copy SSH command: `None` hides it (not SSH), `Err` greys it (a field failed validation).
    pub ssh_command: Option<Result<(), &'static str>>,
    /// The tab's saved session signs in with a login password MyXterm stores: "Change saved password…".
    pub password: bool,
    /// A remote session of the tab is up (terminal panes or the RDP connection): Disconnect is offered.
    pub live_remote: bool,
    /// Tabs "Close other tabs" would close (Hosts excluded).
    pub others: usize,
    /// Tabs "Close tabs to the left" would close.
    pub left: usize,
    /// Tabs "Close tabs to the right" would close.
    pub right: usize,
    /// The tab can move one place left / right (never past the pinned Hosts tab).
    pub can_left: bool,
    pub can_right: bool,
}

/// Which rows the open tab menu shows: its own, or one of its in-place sections (each with a Back row).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Section {
    #[default]
    Main,
    Close,
    Move,
    Copy,
}

/// A row's action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    /// A cold tab: connect it (its own deliberate act; PROD included).
    ConnectTab,
    Reconnect,
    Duplicate,
    Rename,
    EditSession,
    OpenFiles,
    SplitRight,
    CopyAddress,
    CopySsh,
    /// "Change saved password…" for the session's stored login password (without opening the editor).
    ChangePassword,
    MoveLeft,
    MoveRight,
    Disconnect,
    Close,
    /// Opens the "close several tabs" section (others / left / right) in place of the menu's rows.
    CloseMore,
    /// Opens the "Move tab" section (left / right) in place of the menu's rows.
    MoveMore,
    /// Opens the "Copy" section (host address / SSH command) when the menu would pass 12 rows.
    CopyMore,
    /// Back from that section.
    Back,
    CloseLeft,
    CloseOthers,
    CloseRight,
    // The tab strip's empty area (and the Hosts tab).
    NewLocal,
    NewSession,
    Connect,
    /// The tab closed last comes back: local shells start, a remote session comes back not connected (its card).
    ReopenClosed,
}

impl Action {
    /// Whether the action is about what the user must see next, so a background tab is activated first (R1 Q4).
    /// Copy and the closes complete without the tab.
    pub fn activates(self) -> bool {
        matches!(
            self,
            Action::Reconnect
                | Action::ConnectTab
                | Action::Rename
                | Action::EditSession
                | Action::ChangePassword
                | Action::OpenFiles
                | Action::SplitRight
        )
    }
}

/// One menu row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    pub action: Action,
    pub label: String,
    /// Access key (lower case), shown at the right of the row.
    pub key: &'static str,
    /// `Err(reason)`: greyed, the reason shown with the row.
    pub enabled: Result<(), &'static str>,
    /// This platform's shortcut text, only when it acts on this tab right now.
    pub shortcut: Option<&'static str>,
    /// Rows of one group sit together; a separator goes between groups.
    pub group: u8,
}

fn row(action: Action, label: impl Into<String>, k: &'static str, group: u8) -> Row {
    Row {
        action,
        label: label.into(),
        key: k,
        enabled: Ok(()),
        shortcut: None,
        group,
    }
}

/// "Rename tab…" from anywhere: ⌘⇧R on macOS (F2 is a media key there), Ctrl+Shift+F2 on Windows and Linux (plain F2
/// also works on a focused tab, never inside a terminal).
pub(crate) const RENAME_SHORTCUT: &str = key("⌘⇧R", "Ctrl+Shift+F2");

/// Move the active tab one place (owner request 2026-12-01; UI_SPEC §18: every drag has a keyboard route).
/// macOS ⌘⇧← / ⌘⇧→ (not in text fields, where they select to the line's ends). Windows/Linux Ctrl+Alt+PgUp / PgDn:
/// Ctrl+Shift+PgUp/PgDn are the terminal's prompt jumps (TERM-010), Ctrl+PgUp/PgDn switch tabs, and Alt+Shift switches
/// the keyboard layout (BUG-048).
pub(crate) const MOVE_LEFT_SHORTCUT: &str = key("⌘⇧←", "Ctrl+Alt+PgUp");
pub(crate) const MOVE_RIGHT_SHORTCUT: &str = key("⌘⇧→", "Ctrl+Alt+PgDn");

/// Split the pane (`main.rs` bindings). Windows/Linux Ctrl+Shift+D / Ctrl+Shift+S: no Alt+Shift (BUG-048).
pub(crate) const SPLIT_RIGHT_SHORTCUT: &str = key("⌘D", "Ctrl+Shift+D");
pub(crate) const SPLIT_DOWN_SHORTCUT: &str = key("⌘⇧D", "Ctrl+Shift+S");

/// Where the tab at `from` goes when moved one place (`left`: towards the start): `None` at an end, for Hosts, and
/// never past Hosts (it stays where it is pinned).
pub(crate) fn step_target(
    n: usize,
    from: usize,
    left: bool,
    is_home: impl Fn(usize) -> bool,
) -> Option<usize> {
    if from >= n || is_home(from) {
        return None;
    }
    let to = if left { from.checked_sub(1)? } else { from + 1 };
    (to < n && !is_home(to)).then_some(to)
}

/// A tab dragged from `from` and dropped on the tab at `onto` takes `onto`'s place (the others shift by one).
/// `None`: nothing moves (same place, Hosts, out of range). Dropped on the strip's empty end: `onto == n`, the last
/// place.
pub(crate) fn drop_target(
    n: usize,
    from: usize,
    onto: usize,
    is_home: impl Fn(usize) -> bool,
) -> Option<usize> {
    if from >= n || is_home(from) {
        return None;
    }
    let to = onto.min(n - 1);
    (to != from && !is_home(to)).then_some(to)
}

/// Moves the item at `from` to `to` (both in range), shifting the ones between. Returns where the item that was at
/// `keep` is now, so the active tab stays active.
pub(crate) fn move_item<T>(v: &mut Vec<T>, from: usize, to: usize, keep: usize) -> usize {
    let item = v.remove(from);
    v.insert(to, item);
    if keep == from {
        to
    } else if from < keep && keep <= to {
        keep - 1
    } else if to <= keep && keep < from {
        keep + 1
    } else {
        keep
    }
}

/// Why Reconnect is greyed on a remote tab whose sessions are all up.
pub(crate) const NOTHING_DROPPED: &str = "此标签页没有已断开的连接";

/// Why Reopen closed tab is greyed.
pub(crate) const NOTHING_CLOSED: &str = "No tab closed in this window yet";

/// How many closed tabs "Reopen closed tab" remembers (newest first; older ones are forgotten).
pub(crate) const CLOSED_MAX: usize = 10;

/// Remembers a closed tab for Reopen closed tab: newest last, the oldest forgotten past [`CLOSED_MAX`].
pub(crate) fn remember_closed<T>(stack: &mut Vec<T>, closed: T) {
    stack.push(closed);
    if stack.len() > CLOSED_MAX {
        stack.remove(0);
    }
}

/// The rows of a tab's menu, in order (R1 final list).
pub(crate) fn rows(f: &Facts) -> Vec<Row> {
    let terminal = matches!(f.kind, TabKind::Local | TabKind::Remote);
    let shortcut = |s: &'static str| f.active.then_some(s);
    let mut out = Vec::new();
    // 1. Reconnect: a remote tab always lists it, greyed with the reason while nothing is dropped (RC1 S5.04: a hidden
    // row looks like a missing feature). A local shell offers it only once it has ended. PROD panes arm first.
    if f.kind == TabKind::Remote || (terminal && f.dropped) {
        out.push(Row {
            enabled: if f.dropped {
                Ok(())
            } else {
                Err(NOTHING_DROPPED)
            },
            ..row(Action::Reconnect, "重新连接", "r", 1)
        });
    }
    if f.kind == TabKind::Cold {
        out.push(row(Action::ConnectTab, "连接", "k", 1));
    }
    // 2. The tab itself.
    if terminal {
        out.push(Row {
            enabled: f.duplicate,
            ..row(Action::Duplicate, "Duplicate tab", "d", 2)
        });
    }
    if matches!(
        f.kind,
        TabKind::Local | TabKind::Remote | TabKind::Rdp | TabKind::Cold
    ) {
        out.push(Row {
            shortcut: shortcut(RENAME_SHORTCUT),
            ..row(Action::Rename, "重命名标签页…", "n", 2)
        });
    }
    if f.can_left || f.can_right {
        out.push(row(Action::MoveMore, "Move tab \u{203a}", "m", 2));
    }
    if matches!(f.kind, TabKind::Remote | TabKind::Rdp | TabKind::Cold) {
        out.push(Row {
            enabled: f.edit,
            ..row(Action::EditSession, "Edit session…", "e", 2)
        });
        if f.password {
            out.push(row(Action::ChangePassword, "修改已保存的密码…", "p", 2));
        }
    }
    // 3. Tools on the tab's visible pane.
    if f.kind == TabKind::Remote
        && let Some(files) = f.files
    {
        out.push(Row {
            enabled: files,
            shortcut: shortcut(key("⌘⇧L", "Ctrl+Shift+L")),
            ..row(Action::OpenFiles, "Open Files (SFTP)", "f", 3)
        });
    }
    if terminal {
        out.push(Row {
            shortcut: shortcut(SPLIT_RIGHT_SHORTCUT),
            ..row(Action::SplitRight, "向右分屏", "s", 3)
        });
    }
    // 4. Copy (never gated: copying acts on no host).
    if matches!(f.kind, TabKind::Remote | TabKind::Rdp) && f.address {
        out.push(row(Action::CopyAddress, "Copy host address", "a", 4));
    }
    if f.kind == TabKind::Remote
        && let Some(ssh) = f.ssh_command
    {
        out.push(Row {
            enabled: ssh,
            ..row(Action::CopySsh, "Copy SSH command", "h", 4)
        });
    }
    // 5. Ending, last and furthest from the pointer. Disconnect keeps the tab; live sessions always go through the
    // close sheet. Closing several tabs is one row that opens its own section, so no tab's menu passes 12 rows.
    if matches!(f.kind, TabKind::Remote | TabKind::Rdp) && f.live_remote {
        out.push(row(Action::Disconnect, "断开连接", "x", 5));
    }
    out.push(Row {
        shortcut: shortcut(key("⌘W", "Ctrl+Shift+W")),
        ..row(Action::Close, "Close tab", "c", 5)
    });
    if f.others > 0 {
        out.push(row(Action::CloseMore, "Close other tabs \u{203a}", "o", 5));
    }
    // No menu passes 12 rows: the two Copy rows become one section row when they would.
    if out.len() > MAX_ROWS
        && let Some(at) = out.iter().position(|r| r.action == Action::CopyAddress)
        && out.get(at + 1).is_some_and(|r| r.action == Action::CopySsh)
    {
        out.splice(at..at + 2, [row(Action::CopyMore, "Copy \u{203a}", "y", 4)]);
    }
    out
}

/// The most rows a tab menu shows (R1).
pub(crate) const MAX_ROWS: usize = 12;

/// The "Copy" section: host address, SSH command, Back.
pub(crate) fn copy_rows(f: &Facts) -> Vec<Row> {
    let mut out = vec![row(Action::Back, "\u{2039} Back", "b", 0)];
    out.extend(
        rows(&Facts {
            password: false,
            ..f.clone()
        })
        .into_iter()
        .filter(|r| matches!(r.action, Action::CopyAddress | Action::CopySsh))
        .map(|r| Row { group: 1, ..r }),
    );
    out
}

/// The rows of a section of the menu (`Main`: [`rows`]).
pub(crate) fn section_rows(f: &Facts, s: Section) -> Vec<Row> {
    match s {
        Section::Main => rows(f),
        Section::Close => close_rows(f),
        Section::Move => move_rows(f),
        Section::Copy => copy_rows(f),
    }
}

/// The "Move tab" section: one place left / right (hidden at an end), Back. Shortcuts as everywhere (active tab).
pub(crate) fn move_rows(f: &Facts) -> Vec<Row> {
    let shortcut = |s: &'static str| f.active.then_some(s);
    let mut out = vec![row(Action::Back, "\u{2039} Back", "b", 0)];
    if f.can_left {
        out.push(Row {
            shortcut: shortcut(MOVE_LEFT_SHORTCUT),
            ..row(Action::MoveLeft, "标签页向左移动", "l", 1)
        });
    }
    if f.can_right {
        out.push(Row {
            shortcut: shortcut(MOVE_RIGHT_SHORTCUT),
            ..row(Action::MoveRight, "标签页向右移动", "r", 1)
        });
    }
    out
}

/// The "Close other tabs" section: all others, to the left, to the right (each hidden when it closes nothing), and
/// Back. Every one goes through the close guard.
pub(crate) fn close_rows(f: &Facts) -> Vec<Row> {
    let mut out = vec![row(Action::Back, "\u{2039} Back", "b", 0)];
    if f.others > 0 {
        out.push(row(
            Action::CloseOthers,
            format!("Close all other tabs ({})", f.others),
            "o",
            1,
        ));
    }
    if f.left > 0 {
        out.push(row(
            Action::CloseLeft,
            format!("Close tabs to the left ({})", f.left),
            "l",
            1,
        ));
    }
    if f.right > 0 {
        out.push(row(
            Action::CloseRight,
            format!("Close tabs to the right ({})", f.right),
            "t",
            1,
        ));
    }
    out
}

/// The tab strip's empty area (and Shift+F10 on the Hosts tab): global commands, shortcuts always shown.
/// `closed`: tabs closed in this window that can come back (RC1 S5.04); none greys "Reopen closed tab" with the reason.
pub(crate) fn strip_rows(closed: usize) -> Vec<Row> {
    vec![
        Row {
            shortcut: Some(key("⌘T", "Ctrl+Shift+T")),
            ..row(Action::NewLocal, "新建本地终端", "t", 1)
        },
        Row {
            shortcut: Some(key("⌘N", "Ctrl+Shift+N")),
            ..row(Action::NewSession, "新建会话…", "n", 1)
        },
        row(Action::Connect, "连接…", "c", 1),
        Row {
            enabled: if closed > 0 {
                Ok(())
            } else {
                Err(NOTHING_CLOSED)
            },
            ..row(Action::ReopenClosed, "Reopen closed tab", "r", 2)
        },
    ]
}

/// The enabled row whose access key is `k` (a plain letter, no modifiers).
pub(crate) fn action_for_key(rows: &[Row], k: &str) -> Option<Action> {
    rows.iter()
        .find(|r| r.key == k && r.enabled.is_ok())
        .map(|r| r.action)
}

/// "Close other tabs": every tab but `ti` and the pinned Hosts tab.
pub(crate) fn others(n: usize, ti: usize, is_home: impl Fn(usize) -> bool) -> Vec<usize> {
    (0..n).filter(|&j| j != ti && !is_home(j)).collect()
}

/// "Close tabs to the left": the tabs before `ti`, Hosts excluded.
pub(crate) fn left_of(n: usize, ti: usize, is_home: impl Fn(usize) -> bool) -> Vec<usize> {
    (0..ti.min(n)).filter(|&j| !is_home(j)).collect()
}

/// "Close tabs to the right": the tabs after `ti`, Hosts excluded.
pub(crate) fn right_of(n: usize, ti: usize, is_home: impl Fn(usize) -> bool) -> Vec<usize> {
    (ti.saturating_add(1)..n).filter(|&j| !is_home(j)).collect()
}

/// Where the tabs with `keys` are in the tab list `now` (keys in tab order), skipping any that closed (R1 M1: a
/// menu or close sheet captured keys, not positions, so a tab opened or closed meanwhile can't shift the action).
pub(crate) fn resolve(keys: &[u64], now: &[u64]) -> Vec<usize> {
    keys.iter()
        .filter_map(|k| now.iter().position(|n| n == k))
        .collect()
}

/// The folder a duplicated local shell starts in: the shell's last reported directory (OSC 7, unverified), only when
/// it is an absolute path that is a directory on this machine; else the shell's default.
pub(crate) fn local_dir(reported: Option<&str>) -> Option<std::path::PathBuf> {
    let p = std::path::Path::new(reported?);
    (p.is_absolute() && p.is_dir()).then(|| p.to_path_buf())
}

/// Longest custom tab title, in characters.
pub(crate) const MAX_TITLE: usize = 64;

/// A typed tab name: control characters dropped, trimmed, capped. `None` (empty) restores the automatic title.
pub(crate) fn custom_title(raw: &str) -> Option<String> {
    let clean: String = raw.chars().filter(|c| !c.is_control()).collect();
    let t: String = clean.trim().chars().take(MAX_TITLE).collect();
    let t = t.trim_end().to_string();
    (!t.is_empty()).then_some(t)
}

/// A word for a POSIX shell: as is when it holds only safe characters, else single-quoted.
fn sh_word(w: &str) -> String {
    if !w.is_empty()
        && w.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '.' | '-' | '_' | '@' | ':' | '%' | ',' | '/' | '[' | ']')
        })
    {
        w.to_string()
    } else {
        format!("'{}'", w.replace('\'', r"'\''"))
    }
}

/// One jump host `[user@]host[:port]`, validated with the same rules as the destination.
fn valid_jump(j: &str) -> bool {
    let (user, rest) = match j.rsplit_once('@') {
        Some((u, r)) => (Some(u), r),
        None => (None, j),
    };
    if user.is_some_and(|u| !crate::connect::valid_user(u)) {
        return false;
    }
    let host = match rest.strip_prefix('[') {
        // [v6]:port
        Some(r) => match r.split_once(']') {
            Some((h, tail)) => {
                if !(tail.is_empty()
                    || tail
                        .strip_prefix(':')
                        .is_some_and(|p| p.parse::<u16>().is_ok()))
                {
                    return false;
                }
                h
            }
            None => return false,
        },
        None => match rest.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => {
                if p.parse::<u16>().is_err() {
                    return false;
                }
                h
            }
            _ => rest,
        },
    };
    crate::connect::valid_host(host)
}

/// "Copy SSH command" (R1 M6): `ssh [-p PORT] [-J JUMP[,JUMP]] [USER@]HOST`, built from the typed fields only, never
/// from the launch command (no ControlPath, proxy, identity file, options or anything credential-shaped). Every field
/// is validated first (they are untrusted: a saved host can be `$(bad)`), then quoted for a POSIX shell.
pub(crate) fn ssh_command(
    user: Option<&str>,
    host: &str,
    port: Option<u16>,
    jump: Option<&str>,
) -> Result<String, &'static str> {
    if !crate::connect::valid_host(host) {
        return Err("The host name has characters a shell would misread");
    }
    if user.is_some_and(|u| !crate::connect::valid_user(u)) {
        return Err("The user name has characters a shell would misread");
    }
    let jumps: Vec<&str> = jump
        .map(|j| {
            j.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if jumps.iter().any(|j| !valid_jump(j)) {
        return Err("A jump host has characters a shell would misread");
    }
    let mut out = String::from("ssh");
    if let Some(p) = port.filter(|p| *p != 22) {
        out.push_str(&format!(" -p {p}"));
    }
    if !jumps.is_empty() {
        out.push_str(" -J ");
        out.push_str(&sh_word(&jumps.join(",")));
    }
    out.push(' ');
    let dest = match user {
        Some(u) => format!("{u}@{host}"),
        None => host.to_string(),
    };
    out.push_str(&sh_word(&dest));
    Ok(out)
}

/// The host of an address for "Copy host address" (R1 Q6: host only, no user, no port).
pub(crate) fn host_only(address: &str) -> String {
    let a = address.rsplit_once('@').map_or(address, |(_, h)| h);
    if let Some(r) = a.strip_prefix('[') {
        return r.split_once(']').map_or(r, |(h, _)| h).to_string();
    }
    match a.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') && p.parse::<u16>().is_ok() => h.to_string(),
        _ => a.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(kind: TabKind) -> Facts {
        Facts {
            kind,
            active: true,
            dropped: false,
            duplicate: Ok(()),
            edit: Ok(()),
            files: Some(Ok(())),
            address: true,
            ssh_command: Some(Ok(())),
            password: false,
            live_remote: true,
            others: 3,
            left: 1,
            right: 2,
            can_left: false,
            can_right: false,
        }
    }

    fn actions(f: &Facts) -> Vec<Action> {
        rows(f).iter().map(|r| r.action).collect()
    }

    use Action::*;

    #[test]
    fn each_kind_gets_only_the_rows_it_can_do() {
        // A split SSH tab with one pane dropped and one live: the worst case.
        let mut ssh = facts(TabKind::Remote);
        ssh.dropped = true;
        assert_eq!(
            actions(&ssh),
            [
                Reconnect,
                Duplicate,
                Rename,
                EditSession,
                OpenFiles,
                SplitRight,
                CopyAddress,
                CopySsh,
                Disconnect,
                Close,
                CloseMore
            ]
        );
        // Telnet / serial: no Files, no SSH command; serial has no address either.
        let mut serial = facts(TabKind::Remote);
        serial.files = None;
        serial.ssh_command = None;
        serial.address = false;
        assert_eq!(
            actions(&serial),
            [
                Reconnect,
                Duplicate,
                Rename,
                EditSession,
                SplitRight,
                Disconnect,
                Close,
                CloseMore
            ]
        );
        // Nothing live (all dropped): no Disconnect.
        serial.live_remote = false;
        assert!(!actions(&serial).contains(&Disconnect));
        // A local shell has nothing to disconnect: Close tab is the same act.
        assert_eq!(
            actions(&facts(TabKind::Local)),
            [Duplicate, Rename, SplitRight, Close, CloseMore]
        );
        assert_eq!(
            actions(&facts(TabKind::Rdp)),
            [
                Rename,
                EditSession,
                CopyAddress,
                Disconnect,
                Close,
                CloseMore
            ]
        );
        for k in [TabKind::Commander, TabKind::Tool] {
            assert_eq!(actions(&facts(k)), [Close, CloseMore], "{k:?}");
        }
    }

    /// "Change saved password…" only for a tab whose saved session has a stored login password (SSH, Telnet, serial,
    /// RDP, a cold tab), next to Edit session; never more than 12 rows: the Copy rows fold into a section then.
    #[test]
    fn change_saved_password_shows_only_with_a_stored_password() {
        for k in [TabKind::Remote, TabKind::Rdp, TabKind::Cold] {
            let mut f = facts(k);
            assert!(!actions(&f).contains(&ChangePassword), "{k:?}");
            f.password = true;
            let a = actions(&f);
            let at = a
                .iter()
                .position(|x| *x == ChangePassword)
                .expect("offered");
            assert_eq!(a[at - 1], EditSession, "{k:?}: right after Edit session");
            assert_eq!(action_for_key(&rows(&f), "p"), Some(ChangePassword));
            assert!(ChangePassword.activates());
        }
        for k in [TabKind::Local, TabKind::Commander, TabKind::Tool] {
            let mut f = facts(k);
            f.password = true;
            assert!(!actions(&f).contains(&ChangePassword), "{k:?}");
        }
        // The fullest SSH tab (dropped, movable, a stored password): 12 rows, Copy folded into its section.
        let mut ssh = facts(TabKind::Remote);
        ssh.dropped = true;
        ssh.can_left = true;
        ssh.password = true;
        let r = rows(&ssh);
        assert_eq!(r.len(), MAX_ROWS);
        let a = actions(&ssh);
        assert!(a.contains(&CopyMore) && !a.contains(&CopyAddress) && !a.contains(&CopySsh));
        let copy: Vec<Action> = section_rows(&ssh, Section::Copy)
            .iter()
            .map(|r| r.action)
            .collect();
        assert_eq!(copy, [Back, CopyAddress, CopySsh]);
        // Without the password row the same tab keeps its Copy rows where they were.
        ssh.password = false;
        let a = actions(&ssh);
        assert!(a.contains(&CopyAddress) && a.contains(&CopySsh) && !a.contains(&CopyMore));
    }

    #[test]
    fn the_close_section_lists_others_left_and_right_and_hides_empty_ones() {
        let f = facts(TabKind::Remote);
        let a: Vec<Action> = close_rows(&f).iter().map(|r| r.action).collect();
        assert_eq!(a, [Back, CloseOthers, CloseLeft, CloseRight]);
        assert_eq!(close_rows(&f)[2].label, "Close tabs to the left (1)");
        let mut first = f.clone();
        first.left = 0;
        let a: Vec<Action> = close_rows(&first).iter().map(|r| r.action).collect();
        assert_eq!(a, [Back, CloseOthers, CloseRight]);
        // Only tab besides Hosts: no section at all.
        let mut alone = f;
        alone.others = 0;
        alone.left = 0;
        alone.right = 0;
        assert!(!actions(&alone).contains(&CloseMore));
        let keys: Vec<&str> = close_rows(&facts(TabKind::Tool))
            .iter()
            .map(|r| r.key)
            .collect();
        assert_eq!(keys, ["b", "o", "l", "t"]);
    }

    #[test]
    fn no_kind_exceeds_twelve_rows_and_access_keys_are_unique() {
        for k in [
            TabKind::Local,
            TabKind::Remote,
            TabKind::Rdp,
            TabKind::Commander,
            TabKind::Tool,
        ] {
            let mut f = facts(k);
            f.dropped = true;
            f.can_left = true;
            f.can_right = true;
            f.password = true;
            let r = rows(&f);
            assert!(r.len() <= MAX_ROWS, "{k:?}: {} rows", r.len());
            let mut keys: Vec<&str> = r.iter().map(|r| r.key).collect();
            keys.sort_unstable();
            keys.dedup();
            assert_eq!(keys.len(), r.len(), "{k:?}: duplicate access key");
            // Groups only ever go forward (separators between them), and Close is last-group.
            assert!(r.windows(2).all(|w| w[0].group <= w[1].group));
            assert_eq!(
                r.iter().find(|r| r.action == Close).map(|r| r.group),
                Some(5)
            );
        }
        let s = strip_rows(0);
        assert_eq!(
            s.iter().map(|r| r.action).collect::<Vec<_>>(),
            [NewLocal, NewSession, Connect, ReopenClosed]
        );
        let mut keys: Vec<&str> = s.iter().map(|r| r.key).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), s.len(), "strip: duplicate access key");
    }

    #[test]
    fn state_greys_with_a_reason_and_kind_hides() {
        let mut f = facts(TabKind::Remote);
        f.duplicate = Err("A serial port can only be open in one tab");
        f.edit = Err("Not a saved session");
        f.ssh_command = Some(Err("bad"));
        let r = rows(&f);
        let get = |a| r.iter().find(|x| x.action == a).unwrap();
        assert!(get(Duplicate).enabled.is_err());
        assert!(get(EditSession).enabled.is_err());
        assert!(get(CopySsh).enabled.is_err());
        // A greyed row's key does nothing.
        assert_eq!(action_for_key(&r, "d"), None);
        assert_eq!(action_for_key(&r, "c"), Some(Close));
        // RC1 S5.04: nothing dropped greys Reconnect with the reason; it is never hidden on a remote tab.
        assert_eq!(get(Reconnect).enabled, Err(NOTHING_DROPPED));
        assert_eq!(
            rows(&f)[0].action,
            Reconnect,
            "first, where it is when dropped"
        );
        assert_eq!(
            action_for_key(&r, "r"),
            None,
            "a greyed row's key does nothing"
        );
        f.dropped = true;
        assert_eq!(action_for_key(&rows(&f), "r"), Some(Reconnect));
        f.dropped = false;
        // A local shell that is still running has nothing to reconnect: no row.
        assert!(!actions(&facts(TabKind::Local)).contains(&Reconnect));
        // Nothing to close beyond this tab: the section is hidden, not greyed.
        f.others = 0;
        f.left = 0;
        f.right = 0;
        let a = actions(&f);
        assert!(!a.contains(&CloseMore));
    }

    /// RC1 S5.04: the strip menu offers Reopen closed tab, greyed with the reason until a tab was closed; the
    /// history keeps the newest [`CLOSED_MAX`] and gives back the newest first.
    #[test]
    fn reopen_closed_tab_is_offered_and_remembers_the_newest() {
        let row = |n: usize| {
            strip_rows(n)
                .into_iter()
                .find(|r| r.action == ReopenClosed)
                .expect("Reopen closed tab row")
        };
        assert_eq!(row(0).enabled, Err(NOTHING_CLOSED));
        assert_eq!(action_for_key(&strip_rows(0), "r"), None);
        assert_eq!(row(1).enabled, Ok(()));
        assert_eq!(action_for_key(&strip_rows(1), "r"), Some(ReopenClosed));
        let mut stack = Vec::new();
        for i in 0..CLOSED_MAX + 3 {
            remember_closed(&mut stack, i);
        }
        assert_eq!(stack.len(), CLOSED_MAX);
        assert_eq!(stack.pop(), Some(CLOSED_MAX + 2), "newest first");
        assert_eq!(stack.first(), Some(&3), "the oldest were forgotten");
    }

    #[test]
    fn moving_a_tab_one_place_never_passes_hosts_or_an_end() {
        // [Hosts, a, b, c]
        let home = |j: usize| j == 0;
        assert_eq!(step_target(4, 2, true, home), Some(1));
        assert_eq!(step_target(4, 2, false, home), Some(3));
        assert_eq!(step_target(4, 1, true, home), None, "Hosts stays first");
        assert_eq!(step_target(4, 3, false, home), None, "already last");
        assert_eq!(step_target(4, 0, false, home), None, "Hosts never moves");
        assert_eq!(step_target(4, 9, true, home), None);
        // Without a Hosts tab the first tab can't go further left.
        assert_eq!(step_target(3, 0, true, |_| false), None);
        assert_eq!(step_target(3, 1, true, |_| false), Some(0));
    }

    #[test]
    fn a_drop_takes_the_target_place_and_hosts_takes_no_drop() {
        let home = |j: usize| j == 0;
        assert_eq!(drop_target(5, 1, 3, home), Some(3));
        assert_eq!(drop_target(5, 4, 2, home), Some(2));
        assert_eq!(drop_target(5, 2, 2, home), None, "same place");
        assert_eq!(drop_target(5, 2, 0, home), None, "onto Hosts");
        assert_eq!(drop_target(5, 0, 3, home), None, "Hosts isn't dragged");
        assert_eq!(
            drop_target(5, 2, 5, home),
            Some(4),
            "the strip's empty end: last"
        );
        assert_eq!(drop_target(5, 4, 5, home), None, "already last");
    }

    #[test]
    fn moving_keeps_the_active_tab_active_and_keys_with_their_tabs() {
        // Keys stand for tabs; `keep` is the active index.
        let start = vec![0u64, 10, 20, 30, 40];
        for (from, to, keep, want_order, want_keep) in [
            (1, 3, 1, vec![0, 20, 30, 10, 40], 3), // the active tab itself moves
            (1, 3, 2, vec![0, 20, 30, 10, 40], 1), // active shifts left
            (3, 1, 2, vec![0, 30, 10, 20, 40], 3), // active shifts right
            (1, 2, 4, vec![0, 20, 10, 30, 40], 4), // outside the range: unchanged
            (4, 1, 0, vec![0, 40, 10, 20, 30], 0), // Hosts (0) stays active and first
        ] {
            let mut v = start.clone();
            let k = move_item(&mut v, from, to, keep);
            assert_eq!(v, want_order, "{from}->{to}");
            assert_eq!(k, want_keep, "{from}->{to} keep {keep}");
            assert_eq!(v[k], start[keep], "the same tab is active");
        }
        // Identity-based targets: a menu or close sheet captured key 20 still finds it after the move.
        let mut v = start.clone();
        move_item(&mut v, 1, 4, 0);
        assert_eq!(resolve(&[20], &v), [1]);
    }

    #[test]
    fn the_move_section_and_its_shortcuts() {
        let mut f = facts(TabKind::Remote);
        assert!(!actions(&f).contains(&MoveMore), "nowhere to move: no row");
        f.can_left = true;
        f.can_right = true;
        assert!(actions(&f).contains(&MoveMore));
        let r = move_rows(&f);
        assert_eq!(
            r.iter().map(|r| r.action).collect::<Vec<_>>(),
            [Back, MoveLeft, MoveRight]
        );
        assert_eq!(r[1].shortcut, Some(MOVE_LEFT_SHORTCUT));
        f.active = false;
        assert!(move_rows(&f).iter().all(|r| r.shortcut.is_none()));
        f.can_right = false;
        assert_eq!(move_rows(&f).len(), 2);
        if crate::platform::IS_MAC {
            assert_eq!((MOVE_LEFT_SHORTCUT, MOVE_RIGHT_SHORTCUT), ("⌘⇧←", "⌘⇧→"));
        } else {
            assert_eq!(
                (MOVE_LEFT_SHORTCUT, MOVE_RIGHT_SHORTCUT),
                ("Ctrl+Alt+PgUp", "Ctrl+Alt+PgDn")
            );
        }
        let cmds = crate::palette::commands();
        assert!(
            cmds.iter()
                .any(|c| c.id == "a-tab-left" && c.shortcut == MOVE_LEFT_SHORTCUT)
        );
        assert!(
            cmds.iter()
                .any(|c| c.id == "a-tab-right" && c.shortcut == MOVE_RIGHT_SHORTCUT)
        );
        // Every row still fits: worst case with the Move row.
        let mut worst = facts(TabKind::Remote);
        worst.dropped = true;
        worst.can_left = true;
        assert_eq!(rows(&worst).len(), 12);
    }

    #[test]
    fn rename_has_a_shortcut_that_works_anywhere_on_each_os() {
        let f = facts(TabKind::Remote);
        let r = rows(&f);
        let rename = r.iter().find(|r| r.action == Rename).unwrap();
        assert_eq!(rename.shortcut, Some(RENAME_SHORTCUT));
        if crate::platform::IS_MAC {
            assert_eq!(RENAME_SHORTCUT, "⌘⇧R");
        } else {
            assert_eq!(RENAME_SHORTCUT, "Ctrl+Shift+F2");
        }
        let cmds = crate::palette::commands();
        assert!(
            cmds.iter()
                .any(|c| c.id == "a-rename-tab" && c.shortcut == RENAME_SHORTCUT)
        );
    }

    #[test]
    fn shortcuts_show_only_on_the_active_tab() {
        let mut f = facts(TabKind::Remote);
        assert!(rows(&f).iter().any(|r| r.shortcut.is_some()));
        f.active = false;
        assert!(rows(&f).iter().all(|r| r.shortcut.is_none()));
        assert!(
            strip_rows(1)
                .iter()
                .filter(|r| !matches!(r.action, Connect | ReopenClosed))
                .all(|r| r.shortcut.is_some())
        );
    }

    #[test]
    fn background_actions_activate_only_when_the_result_is_on_the_tab() {
        for a in [Reconnect, Rename, EditSession, OpenFiles, SplitRight] {
            assert!(a.activates(), "{a:?}");
        }
        for a in [
            CopyAddress,
            CopySsh,
            Disconnect,
            Close,
            CloseOthers,
            CloseLeft,
            CloseRight,
            Duplicate,
        ] {
            assert!(!a.activates(), "{a:?}");
        }
    }

    #[test]
    fn close_others_and_right_skip_hosts_and_the_tab_itself() {
        // [Hosts, a, b, c, d]
        let home = |j: usize| j == 0;
        assert_eq!(others(5, 2, home), vec![1, 3, 4]);
        assert_eq!(right_of(5, 2, home), vec![3, 4]);
        assert_eq!(right_of(5, 4, home), Vec::<usize>::new());
        assert_eq!(others(2, 1, home), Vec::<usize>::new());
        assert_eq!(left_of(5, 2, home), vec![1]);
        assert_eq!(
            left_of(5, 1, home),
            Vec::<usize>::new(),
            "Hosts never closes"
        );
        assert_eq!(left_of(5, 4, home), vec![1, 2, 3]);
        assert_eq!(left_of(5, 2, |j| j == 3), vec![0, 1]);
        assert_eq!(left_of(3, 9, home), vec![1, 2]);
        // Hosts anywhere (never closed by a bulk close).
        let home3 = |j: usize| j == 3;
        assert_eq!(others(5, 0, home3), vec![1, 2, 4]);
        assert_eq!(right_of(5, 1, home3), vec![2, 4]);
        assert_eq!(right_of(1, usize::MAX, home), Vec::<usize>::new());
    }

    #[test]
    fn a_captured_target_never_shifts_to_another_tab() {
        // Menu opened on "c" (key 30) at index 3; "Close tabs to the right" captured d, e.
        let before = [0, 10, 20, 30, 40, 50];
        let target = [30];
        let right: Vec<u64> = right_of(before.len(), 3, |j| j == 0)
            .iter()
            .map(|&i| before[i])
            .collect();
        assert_eq!(right, [40, 50]);
        // A tab opens before it (Commander inserts mid-list) and another closes.
        let now = [0, 10, 15, 30, 50];
        assert_eq!(resolve(&target, &now), [3]);
        assert_eq!(
            resolve(&right, &now),
            [4],
            "the closed tab is skipped, never replaced"
        );
        // The target itself closed: nothing runs.
        assert_eq!(resolve(&target, &[0, 10, 20]), Vec::<usize>::new());
    }

    #[test]
    fn rename_is_cleaned_capped_and_empty_restores() {
        assert_eq!(custom_title("  web 1 "), Some("web 1".into()));
        assert_eq!(custom_title("   "), None);
        assert_eq!(custom_title(""), None);
        assert_eq!(custom_title("a\u{1b}[31mb\nc"), Some("a[31mbc".into()));
        let long = "x".repeat(200);
        assert_eq!(custom_title(&long).unwrap().chars().count(), MAX_TITLE);
    }

    #[test]
    fn ssh_command_is_built_from_validated_fields_and_quoted() {
        assert_eq!(
            ssh_command(Some("root"), "db1.lab", None, None).unwrap(),
            "ssh root@db1.lab"
        );
        assert_eq!(ssh_command(None, "db1", Some(22), None).unwrap(), "ssh db1");
        assert_eq!(
            ssh_command(
                Some("ops"),
                "10.0.0.5",
                Some(2222),
                Some("jump1, admin@jump2:2200")
            )
            .unwrap(),
            "ssh -p 2222 -J jump1,admin@jump2:2200 ops@10.0.0.5"
        );
        // DOMAIN\user is legal and gets quoted.
        assert_eq!(
            ssh_command(Some("CORP\\ann"), "h", None, None).unwrap(),
            "ssh 'CORP\\ann@h'"
        );
        // Hostile fields never reach the clipboard.
        for (u, h, j) in [
            (None, "$(bad)", None),
            (None, "-oProxyCommand=x", None),
            (None, "a;b", None),
            (Some("x`id`"), "h", None),
            (Some("-l"), "h", None),
            (None, "h", Some("j;rm")),
            (None, "h", Some("-oProxyCommand=x")),
            (None, "h", Some("u@$(x)")),
            (None, "h", Some("j:notaport")),
            (None, "h c", None),
        ] {
            assert!(ssh_command(u, h, None, j).is_err(), "{u:?} {h} {j:?}");
        }
    }

    #[test]
    fn a_duplicated_local_shell_starts_in_its_directory_when_it_exists_here() {
        let tmp = std::env::temp_dir();
        let tmp = tmp.to_str().unwrap();
        assert_eq!(local_dir(Some(tmp)), Some(std::path::PathBuf::from(tmp)));
        assert_eq!(local_dir(Some("/no/such/dir/myxterm-test")), None);
        assert_eq!(local_dir(Some("relative/dir")), None);
        assert_eq!(local_dir(Some("")), None);
        assert_eq!(local_dir(None), None);
    }

    #[test]
    fn host_only_drops_user_and_port() {
        assert_eq!(host_only("root@db1:2222"), "db1");
        assert_eq!(host_only("db1"), "db1");
        assert_eq!(host_only("u@[fe80::1]:22"), "fe80::1");
        assert_eq!(host_only("fe80::1"), "fe80::1");
        assert_eq!(host_only("10.0.0.1:3389"), "10.0.0.1");
    }
}
