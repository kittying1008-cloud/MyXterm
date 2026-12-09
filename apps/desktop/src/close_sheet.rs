//! The text of the close confirmation (TERM-105 close guard; UI_SPEC §5 "close confirms with host name";
//! APP_REVIEW_R1 #14). Pure, so every wording is tested without a window: the sheet that is the last check before
//! a disconnect names the hosts it disconnects, their environment and how many sessions end.

use crate::workspace::{env_label, env_style, most_severe_env};

/// At most this many host lines; the rest are counted ("and 3 more"). Quitting with 100 tabs stays one sheet.
pub(crate) const MAX_HOST_LINES: usize = 6;

/// A remote connection a close ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Remote {
    /// What the title calls it: the saved session's name, else the host.
    pub name: String,
    /// `user@host[:port]` (or the port / host the connection uses for serial and Telnet).
    pub address: String,
    /// The jump chain (`a,b`), nearest first, when there is one.
    pub jump: Option<String>,
}

/// One live (not exited) pane that the close ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LivePane {
    /// `None`: a local shell.
    pub remote: Option<Remote>,
    /// The environment of *this pane's* session (`prod`, `staging`, ...), never the tab's aggregate.
    pub env: Option<String>,
}

/// What is being closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Scope {
    Pane,
    /// One tab, with its title.
    Tab(String),
    /// Several tabs.
    Tabs(usize),
    /// Quitting the app.
    Quit,
}

/// One line of the host list: environment, `user@host`, jump chain, and how many of the closing panes use it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostLine {
    pub env: Option<String>,
    pub address: String,
    pub jump: Option<String>,
    pub panes: usize,
}

impl HostLine {
    /// `user@host via a,b (2 panes)` as plain text (the sheet draws the same facts with the hop-chain component).
    #[cfg(test)]
    pub fn text(&self) -> String {
        let mut s = self.address.clone();
        if let Some(j) = &self.jump {
            s.push_str(" via ");
            s.push_str(j);
        }
        if self.panes > 1 {
            s.push_str(&format!(" ({} panes)", self.panes));
        }
        s
    }
}

/// The sheet's words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sheet {
    pub title: String,
    pub body: String,
    /// Every distinct remote target, in pane order (empty for a local-only close).
    pub hosts: Vec<HostLine>,
    /// Host lines not shown (beyond [`MAX_HOST_LINES`]).
    pub more: usize,
    /// After the list: local shells closing too, and what stops.
    pub tail: String,
    /// A PROD session is among the live panes (filled PROD plate, red border and confirm button, no keyboard default).
    pub prod: bool,
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

pub(crate) fn is_prod(env: Option<&str>) -> bool {
    env_style(env).is_some_and(|(col, _)| col == crate::theme::color::PROD)
}

/// What else rides on the connections a Disconnect ends (tab menu): it stops with them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Sharing {
    /// Panes of the tab whose Files panel is open on their connection.
    pub files: usize,
    /// Commander tabs over those connections, by title.
    pub commanders: Vec<String>,
    /// Transfers in flight on those connections (cancelled; partial files removed).
    pub transfers: usize,
    /// File operations in flight (delete, move, permissions …): they stop part-way.
    pub operations: usize,
    /// Running tunnels (only quitting stops them: they never stop with a tab; BUG-064).
    pub tunnels: usize,
}

impl Sharing {
    pub fn is_empty(&self) -> bool {
        self.files == 0
            && self.commanders.is_empty()
            && self.transfers == 0
            && self.operations == 0
            && self.tunnels == 0
    }

    /// "the Files panel, Commander “x” and 2 transfers in progress": what stops, in one phrase.
    pub(crate) fn phrase(&self) -> String {
        let mut parts = Vec::new();
        if self.files > 0 {
            parts.push(if self.files == 1 {
                "文件面板".to_string()
            } else {
                format!("{} 个文件面板", self.files)
            });
        }
        for c in &self.commanders {
            parts.push(format!("Commander 标签页“{c}”"));
        }
        if self.transfers > 0 {
            parts.push(format!(
                "{}正在传输（将取消并移除未完成文件）",
                plural(self.transfers, "项传输", "项传输")
            ));
        }
        if self.operations > 0 {
            parts.push(format!(
                "{}正在进行（将中途停止）",
                plural(self.operations, "项文件操作", "项文件操作")
            ));
        }
        if self.tunnels > 0 {
            parts.push(format!(
                "{}（经过隧道的连接将断开）",
                plural(self.tunnels, "条正在运行的隧道", "条正在运行的隧道")
            ));
        }
        match parts.len() {
            0 => String::new(),
            1 => parts.remove(0),
            n => {
                let last = parts.remove(n - 1);
                format!("{}及{last}", parts.join("、"))
            }
        }
    }
}

/// Whether a Disconnect asks first: when something else shares the connection (it would stop without warning),
/// always for PROD (UI_SPEC §5: the host is named before it is cut off), and whenever it ends more than one session.
/// Otherwise (one non-PROD session, nothing riding on it) it disconnects at once. That is the owner's trade
/// (TAB_MENU_R2 M2): a program running in that one session ends without a question, as a typed `exit` would; the tab,
/// its output and Reconnect stay.
pub(crate) fn disconnect_asks(live: &[LivePane], sharing: &Sharing) -> bool {
    !sharing.is_empty() || live.len() > 1 || live.iter().any(|p| is_prod(p.env.as_deref()))
}

/// The Disconnect confirmation (tab menu): the hosts it disconnects, that the tab stays, and exactly what else stops.
pub(crate) fn disconnect_sheet(tab: &str, live: &[LivePane], sharing: &Sharing) -> Sheet {
    let mut s = sheet(&Scope::Tab(tab.to_string()), live);
    // Same names, plates and host lines as Close; the verb and the consequences differ.
    s.title = s.title.replacen("关闭", "断开连接", 1);
    let n = live.iter().filter(|p| p.remote.is_some()).count();
    s.body = if n == 0 {
        "会话已结束。".to_string()
    } else {
        format!(
            "{}将结束，其中运行的任务将停止。标签页将保留输出和“重新连接”按钮：",
            plural(n, "个远程会话", "个远程会话")
        )
    };
    let stops = sharing.phrase();
    s.tail = if stops.is_empty() {
        String::new()
    } else {
        format!("同时停止：{stops}。")
    };
    s
}

/// [`sheet`] for a close that also cancels `runs` running "Run on hosts" jobs (TAB_MENU_R1 S2: a bulk close must
/// say so, even when the run is the only live thing in it).
pub(crate) fn sheet_with_runs(scope: &Scope, live: &[LivePane], runs: usize) -> Sheet {
    if runs == 0 {
        return sheet(scope, live);
    }
    let cancelled = format!("{}正在执行的主机任务将取消。", plural(runs, "个", "个"));
    if live.is_empty() {
        let what = match scope {
            Scope::Pane => "此窗格".to_string(),
            Scope::Tab(t) => format!("\u{201c}{t}\u{201d}"),
            Scope::Tabs(n) => format!("{n} 个标签页"),
            Scope::Quit => "MyXterm".to_string(),
        };
        return Sheet {
            title: format!("关闭 {what}？"),
            body: cancelled,
            hosts: Vec::new(),
            more: 0,
            tail: String::new(),
            prod: false,
        };
    }
    let mut s = sheet(scope, live);
    if s.tail.is_empty() {
        s.body = format!("{} {cancelled}", s.body);
    } else {
        s.tail = format!("{} {cancelled}", s.tail);
    }
    s
}

/// The Quit confirmation: [`sheet_with_runs`] plus what else quitting stops, the running tunnels, transfers and file
/// operations (BUG-064: they stopped without a question when nothing else was live). `work` alone makes Quit ask.
pub(crate) fn quit_sheet(live: &[LivePane], runs: usize, work: &Sharing) -> Sheet {
    let stops = work.phrase();
    if live.is_empty() && runs == 0 {
        return Sheet {
            title: "退出 MyXterm？".to_string(),
            body: format!("退出将停止{stops}。"),
            hosts: Vec::new(),
            more: 0,
            tail: String::new(),
            prod: false,
        };
    }
    let mut s = sheet_with_runs(&Scope::Quit, live, runs);
    if !stops.is_empty() {
        let also = format!("同时停止：{stops}。");
        s.tail = if s.tail.is_empty() {
            also
        } else {
            format!("{} {also}", s.tail)
        };
    }
    s
}

/// Builds the confirmation for closing `scope`, which holds the live panes `live` (at least one; a close with
/// nothing live doesn't ask). A local-only close keeps the original wording; a close that disconnects remote
/// sessions names them.
pub(crate) fn sheet(scope: &Scope, live: &[LivePane]) -> Sheet {
    let prod = live.iter().any(|p| is_prod(p.env.as_deref()));
    let remotes: Vec<(&Remote, Option<&str>)> = live
        .iter()
        .filter_map(|p| p.remote.as_ref().map(|r| (r, p.env.as_deref())))
        .collect();
    let locals = live.len() - remotes.len();

    if remotes.is_empty() {
        let what = match scope {
            Scope::Pane => "此窗格".to_string(),
            Scope::Tab(t) => format!("\u{201c}{t}\u{201d}"),
            Scope::Tabs(n) => format!("{n} 个标签页"),
            Scope::Quit => "MyXterm".to_string(),
        };
        return Sheet {
            title: format!("关闭 {what}？"),
            body: format!(
                "{}将断开连接，其中运行的任务将停止。",
                plural(live.len(), "个活动会话", "个活动会话")
            ),
            hosts: Vec::new(),
            more: 0,
            tail: String::new(),
            prod,
        };
    }

    // Distinct targets in pane order; two panes on one host are one line ("2 panes").
    let mut hosts: Vec<HostLine> = Vec::new();
    let mut names: Vec<&str> = Vec::new();
    for (r, env) in &remotes {
        if !names.contains(&r.name.as_str()) {
            names.push(&r.name);
        }
        match hosts
            .iter_mut()
            .find(|h| h.address == r.address && h.jump == r.jump && h.env.as_deref() == *env)
        {
            Some(h) => h.panes += 1,
            None => hosts.push(HostLine {
                env: env.map(str::to_string),
                address: r.address.clone(),
                jump: r.jump.clone(),
                panes: 1,
            }),
        }
    }
    let env = most_severe_env(remotes.iter().map(|(_, e)| e.map(str::to_string)))
        .map(|e| format!(" ({})", env_label(&e)))
        .unwrap_or_default();
    let named = match names.len() {
        1 => format!("\u{201c}{}\u{201d}", names[0]),
        n => format!(
            "“{}”及{}",
            names[0],
            plural(n - 1, "台其他主机", "台其他主机")
        ),
    };
    let title = match scope {
        Scope::Pane | Scope::Tab(_) => format!("关闭{named}{env}？"),
        Scope::Tabs(n) => format!("关闭 {n} 个标签页{env}？"),
        Scope::Quit => format!("关闭 MyXterm{env}？"),
    };
    let body = format!(
        "{}将断开连接：",
        plural(remotes.len(), "个活动远程会话", "个活动远程会话")
    );
    // Bounded, but a PROD host is never folded into "and N more" (TAB_MENU_R1 M2: close confirms with host name):
    // when the list is cut, every PROD line is kept, first, and the other lines fill what is left.
    let more = if hosts.len() > MAX_HOST_LINES {
        let (mut keep, rest): (Vec<HostLine>, Vec<HostLine>) =
            hosts.into_iter().partition(|h| is_prod(h.env.as_deref()));
        let room = MAX_HOST_LINES.saturating_sub(keep.len());
        let more = rest.len().saturating_sub(room);
        keep.extend(rest.into_iter().take(room));
        hosts = keep;
        more
    } else {
        0
    };
    let tail = if locals > 0 {
        format!(
            "{}也将关闭，其中运行的任务将停止。",
            plural(locals, "个本地 shell", "个本地 shell")
        )
    } else {
        "其中仍在运行的任务将停止。".to_string()
    };
    Sheet {
        title,
        body,
        hosts,
        more,
        tail,
        prod,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ssh(name: &str, address: &str, jump: Option<&str>, env: Option<&str>) -> LivePane {
        LivePane {
            remote: Some(Remote {
                name: name.into(),
                address: address.into(),
                jump: jump.map(str::to_string),
            }),
            env: env.map(str::to_string),
        }
    }

    fn local() -> LivePane {
        LivePane {
            remote: None,
            env: None,
        }
    }

    #[test]
    fn one_prod_pane_names_host_environment_and_address() {
        let s = sheet(
            &Scope::Pane,
            &[ssh("fw-edge-01", "admin@192.0.2.1", None, Some("prod"))],
        );
        assert_eq!(s.title, "关闭“fw-edge-01” (PROD)？");
        assert_eq!(s.body, "1 个活动远程会话将断开连接：");
        assert_eq!(s.hosts.len(), 1);
        assert_eq!(s.hosts[0].text(), "admin@192.0.2.1");
        assert_eq!(s.hosts[0].env.as_deref(), Some("prod"));
        assert!(s.prod);
        assert_eq!(s.more, 0);
    }

    #[test]
    fn hop_chain_is_listed() {
        let s = sheet(
            &Scope::Tab("core".into()),
            &[ssh(
                "core-sw",
                "netops@10.0.0.2",
                Some("bastion,dmz-jump"),
                Some("staging"),
            )],
        );
        assert_eq!(s.title, "关闭“core-sw” (STG)？");
        assert_eq!(s.hosts[0].text(), "netops@10.0.0.2 via bastion,dmz-jump");
        assert!(!s.prod);
    }

    #[test]
    fn mixed_split_names_every_host_and_the_most_severe_environment() {
        let s = sheet(
            &Scope::Tab("fw-edge-01".into()),
            &[
                ssh("lab-1", "root@lab-1", None, Some("lab")),
                ssh("fw-edge-01", "admin@192.0.2.1", None, Some("prod")),
                local(),
            ],
        );
        assert_eq!(s.title, "关闭“lab-1”及1 台其他主机 (PROD)？");
        assert_eq!(s.body, "2 个活动远程会话将断开连接：");
        let lines: Vec<String> = s.hosts.iter().map(HostLine::text).collect();
        assert_eq!(lines, ["root@lab-1", "admin@192.0.2.1"]);
        // Each line keeps its own pane's environment, never the tab's.
        assert_eq!(s.hosts[0].env.as_deref(), Some("lab"));
        assert_eq!(s.hosts[1].env.as_deref(), Some("prod"));
        assert_eq!(s.tail, "1 个本地 shell也将关闭，其中运行的任务将停止。");
        assert!(s.prod);
    }

    #[test]
    fn two_panes_on_one_host_are_one_line_with_a_count() {
        let s = sheet(
            &Scope::Tab("db".into()),
            &[
                ssh("db", "pg@db1", None, Some("prod")),
                ssh("db", "pg@db1", None, Some("prod")),
            ],
        );
        assert_eq!(s.title, "关闭“db” (PROD)？");
        assert_eq!(s.body, "2 个活动远程会话将断开连接：");
        assert_eq!(s.hosts.len(), 1);
        assert_eq!(s.hosts[0].text(), "pg@db1 (2 panes)");
    }

    #[test]
    fn unclassified_hosts_have_no_environment_suffix() {
        let s = sheet(&Scope::Pane, &[ssh("box", "me@box", None, None)]);
        assert_eq!(s.title, "关闭“box”？");
        assert!(!s.prod);
    }

    /// BUG-064: quitting with only tunnels or transfers running asks too, and names them; with sessions as well, the
    /// usual sheet gets an "Also stops" line.
    #[test]
    fn quit_names_running_tunnels_and_transfers() {
        let work = Sharing {
            tunnels: 2,
            transfers: 1,
            ..Sharing::default()
        };
        assert!(!work.is_empty());
        assert!(
            !Sharing {
                tunnels: 1,
                ..Sharing::default()
            }
            .is_empty()
        );
        let s = quit_sheet(&[], 0, &work);
        assert_eq!(s.title, "退出 MyXterm？");
        assert_eq!(
            s.body,
            "退出将停止1 项传输正在传输（将取消并移除未完成文件）及2 条正在运行的隧道（经过隧道的连接将断开）。"
        );
        assert!(!s.prod);
        let live = [ssh("db", "pg@db", None, Some("prod"))];
        let s = quit_sheet(&live, 0, &work);
        assert!(s.prod);
        assert!(s.title.starts_with("关闭 MyXterm"), "{}", s.title);
        assert!(
            s.tail.ends_with(
                "同时停止：1 项传输正在传输（将取消并移除未完成文件）及2 条正在运行的隧道（经过隧道的连接将断开）。"
            ),
            "{}",
            s.tail
        );
        // Nothing else running: exactly the old sheet.
        assert_eq!(
            quit_sheet(&live, 0, &Sharing::default()),
            sheet_with_runs(&Scope::Quit, &live, 0)
        );
    }

    #[test]
    fn many_tabs_and_quit_are_bounded() {
        let live: Vec<LivePane> = (0..10)
            .map(|i| ssh(&format!("h{i}"), &format!("u@h{i}"), None, None))
            .collect();
        let s = sheet(&Scope::Tabs(10), &live);
        assert_eq!(s.title, "关闭 10 个标签页？");
        assert_eq!(s.hosts.len(), MAX_HOST_LINES);
        assert_eq!(s.more, 10 - MAX_HOST_LINES);
        let mut live = live;
        live.push(ssh("p", "u@p", None, Some("production")));
        let s = sheet(&Scope::Quit, &live);
        assert_eq!(s.title, "关闭 MyXterm (PROD)？");
        assert!(s.prod);
        assert_eq!(s.body, "11 个活动远程会话将断开连接：");
    }

    #[test]
    fn disconnect_asks_only_when_something_shares_the_connection_or_prod() {
        let plain = [ssh("web", "u@web", None, None)];
        let prod = [ssh("db", "pg@db", None, Some("prod"))];
        let none = Sharing::default();
        assert!(!disconnect_asks(&plain, &none), "nothing shared: at once");
        assert!(
            disconnect_asks(&prod, &none),
            "PROD always names the host first"
        );
        let files = Sharing {
            files: 1,
            ..Sharing::default()
        };
        assert!(disconnect_asks(&plain, &files));
        let busy = Sharing {
            transfers: 2,
            ..Sharing::default()
        };
        assert!(disconnect_asks(&plain, &busy));
        let ops = Sharing {
            operations: 1,
            ..Sharing::default()
        };
        assert!(disconnect_asks(&plain, &ops), "a delete in flight is named");
        // A split tab with two live sessions always asks (R2 M2).
        let two = [ssh("a", "u@a", None, None), ssh("b", "u@b", None, None)];
        assert!(disconnect_asks(&two, &none));
    }

    #[test]
    fn disconnect_sheet_names_hosts_and_exactly_what_stops() {
        let sharing = Sharing {
            files: 1,
            commanders: vec!["Commander \u{b7} pg@db".into()],
            transfers: 2,
            operations: 0,
            tunnels: 0,
        };
        let s = disconnect_sheet("db", &[ssh("db", "pg@db", None, Some("prod"))], &sharing);
        assert_eq!(s.title, "断开连接“db” (PROD)？");
        assert_eq!(
            s.body,
            "1 个远程会话将结束，其中运行的任务将停止。标签页将保留输出和“重新连接”按钮："
        );
        assert_eq!(s.hosts[0].text(), "pg@db");
        assert_eq!(
            s.tail,
            "同时停止：文件面板、Commander 标签页“Commander · pg@db”及2 项传输正在传输（将取消并移除未完成文件）。"
        );
        assert!(s.prod);
        let s = disconnect_sheet(
            "web",
            &[ssh("web", "u@web", None, None)],
            &Sharing {
                transfers: 1,
                ..Sharing::default()
            },
        );
        assert_eq!(s.title, "断开连接“web”？");
        assert!(s.tail.starts_with("同时停止：1 项传输正在传输"));
        let s = disconnect_sheet(
            "web",
            &[ssh("web", "u@web", None, None)],
            &Sharing {
                operations: 2,
                ..Sharing::default()
            },
        );
        assert_eq!(s.tail, "同时停止：2 项文件操作正在进行（将中途停止）。");
        assert_eq!(
            disconnect_sheet("web", &[], &Sharing::default()).body,
            "会话已结束。"
        );
    }

    #[test]
    fn a_prod_host_is_never_folded_into_more() {
        // Seven plain hosts first, then two PROD ones at positions 8 and 9.
        let mut live: Vec<LivePane> = (0..7)
            .map(|i| ssh(&format!("h{i}"), &format!("u@h{i}"), None, None))
            .collect();
        live.push(ssh("db", "pg@db-prod", None, Some("prod")));
        live.push(ssh("fw", "admin@fw-prod", None, Some("prod")));
        let s = sheet(&Scope::Tabs(9), &live);
        let lines: Vec<String> = s.hosts.iter().map(HostLine::text).collect();
        assert_eq!(lines.len(), MAX_HOST_LINES);
        assert_eq!(&lines[..2], ["pg@db-prod", "admin@fw-prod"]);
        assert_eq!(s.more, 9 - MAX_HOST_LINES);
        // More PROD hosts than lines: all of them are listed, nothing PROD is counted in "more".
        let live: Vec<LivePane> = (0..8)
            .map(|i| ssh(&format!("p{i}"), &format!("u@p{i}"), None, Some("prod")))
            .chain([ssh("x", "u@x", None, None)])
            .collect();
        let s = sheet(&Scope::Quit, &live);
        assert_eq!(s.hosts.len(), 8);
        assert!(s.hosts.iter().all(|h| is_prod(h.env.as_deref())));
        assert_eq!(s.more, 1);
    }

    #[test]
    fn a_running_run_on_hosts_is_named() {
        let s = sheet_with_runs(&Scope::Tabs(2), &[], 1);
        assert_eq!(s.title, "关闭 2 个标签页？");
        assert_eq!(s.body, "1 个正在执行的主机任务将取消。");
        let s = sheet_with_runs(&Scope::Tabs(3), &[ssh("a", "u@a", None, None)], 2);
        assert!(
            s.tail.ends_with("2 个正在执行的主机任务将取消。"),
            "{}",
            s.tail
        );
        let s = sheet_with_runs(&Scope::Tabs(3), &[local()], 1);
        assert!(
            s.body.ends_with("1 个正在执行的主机任务将取消。"),
            "{}",
            s.body
        );
        assert_eq!(
            sheet_with_runs(&Scope::Pane, &[local()], 0),
            sheet(&Scope::Pane, &[local()])
        );
    }

    #[test]
    fn local_only_closes_keep_the_original_wording() {
        let s = sheet(&Scope::Pane, &[local()]);
        assert_eq!(s.title, "关闭 此窗格？");
        assert_eq!(s.body, "1 个活动会话将断开连接，其中运行的任务将停止。");
        assert!(s.hosts.is_empty() && s.tail.is_empty());
        let s = sheet(&Scope::Tab("zsh".into()), &[local(), local()]);
        assert_eq!(s.title, "关闭 “zsh”？");
        assert!(s.body.starts_with("2 个活动会话将断开连接，"));
        assert_eq!(
            sheet(&Scope::Tabs(3), &[local()]).title,
            "关闭 3 个标签页？"
        );
        assert_eq!(sheet(&Scope::Quit, &[local()]).title, "关闭 MyXterm？");
    }
}
