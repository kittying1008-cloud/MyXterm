//! Workspaces (WS-001) and opening many sessions at once (SESS-102), design review WORKSPACES_R1.
//!
//! - **Save** the window's tabs as a named workspace (`workspaces.toml`; references only, no secrets), list, rename,
//!   duplicate and delete them on the Workspaces page, and **open** one: its tabs are added after the open ones as
//!   **cold tabs**. Switching that parks live tabs is the next increment (R1 S1); nothing here closes a tab.
//! - **Cold tabs** show identity and layout and connect nothing until that tab's Connect (R1 Q2). Local shells start
//!   when looked at (R1 N4). Keys typed on a cold tab are dropped, never replayed after connect (R1 M8).
//! - **Bulk connect** ("Connect all eligible", "Connect restored tabs automatically", Open all / Open selected) runs
//!   through one queue (`cold::ConnectQueue`) and takes only eligible tabs: never PROD, a startup command, an unsaved
//!   host or a missing session (R1 M2/M3/M9).
//! - **Restore last session** (setting, off): the window's tabs are kept in `last-session.toml`, written a few seconds
//!   after the tabs change and at quit; turning the setting off deletes it (R1 S2).
//! - **Templates**: saved sessions and local shells only, no folders or unsaved hosts (R1 Q6).

use super::*;
use crate::cold::{self, Exclusion, PaneFacts, Slot};
use myxterm_sessions::workspaces::{
    self as wsf, PaneKind, SavedPane, SavedTab, SavedWorkspace, SplitLayout, Workspaces,
};

/// The last session is written this long after the last tab change (coalesced; no timer while nothing changes).
const LAST_WRITE_DELAY: std::time::Duration = std::time::Duration::from_secs(3);

/// A saved tab waiting for its Connect.
pub(super) struct ColdTab {
    pub uid: u64,
    pub saved: SavedTab,
    /// Why each pane can't connect as saved, from the last attempt (shown on the card next to the pane).
    pub errors: Vec<Option<String>>,
    pub icon: &'static str,
    /// Every pane is a local shell: it starts when the tab is looked at (R1 N4).
    pub local_only: bool,
    /// Some pane is PROD (current entry or saved snapshot): the keyboard starts on the card, not on Connect.
    pub prod: bool,
    pub connect_focus: FocusHandle,
    pub body_focus: FocusHandle,
}

impl ColdTab {
    /// Where the keyboard goes when the tab is shown: Connect (one Enter) unless PROD, which needs Tab then Enter.
    pub fn default_focus(&self) -> FocusHandle {
        match cold::card_start(self.prod) {
            cold::CardFocus::Body => self.body_focus.clone(),
            cold::CardFocus::Connect => self.connect_focus.clone(),
        }
    }

    pub fn has_session(&self, id: &str) -> bool {
        self.saved
            .panes
            .iter()
            .any(|p| p.session.as_deref() == Some(id))
    }
}

/// Why a cold tab is being connected.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Why {
    /// The tab was shown (local shells only).
    Looked,
    /// Its own Connect, its menu, or the user opened that session explicitly: consent for these hosts, PROD included.
    Asked,
    /// The bulk queue: eligible tabs only, checked again now (R1 M3: eligibility at dequeue).
    Queue,
}

/// What the name sheet saves.
#[derive(Clone, PartialEq, Eq)]
pub(super) enum NameMode {
    SaveWorkspace,
    SaveTemplate,
    Rename { id: String, template: bool },
}

/// The one-field sheet for Save workspace / Save as template / Rename (R1 Q9: overwrite is a second state of the
/// same sheet, default Cancel).
pub(super) struct NameSheet {
    mode: NameMode,
    input: Entity<TextInput>,
    error: Option<String>,
    /// The typed name is an existing workspace: "Replace" state (id, name, tab count).
    replace: Option<(String, String, usize)>,
    /// In the replace state, the keyboard is on Replace (false = Cancel, the default).
    on_replace: bool,
    buttons: FocusHandle,
    /// Where the keyboard was before the sheet (given back exactly on close, TAB_MENU_R1 M3).
    ret: Option<FocusHandle>,
    _sub: gpui::Subscription,
}

/// Workspaces state of the window.
pub(super) struct WsState {
    saved: Option<Workspaces>,
    load_error: Option<String>,
    /// The workspace opened or saved last in this window: the default name for Save.
    current: Option<String>,
    pub queue: cold::ConnectQueue,
    queue_task: Option<gpui::Task<()>>,
    /// The restore bar is up (after a restore or a bulk open); dismissed by the user or when nothing is cold.
    bar: bool,
    sheet: Option<NameSheet>,
    pub page_focus: FocusHandle,
    /// The keyboard row of the Workspaces page (workspaces, then templates).
    page_cursor: usize,
    last_task: Option<gpui::Task<()>>,
    last_written: Option<String>,
    /// Tabs closed in this window, newest last (Reopen closed tab, at most `tab_menu::CLOSED_MAX`).
    closed: Vec<SavedTab>,
}

impl WsState {
    pub fn new(cx: &mut App) -> WsState {
        WsState {
            saved: None,
            load_error: None,
            current: None,
            queue: cold::ConnectQueue::default(),
            queue_task: None,
            bar: false,
            sheet: None,
            page_focus: cx.focus_handle(),
            page_cursor: 0,
            last_task: None,
            last_written: None,
            closed: Vec::new(),
        }
    }
}

/// What the restore bar and "Connect all eligible" know about the cold tabs of the window.
#[derive(Default)]
pub(super) struct ColdSummary {
    pub cold: usize,
    pub eligible: Vec<u64>,
    pub excluded: Vec<(Exclusion, usize)>,
}

fn layout_to_saved(l: Layout) -> SplitLayout {
    match l {
        Layout::Columns => SplitLayout::Columns,
        Layout::Rows => SplitLayout::Rows,
        Layout::Grid => SplitLayout::Grid,
    }
}

fn layout_from_saved(l: SplitLayout) -> Layout {
    match l {
        SplitLayout::Columns => Layout::Columns,
        SplitLayout::Rows => Layout::Rows,
        SplitLayout::Grid => Layout::Grid,
    }
}

/// A pane's way to connect, checked before anything starts (so a 4-pane tab with one bad pane starts nothing).
enum Plan {
    Entry(Box<Entry>),
    Local(Option<std::path::PathBuf>),
    Ssh(Box<SshTarget>),
}

/// An unsaved destination from the file, validated like typed input: it must parse and print back the same
/// (R1 M9: a hand-edited `-oProxyCommand=…` never reaches ssh).
pub(super) fn adhoc_target(address: &str) -> Result<SshTarget, String> {
    if !wsf::plausible_address(address) {
        return Err("The saved address isn't valid".into());
    }
    let t = connect::parse(address)?;
    if t.label() != address || t.jump.is_some() || t.identity_file.is_some() {
        return Err("The saved address isn't valid".into());
    }
    Ok(t)
}

impl Workspace {
    // ---------------------------------------------------------------- files

    fn workspaces_path() -> Option<std::path::PathBuf> {
        myxterm_sessions::data_dir().map(|d| d.join("workspaces.toml"))
    }

    fn last_path(&self) -> Option<std::path::PathBuf> {
        if self.demo {
            return None;
        }
        myxterm_sessions::data_dir().map(|d| d.join("last-session.toml"))
    }

    /// The saved workspaces, loaded on first use (lazy: nothing is read at start unless restore is on).
    pub(super) fn saved_workspaces(&mut self) -> Result<&mut Workspaces, String> {
        if self.wsp.saved.is_none() {
            let loaded = if self.demo {
                let mut w = Workspaces::empty(std::env::temp_dir().join("myxterm-demo-ws.toml"));
                w.lock("Demo mode: workspaces aren't saved");
                Ok(w)
            } else {
                match Self::workspaces_path() {
                    Some(p) => Workspaces::load(p).map_err(|e| {
                        format!("Workspaces couldn't be read ({e}); the file was left untouched.")
                    }),
                    None => Err("No home directory: workspaces are unavailable.".into()),
                }
            };
            match loaded {
                Ok(mut w) => {
                    if let Err(why) = myxterm_sessions::data_writable() {
                        w.lock(why);
                    }
                    self.wsp.saved = Some(w);
                    self.wsp.load_error = None;
                }
                Err(e) => {
                    self.wsp.load_error = Some(e.clone());
                    return Err(e);
                }
            }
        }
        self.wsp
            .saved
            .as_mut()
            .ok_or_else(|| "Workspaces are unavailable.".to_string())
    }

    // ---------------------------------------------------------------- snapshot

    /// A pane as it is saved: a saved-session reference, a plain local shell (with its folder when `transient` and
    /// the shell reported one on this machine), or an unsaved SSH destination without jump hosts or key options.
    /// `None`: not saveable (unsaved Telnet, serial or mosh; an SSH destination the file couldn't reproduce).
    fn saved_pane_of(&self, p: &Pane, transient: bool, cx: &App) -> Option<SavedPane> {
        if let Some(id) = &p.session {
            let e = self.entry_by_id(id);
            return Some(SavedPane::session(
                id,
                e.map_or("", |e| e.name.as_str()),
                e.and_then(|e| e.environment.as_deref()),
            ));
        }
        let v = p.view.read(cx);
        match v.identity() {
            Identity::Local { .. } => {
                let cwd = transient
                    .then(|| v.cwd())
                    .flatten()
                    .filter(|d| {
                        let host = gethostname::gethostname().to_string_lossy().into_owned();
                        cold::cwd_is_local(&d.host, &host)
                    })
                    .map(|d| d.path.clone());
                Some(SavedPane::local(cwd.as_deref()))
            }
            Identity::Ssh(t) => {
                let label = t.label();
                adhoc_target(&label).ok().map(|_| SavedPane::ssh(&label))
            }
            _ => None,
        }
    }

    /// One tab as a workspace saves it, or `None` (a tool tab, or nothing in it can be saved). `transient`: as in
    /// [`Self::snapshot`].
    fn saved_tab_of(&self, tab: &Tab, transient: bool, cx: &App) -> Option<SavedTab> {
        let title = self.tab_names.get(&tab.key()).cloned();
        let saved = match tab {
            Tab::Terminal(t) => {
                let mut focused = 0;
                let mut panes = Vec::new();
                for (j, p) in t.panes.iter().enumerate() {
                    if let Some(sp) = self.saved_pane_of(p, transient, cx) {
                        if j == t.focused {
                            focused = panes.len();
                        }
                        panes.push(sp);
                    }
                }
                SavedTab {
                    title,
                    layout: layout_to_saved(t.layout),
                    focused: if transient { focused } else { 0 },
                    panes,
                }
            }
            Tab::Cold(t) => {
                let mut s = t.saved.clone();
                s.title = title;
                if !transient {
                    s.focused = 0;
                }
                s
            }
            Tab::Rdp(v) => {
                let id = self.rdp_ids.get(&v.entity_id())?;
                let e = self.entry_by_id(id);
                SavedTab {
                    title,
                    panes: vec![SavedPane::session(
                        id,
                        e.map_or("", |e| e.name.as_str()),
                        e.and_then(|e| e.environment.as_deref()),
                    )],
                    ..SavedTab::default()
                }
            }
            // Tool tabs (Settings, Tunnels, …) are window-wide, not part of a workspace.
            _ => return None,
        };
        (!saved.panes.is_empty()).then_some(saved)
    }

    /// The window's tabs as a workspace. `transient`: also local folders and the active tab (a saved workspace and the
    /// last session); a template takes neither.
    pub(super) fn snapshot(&self, transient: bool, cx: &App) -> SavedWorkspace {
        let mut tabs = Vec::new();
        let mut active = 0;
        for (i, tab) in self.tabs.iter().enumerate() {
            let Some(saved) = self.saved_tab_of(tab, transient, cx) else {
                continue;
            };
            if i == self.active && transient {
                active = tabs.len();
            }
            tabs.push(saved);
        }
        SavedWorkspace {
            active,
            tabs,
            ..SavedWorkspace::default()
        }
    }

    // ---------------------------------------------------------------- closed tabs

    /// Remembers tab `i` just before it closes, for Reopen closed tab (RC1 S5.04): what a workspace would save of it
    /// (saved sessions by id, local shells with their folder, unsaved SSH destinations). No connection, scrollback or
    /// secret is kept; tool tabs aren't remembered.
    pub(super) fn remember_closed_tab(&mut self, i: usize, cx: &App) {
        if let Some(saved) = self
            .tabs
            .get(i)
            .and_then(|t| self.saved_tab_of(t, true, cx))
        {
            crate::tab_menu::remember_closed(&mut self.wsp.closed, saved);
        }
    }

    /// How many closed tabs can come back.
    pub(super) fn closed_tabs(&self) -> usize {
        self.wsp.closed.len()
    }

    /// Reopen closed tab: the newest one comes back as a waiting tab at the end of the strip. Local shells start when
    /// it is shown (as a restored workspace's do); anything remote waits for its own Connect, PROD rules included.
    pub(super) fn reopen_closed_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(saved) = self.wsp.closed.pop() else {
            self.info = Some(format!("{}.", crate::tab_menu::NOTHING_CLOSED));
            cx.notify();
            return;
        };
        let title = saved.title.clone();
        let cold = self.new_cold(saved, cx);
        if let Some(title) = title {
            self.tab_names.insert(cold.uid, title);
        }
        self.tabs.push(Tab::Cold(cold));
        self.activate(self.tabs.len() - 1, window, cx);
        cx.notify();
    }

    // ---------------------------------------------------------------- cold tabs

    /// Whether `p` is PROD for gating: the current entry *or* the saved snapshot (never downgraded, R1 M1).
    fn pane_prod(&self, p: &SavedPane) -> bool {
        let now = p
            .session
            .as_deref()
            .and_then(|id| self.entry_by_id(id))
            .is_some_and(Entry::is_prod);
        now || myxterm_sessions::is_prod_tag(p.environment.as_deref())
    }

    /// A saved (or imported) session by id, for what a cold tab will connect to. Unlike `entry_by_id` this skips the
    /// identities kept for open tabs of deleted sessions: a deleted session is missing here (RC1 S12.06: a
    /// workspace tab of a session deleted while open still showed its endpoint and a working Connect).
    fn saved_entry(&self, id: &str) -> Option<&Entry> {
        self.store
            .as_ref()
            .and_then(|s| s.get(id))
            .or_else(|| self.imported.iter().find(|e| e.id == id))
    }

    fn pane_facts(&self, p: &SavedPane) -> PaneFacts {
        match p.kind {
            PaneKind::Local => PaneFacts::default(),
            PaneKind::Ssh => PaneFacts {
                unsaved: true,
                missing: p.address.is_none(),
                ..PaneFacts::default()
            },
            PaneKind::Session => {
                let e = p.session.as_deref().and_then(|id| self.saved_entry(id));
                PaneFacts {
                    missing: e.is_none(),
                    prod: self.pane_prod(p),
                    startup_command: e.is_some_and(|e| {
                        e.ssh
                            .remote_command
                            .as_deref()
                            .is_some_and(|c| !c.trim().is_empty())
                    }),
                    unsaved: false,
                    system_client: e.is_some_and(|e| self.desktop_leaves_app(e)),
                }
            }
        }
    }

    fn cold_exclusion(&self, t: &ColdTab) -> Option<Exclusion> {
        let facts: Vec<PaneFacts> = t.saved.panes.iter().map(|p| self.pane_facts(p)).collect();
        cold::exclusion(&facts)
    }

    /// Whether a pane starts a local shell (a plain one or a saved local session).
    fn pane_is_local(&self, p: &SavedPane) -> bool {
        match p.kind {
            PaneKind::Local => true,
            PaneKind::Ssh => false,
            PaneKind::Session => p
                .session
                .as_deref()
                .and_then(|id| self.entry_by_id(id))
                .is_some_and(|e| e.kind == Kind::Local && !e.is_prod()),
        }
    }

    fn new_cold(&self, saved: SavedTab, cx: &mut Context<Self>) -> ColdTab {
        let first = saved.panes.first();
        let icon = if saved.panes.len() > 1 {
            "grid"
        } else {
            match first.map(|p| p.kind) {
                Some(PaneKind::Local) => kind_icon(Kind::Local),
                Some(PaneKind::Ssh) => kind_icon(Kind::Ssh),
                _ => first
                    .and_then(|p| p.session.as_deref())
                    .and_then(|id| self.entry_by_id(id))
                    .map_or("kind-other", |e| kind_icon(e.kind)),
            }
        };
        let local_only =
            !saved.panes.is_empty() && saved.panes.iter().all(|p| self.pane_is_local(p));
        let prod = saved.panes.iter().any(|p| self.pane_prod(p));
        ColdTab {
            uid: next_tab_uid(cx),
            errors: vec![None; saved.panes.len()],
            saved,
            icon,
            local_only,
            prod,
            connect_focus: cx.focus_handle(),
            body_focus: cx.focus_handle(),
        }
    }

    /// Re-reads the PROD gate of cold tab `i` (a session edited to PROD after the restore).
    pub(super) fn refresh_cold_gate(&mut self, i: usize) {
        let prod = match self.tabs.get(i) {
            Some(Tab::Cold(t)) => t.saved.panes.iter().any(|p| self.pane_prod(p)),
            _ => return,
        };
        if let Some(Tab::Cold(t)) = self.tabs.get_mut(i) {
            t.prod = prod;
        }
    }

    pub(super) fn cold_title(&self, t: &ColdTab) -> String {
        match t.saved.panes.first() {
            Some(p) => self.saved_pane_title(p),
            None => "空标签页".into(),
        }
    }

    fn saved_pane_title(&self, p: &SavedPane) -> String {
        match p.kind {
            PaneKind::Local => match p.cwd.as_deref() {
                Some(d) => {
                    let home =
                        crate::platform::home_dir().map(|h| h.to_string_lossy().into_owned());
                    dir_label(d, home.as_deref())
                }
                None => shell_name(),
            },
            PaneKind::Ssh => p.address.clone().unwrap_or_else(|| "未保存的主机".into()),
            PaneKind::Session => p
                .session
                .as_deref()
                .and_then(|id| self.entry_by_id(id))
                .map(|e| e.name.clone())
                .or_else(|| p.name.clone().filter(|n| !n.is_empty()))
                .unwrap_or_else(|| "会话不存在".into()),
        }
    }

    /// The environment drawn on a cold tab: the current entry's, else the snapshot's; the most severe pane wins.
    pub(super) fn cold_env(&self, t: &ColdTab) -> Option<String> {
        most_severe_env(t.saved.panes.iter().map(|p| {
            match p.session.as_deref().and_then(|id| self.entry_by_id(id)) {
                Some(e) => e.environment.clone(),
                None => p.environment.clone(),
            }
        }))
    }

    pub(super) fn cold_hosts(&self, t: &ColdTab) -> String {
        t.saved
            .panes
            .iter()
            .map(
                |p| match p.session.as_deref().and_then(|id| self.saved_entry(id)) {
                    Some(e) => e.label(),
                    None => self.saved_pane_title(p),
                },
            )
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub(super) fn cold_tooltip(&self, t: &ColdTab) -> String {
        let mut lines = vec!["未连接 · 请在标签页中连接".to_string()];
        for p in &t.saved.panes {
            let env = if self.pane_prod(p) {
                " \u{b7} PROD"
            } else {
                ""
            };
            lines.push(format!("{}{env}", self.saved_pane_title(p)));
        }
        lines.join("\n")
    }

    /// Adds `w`'s tabs after the open ones as cold tabs (custom titles kept). `activate`: show the saved active tab.
    /// Returns the new tabs' keys. With "Connect restored tabs automatically", the eligible ones are queued.
    fn add_cold_tabs(
        &mut self,
        w: &SavedWorkspace,
        activate: bool,
        queue: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<u64> {
        let first = self.tabs.len();
        let mut keys = Vec::new();
        let counts: Vec<usize> = w.tabs.iter().map(|t| t.panes.len()).collect();
        let (order, shown) = cold::restore_order(&counts, w.active);
        for t in order.iter().map(|&i| &w.tabs[i]) {
            let cold = self.new_cold(t.clone(), cx);
            if let Some(title) = &t.title {
                self.tab_names.insert(cold.uid, title.clone());
            }
            keys.push(cold.uid);
            self.tabs.push(Tab::Cold(cold));
        }
        if keys.is_empty() {
            return keys;
        }
        self.wsp.bar = true;
        if activate {
            self.activate(first + shown, window, cx);
        }
        if queue {
            self.enqueue_eligible(&keys, window, cx);
        }
        cx.notify();
        keys
    }

    pub(super) fn cold_summary(&self, _cx: &App) -> ColdSummary {
        let mut s = ColdSummary::default();
        let mut counts: std::collections::BTreeMap<Exclusion, usize> = Default::default();
        for tab in &self.tabs {
            if let Tab::Cold(t) = tab {
                s.cold += 1;
                match self.cold_exclusion(t) {
                    None => s.eligible.push(t.uid),
                    Some(e) => *counts.entry(e).or_default() += 1,
                }
            }
        }
        s.excluded = counts.into_iter().collect();
        s
    }

    fn enqueue_eligible(&mut self, keys: &[u64], window: &mut Window, cx: &mut Context<Self>) {
        let eligible: Vec<u64> = keys
            .iter()
            .copied()
            .filter(|k| {
                matches!(self.tab_index(*k).and_then(|i| self.tabs.get(i)),
                    Some(Tab::Cold(t)) if self.cold_exclusion(t).is_none())
            })
            .collect();
        if eligible.is_empty() {
            return;
        }
        self.wsp.queue.push(eligible);
        self.queue_run(window, cx);
    }

    /// "Connect all eligible tabs" (restore bar, palette): the visible window's cold tabs that may connect in bulk.
    pub(super) fn connect_all_eligible(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let s = self.cold_summary(cx);
        if s.eligible.is_empty() {
            self.info = Some("No tab waiting to connect can connect in bulk.".into());
            cx.notify();
            return;
        }
        self.wsp.queue.resume();
        self.wsp.queue.push(s.eligible);
        self.queue_run(window, cx);
        cx.notify();
    }

    /// Something that can change the queue happened: a pane's sign-in moved or it ended, a tab closed. Nothing to
    /// do, and nothing looked at, unless the queue has work.
    pub(super) fn queue_event(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.wsp.queue.is_active() {
            self.queue_run(window, cx);
        }
    }

    /// The render-time safety net of [`Self::queue_run`]: a place is free, tabs wait, and nothing is armed (a place
    /// freed outside a pane event). Two comparisons per frame; the look itself runs after the frame.
    pub(super) fn queue_stalled(&self) -> bool {
        self.wsp.queue_task.is_none() && self.wsp.queue.has_room()
    }

    /// Looks at the queue once: frees finished places, starts the tabs whose turn it is, and arms at most one
    /// one-shot timer for the next moment that time alone changes something (`cold::ConnectQueue::wake`). The queue
    /// is driven by pane events ([`Self::queue_event`]); while sign-in cards wait for the user there is no timer at
    /// all, and nothing redraws (BUG-076: this was a 250 ms tick that notified the workspace for as long as any
    /// card waited).
    pub(super) fn queue_run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.wsp.queue_task = None;
        if !self.wsp.queue.is_active() {
            return;
        }
        let to_start = self.queue_step(cx);
        if !to_start.is_empty() {
            self.start_queued(to_start, window, cx);
            cx.notify();
        }
        let Some(wait) = self.queue_wake(cx) else {
            return;
        };
        self.wsp.queue_task = Some(cx.spawn_in(window, async move |ws, cx| {
            cx.background_executor().timer(wait).await;
            let _ = ws.update_in(cx, |ws, window, cx| {
                ws.queue_run(window, cx);
                // The restore bar counts the tabs still waiting.
                cx.notify();
            });
        }));
    }

    /// How each started tab holds its place, with its name for the pause message.
    fn queue_holds(
        &self,
        cx: &App,
    ) -> std::collections::HashMap<u64, ((Slot, Option<std::time::Duration>), String)> {
        let mut holds = std::collections::HashMap::new();
        for tab in &self.tabs {
            if let Tab::Terminal(t) = tab {
                // RC2 S12.07: a tab holds its slot until every pane is signed in (not just until its first card
                // is answered), and a pane that fails or ends before signing in pauses the queue.
                let hold = cold::tab_hold(
                    t.panes
                        .iter()
                        .map(|p| cold::pane_hold(&p.view.read(cx).queue_state(cx))),
                );
                holds.insert(t.uid, (hold, self.tab_label(tab, cx)));
            }
        }
        holds
    }

    fn queue_step(&mut self, cx: &mut Context<Self>) -> Vec<u64> {
        let now = std::time::Instant::now();
        let holds = self.queue_holds(cx);
        self.wsp.queue.step(
            now,
            |k| holds.get(&k).map_or(Slot::Done, |h| h.0.0),
            |k| holds.get(&k).map(|h| h.1.clone()).unwrap_or_default(),
        )
    }

    /// When the queue next needs a look by itself, if ever (read after the step, with the tabs it just started).
    fn queue_wake(&self, cx: &App) -> Option<std::time::Duration> {
        let holds = self.queue_holds(cx);
        self.wsp.queue.wake(std::time::Instant::now(), |k| {
            holds.get(&k).map_or((Slot::Done, None), |h| h.0)
        })
    }

    /// Starts queued tabs; eligibility is checked again now (R1 M3). A background conversion never moves the keyboard.
    fn start_queued(&mut self, keys: Vec<u64>, window: &mut Window, cx: &mut Context<Self>) {
        for k in keys {
            match self.tab_index(k) {
                Some(i) if matches!(self.tabs.get(i), Some(Tab::Cold(_))) => {
                    if !self.connect_cold(i, Why::Queue, window, cx) {
                        self.wsp.queue.release(k);
                    }
                }
                _ => self.wsp.queue.release(k),
            }
        }
    }

    /// The panes a saved session opens in (terminal kinds); `Err` with the reason shown on the card.
    fn plan_pane(&self, p: &SavedPane) -> Result<Plan, String> {
        match p.kind {
            PaneKind::Local => Ok(Plan::Local(crate::tab_menu::local_dir(p.cwd.as_deref()))),
            PaneKind::Ssh => p
                .address
                .as_deref()
                .ok_or_else(|| "The saved address isn't valid".to_string())
                .and_then(adhoc_target)
                .map(|t| Plan::Ssh(Box::new(t))),
            PaneKind::Session => {
                let id = p.session.as_deref().unwrap_or_default();
                let Some(e) = self.saved_entry(id).cloned() else {
                    // R1 M10: "unavailable" is not "deleted".
                    return Err(cold::missing_session_text(
                        self.store.is_some(),
                        p.name.as_deref(),
                        id,
                    ));
                };
                match e.kind {
                    Kind::Ssh => target_of(&e).map(|_| ())?,
                    Kind::Mosh => connect::mosh_session(&e).map(|_| ())?,
                    Kind::Serial if e.serial.port.trim().is_empty() => {
                        return Err("No serial port: edit the session and pick one".into());
                    }
                    _ => {}
                }
                Ok(Plan::Entry(Box::new(e)))
            }
        }
    }

    /// A pane for saved session `e` (terminal kinds), wired like any other.
    fn entry_pane(
        &mut self,
        e: &Entry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Pane, String> {
        let session = Some(e.id.clone());
        match e.kind {
            Kind::Local => {
                let (cmd, shell, notice) = crate::shells::session_command(e);
                if notice.is_some() {
                    self.banner = notice;
                }
                self.new_pane(cmd, Identity::Local { shell }, session, window, cx)
                    .map_err(|err| err.to_string())
            }
            Kind::Mosh => {
                let (cmd, label) = connect::mosh_session(e)?;
                self.new_pane(
                    cmd.clone(),
                    Identity::Mosh { label, launch: cmd },
                    session,
                    window,
                    cx,
                )
                .map_err(|err| err.to_string())
            }
            Kind::Serial => {
                let identity = Identity::Serial {
                    port: myxterm_serial::preferred_path(e.serial.port.trim()),
                    settings: e.serial.summary(),
                    break_len: crate::backends::break_duration(&e.serial),
                };
                let spec = crate::backends::serial_spec(&e.serial);
                TerminalView::open_stream(spec, identity, cx)
                    .map(|view| self.wire_pane(view, session, window, cx))
                    .map_err(|err| err.to_string())
            }
            Kind::Telnet => {
                let port = e.port.unwrap_or(myxterm_sessions::TELNET_PORT);
                let spec = crate::backends::telnet_spec(&e.host, port, (100, 30));
                let identity = Identity::Telnet {
                    host: e.host.trim().to_string(),
                    port,
                };
                TerminalView::open_stream(spec, identity, cx)
                    .map(|view| self.wire_pane(view, session, window, cx))
                    .map_err(|err| err.to_string())
            }
            Kind::Ssh => {
                let target = target_of(e)?;
                self.ssh_pane(target, session, window, cx)
                    .map_err(|err| err.to_string())
            }
            Kind::Rdp | Kind::Vnc => Err("A remote desktop can't share a tab".into()),
        }
    }

    /// Connects cold tab `i` in place: same position, key, title and layout (R1 M7). Every pane is checked first;
    /// if one can't connect as saved, nothing starts and the card says why per pane. Returns whether it started.
    pub(super) fn connect_cold(
        &mut self,
        i: usize,
        why: Why,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(Tab::Cold(t)) = self.tabs.get(i) else {
            return false;
        };
        let trigger = match why {
            Why::Looked => cold::Trigger::Looked,
            Why::Asked => cold::Trigger::Asked,
            Why::Queue => cold::Trigger::Queue,
        };
        // Eligibility now, not when queued: a session edited to PROD meanwhile doesn't connect (R1 M3).
        if !cold::may_start(trigger, t.local_only, self.cold_exclusion(t)) {
            return false;
        }
        let uid = t.uid;
        let had_focus = t.connect_focus.is_focused(window) || t.body_focus.is_focused(window);
        let saved = t.saved.clone();
        // It no longer waits; a slot the queue gave it stays until its sign-in ends or the tab closes (RC3 S12.07:
        // `remove` here freed the slot at once, so all of Open all reached the servers before one password was
        // answered, and a failed sign-in never paused the rest).
        self.wsp.queue.connecting(uid);
        // A remote desktop tab: it opens the way it always does (a tab or the system client), in this tab's place.
        if let [p] = saved.panes.as_slice()
            && let Some(e) = p
                .session
                .as_deref()
                .and_then(|id| self.entry_by_id(id))
                .cloned()
            && matches!(e.kind, Kind::Rdp | Kind::Vnc)
        {
            if why == Why::Queue {
                // In the background: the tab takes the cold tab's place without being shown or focused.
                return self.queue_desktop(uid, e, window, cx);
            }
            let before = self.tabs.len();
            self.tabs.remove(i);
            self.forget_tab(uid);
            if self.active > i || self.active >= self.tabs.len() {
                self.active = self.active.saturating_sub(1);
            }
            self.open_entry(&e, true, window, cx);
            if self.tabs.len() == before {
                // The new tab was pushed at the end (and activated): put it where the cold tab was.
                let last = self.tabs.len() - 1;
                self.active = crate::tab_menu::move_item(&mut self.tabs, last, i, self.active);
            } else {
                let a = self.active;
                self.activate(a, window, cx);
            }
            self.tabs_changed(cx);
            cx.notify();
            return true;
        }
        let plans: Vec<Result<Plan, String>> =
            saved.panes.iter().map(|p| self.plan_pane(p)).collect();
        if plans.iter().any(Result::is_err) {
            if let Some(Tab::Cold(t)) = self.tabs.get_mut(i) {
                t.errors = plans.iter().map(|r| r.as_ref().err().cloned()).collect();
            }
            cx.notify();
            return false;
        }
        let mut panes = Vec::new();
        let mut failed = Vec::new();
        let mut opened = Vec::new();
        for plan in plans.into_iter().flatten() {
            let made = match plan {
                Plan::Entry(e) => {
                    opened.push(e.id.clone());
                    self.entry_pane(&e, window, cx)
                }
                Plan::Local(dir) => self
                    .new_pane(
                        local_command(dir),
                        Identity::Local {
                            shell: shell_name(),
                        },
                        None,
                        window,
                        cx,
                    )
                    .map_err(|e| e.to_string()),
                Plan::Ssh(target) => self
                    .ssh_pane(*target, None, window, cx)
                    .map_err(|e| e.to_string()),
            };
            match made {
                Ok(p) => panes.push(p),
                Err(e) => failed.push(e),
            }
        }
        if !opened.is_empty() {
            for id in &opened {
                crate::app_settings::push_recent(&mut self.recent, id);
            }
            self.save_settings();
        }
        if panes.is_empty() {
            if let Some(Tab::Cold(t)) = self.tabs.get_mut(i) {
                t.errors = failed.into_iter().map(Some).collect();
            }
            cx.notify();
            return false;
        }
        if !failed.is_empty() {
            self.banner = Some(format!(
                "{} of the tab's panes couldn't start: {}",
                failed.len(),
                failed.join("; ")
            ));
        }
        let focused = saved.focused.min(panes.len() - 1);
        let focus = panes[focused].view.focus_handle(cx);
        self.tabs[i] = Tab::Terminal(TermTab::new(
            uid,
            panes,
            focused,
            layout_from_saved(saved.layout),
        ));
        // The keyboard follows only if it was on this tab's card (or the user asked for this tab): a queued
        // conversion in the background never moves it (R1 Q9).
        if cold::keyboard_follows(trigger, i == self.active, had_focus) {
            window.focus(&focus, cx);
            if self.dock_visible(cx) {
                self.ensure_files(window, cx);
            }
        }
        if !self.tabs.iter().any(|t| matches!(t, Tab::Cold(_))) {
            self.wsp.bar = false;
        }
        self.tabs_changed(cx);
        cx.notify();
        true
    }

    /// The queue connects cold remote-desktop tab `uid` (session `e`): its RDP tab takes the cold tab's place, in the
    /// background. The credential's keychain record is read off the UI thread first, as for every open (BUG-019);
    /// the cold tab stays until that is done. Returns whether it started.
    fn queue_desktop(
        &mut self,
        uid: u64,
        e: Entry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let jumps = self.jump_sessions(e.jump.as_deref());
        let unread = crate::vault_io::uncached_for(&e, &jumps);
        if unread.is_empty() {
            return self.desktop_into_cold(uid, &e.id, window, cx);
        }
        self.read_credentials_then(e, unread, window, cx, move |ws, e, window, cx| {
            if !ws.desktop_into_cold(uid, &e.id, window, cx) {
                ws.wsp.queue.release(uid);
                // A place freed after the keychain read, outside any pane event: the next tab starts now.
                ws.queue_event(window, cx);
            }
        });
        true
    }

    /// Puts the built-in RDP tab of saved session `id` where cold tab `uid` is, for the queue: the active tab stays
    /// the active tab, and the keyboard moves only if it was on this cold tab's card (BUG-073). Everything is
    /// checked again now, with the session as it is now: the tab may have been closed, connected by hand, or its
    /// session edited (to PROD, to the system client) while the queue or the keychain took their time.
    fn desktop_into_cold(
        &mut self,
        uid: u64,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(i) = self.tab_index(uid) else {
            return false;
        };
        let Some(Tab::Cold(t)) = self.tabs.get(i) else {
            return false;
        };
        if !cold::may_start(cold::Trigger::Queue, t.local_only, self.cold_exclusion(t)) {
            return false;
        }
        let had_focus = t.connect_focus.is_focused(window) || t.body_focus.is_focused(window);
        let Some(e) = self.entry_by_id(id).cloned() else {
            return false;
        };
        let view = match self.new_rdp_view(&e, window, cx) {
            Ok(v) => v,
            Err(m) => {
                if let Some(Tab::Cold(t)) = self.tabs.get_mut(i) {
                    t.errors = vec![Some(m)];
                }
                cx.notify();
                return false;
            }
        };
        crate::app_settings::push_recent(&mut self.recent, &e.id);
        self.save_settings();
        let active = i == self.active;
        if !active {
            // Hidden RDP tabs draw nothing and ask their server to stop sending (RDP_EMBED_R1 Q4, P-10).
            view.update(cx, |v, cx| v.set_visible(false, window, cx));
        }
        let focus = view.focus_handle(cx);
        let key = view.entity_id().as_u64();
        self.forget_tab(uid);
        self.tabs[i] = Tab::Rdp(view);
        // The tab keeps its place in the most-recently-used order under its new key.
        for k in self.tab_mru.iter_mut().filter(|k| **k == uid) {
            *k = key;
        }
        if cold::keyboard_follows(cold::Trigger::Queue, active, had_focus) {
            window.focus(&focus, cx);
        }
        if !self.tabs.iter().any(|t| matches!(t, Tab::Cold(_))) {
            self.wsp.bar = false;
        }
        self.tabs_changed(cx);
        cx.notify();
        true
    }

    /// "Remove from tab" on a missing session's pane: the open tab only; the saved workspace is unchanged (R1 Q5).
    fn remove_cold_pane(
        &mut self,
        key: u64,
        pane: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(i) = self.tab_index(key) else { return };
        let empty = match self.tabs.get_mut(i) {
            Some(Tab::Cold(t)) if pane < t.saved.panes.len() => {
                t.saved.panes.remove(pane);
                t.errors = vec![None; t.saved.panes.len()];
                t.saved.focused = t.saved.focused.min(t.saved.panes.len().saturating_sub(1));
                t.saved.panes.is_empty()
            }
            _ => return,
        };
        if empty {
            self.close_now(vec![i], window, cx);
            return;
        }
        let saved = match self.tabs.get(i) {
            Some(Tab::Cold(t)) => t.saved.clone(),
            _ => return,
        };
        let fresh = self.new_cold(saved, cx);
        if let Some(Tab::Cold(t)) = self.tabs.get_mut(i) {
            t.icon = fresh.icon;
            t.local_only = fresh.local_only;
            t.prod = fresh.prod;
        }
        self.refocus_active(window, cx);
        self.tabs_changed(cx);
        cx.notify();
    }

    // ---------------------------------------------------------------- open many (SESS-102)

    /// Whether `id` is in a multi-selection of the tree, and how many rows that selection has.
    pub(super) fn selection_size_with(&self, id: &str) -> Option<usize> {
        use crate::session_tree::Key;
        let n = self.tree.sel.len();
        (n > 1
            && (self.tree.sel.contains(&Key::Session(id.to_string()))
                || self.tree.sel.contains(&Key::Favorite(id.to_string()))))
        .then_some(n)
    }

    /// The one bulk-open path: de-duplicated, capped at 50 (said when it cuts), asks above ten (R1 S4).
    pub(super) fn request_open_many(
        &mut self,
        ids: Vec<String>,
        from: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut seen = std::collections::HashSet::new();
        let ids: Vec<String> = ids
            .into_iter()
            .filter(|id| seen.insert(id.clone()))
            .collect();
        let total = ids.len();
        if total == 0 {
            return;
        }
        let (n, ask) = cold::open_many_plan(total, sidebar_tree::OPEN_ALL_MAX);
        let ids: Vec<String> = ids.into_iter().take(n).collect();
        if !ask {
            self.open_many(&ids, window, cx);
            return;
        }
        let prod = ids
            .iter()
            .filter(|id| self.entry_by_id(id).is_some_and(Entry::is_prod))
            .count();
        let mut lines =
            cold::open_many_lines(n, prod, self.open_many_cold, (total > n).then_some(total));
        let desktops = ids
            .iter()
            .filter(|id| {
                self.entry_by_id(id)
                    .is_some_and(|e| matches!(e.kind, Kind::Rdp | Kind::Vnc))
            })
            .count();
        if desktops > 0 {
            lines.push(format!(
                "{desktops} {} a remote desktop (a helper or the system client each).",
                if desktops == 1 { "is" } else { "are" }
            ));
        }
        lines.push(from);
        self.ask(
            sidebar_tree::Confirm {
                title: format!("Open {n} sessions?"),
                lines,
                prod,
                button: format!("Open {n}"),
                action: sidebar_tree::ConfirmAction::OpenAll(ids),
                on_confirm: false,
            },
            window,
            cx,
        );
    }

    /// Opens sessions as tabs at once (layout first): one settings write, one activation. Already open ones are
    /// counted, not focused one by one. Then, unless "Open … without connecting" is on, the eligible tabs connect
    /// through the queue; PROD and the others wait for their own Connect (R1 S3/Q4).
    pub(super) fn open_many(
        &mut self,
        ids: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A tab of one of these sessions that is there but not connected is not "already open": it connects with the
        // others (BUG-079).
        let split = cold::open_many_split(ids.iter().map(String::as_str), |id| {
            self.already_open(id, cx)
        });
        let already = split.live;
        // A tab of one of these sessions that ended (refused, sign-in cancelled, disconnected) connects again in
        // place, at once, like its own Reconnect (BUG-085); PROD stays as it is.
        let mut retried = cold::Retried::default();
        if !self.open_many_cold {
            for (key, id) in &split.ended {
                retried += self.reconnect_ended(*key, id, cx);
            }
        }
        let mut tabs = Vec::new();
        for id in &split.new {
            let Some(e) = self.entry_by_id(id) else {
                continue;
            };
            tabs.push(SavedTab {
                panes: vec![SavedPane::session(&e.id, &e.name, e.environment.as_deref())],
                ..SavedTab::default()
            });
        }
        let connect = !self.open_many_cold;
        if tabs.is_empty() && connect && !split.cold.is_empty() {
            self.enqueue_eligible(&split.cold, window, cx);
        }
        if tabs.is_empty() {
            let notes = cold::open_many_notes(already, retried, 0);
            if !notes.is_empty() {
                self.info = Some(notes);
                cx.notify();
            }
            return;
        }
        for t in &tabs {
            if let Some(id) = t.panes[0].session.as_deref() {
                crate::app_settings::push_recent(&mut self.recent, id);
            }
        }
        self.save_settings();
        let w = SavedWorkspace {
            tabs,
            ..SavedWorkspace::default()
        };
        // Here the bulk-open setting decides (local shells among them start when shown). The new tabs and the
        // waiting ones of the same sessions go through the queue together.
        let keys = self.add_cold_tabs(&w, true, false, window, cx);
        if connect {
            let all: Vec<u64> = keys.iter().chain(&split.cold).copied().collect();
            self.enqueue_eligible(&all, window, cx);
        }
        let prod = keys
            .iter()
            .filter(|k| {
                matches!(self.tab_index(**k).and_then(|i| self.tabs.get(i)),
                    Some(Tab::Cold(t)) if t.prod)
            })
            .count();
        let prod = if self.open_many_cold { 0 } else { prod };
        let notes = cold::open_many_notes(already, retried, prod);
        if !notes.is_empty() {
            self.info = Some(notes);
        }
        cx.notify();
    }

    // ---------------------------------------------------------------- workspaces

    pub(super) fn palette_workspaces(&self) -> Vec<crate::palette::WorkspaceRow> {
        let Some(w) = self.wsp.saved.as_ref() else {
            // Not loaded yet: the palette doesn't read files while typing; the page or a save loads them.
            return Vec::new();
        };
        w.workspaces()
            .iter()
            .map(|x| crate::palette::WorkspaceRow {
                id: x.id.clone(),
                name: x.name.clone(),
                template: false,
            })
            .chain(w.templates().iter().map(|x| crate::palette::WorkspaceRow {
                id: x.id.clone(),
                name: x.name.clone(),
                template: true,
            }))
            .collect()
    }

    /// A palette row for a workspace / template: icon, label, detail, environment.
    pub(super) fn palette_workspace_row(
        &self,
        id: &str,
        template: bool,
    ) -> Option<(&'static str, String, String, Option<String>)> {
        let w = self.wsp.saved.as_ref()?;
        let x = if template { w.template(id) } else { w.get(id) }?;
        let prod = self.workspace_prod(x);
        let label = if template {
            format!("New from template: {}", x.name)
        } else {
            format!("Open workspace: {}", x.name)
        };
        let detail = format!(
            "{} {}",
            x.tabs.len(),
            if x.tabs.len() == 1 { "tab" } else { "tabs" }
        );
        Some((
            "grid",
            label,
            detail,
            (prod > 0).then(|| "prod".to_string()),
        ))
    }

    /// Tabs of `w` with a PROD pane.
    fn workspace_prod(&self, w: &SavedWorkspace) -> usize {
        w.tabs
            .iter()
            .filter(|t| t.panes.iter().any(|p| self.pane_prod(p)))
            .count()
    }

    /// Opens saved workspace `id`: its tabs come after the open ones, cold (R1 S1).
    pub(super) fn open_saved_workspace(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let w = match self.saved_workspaces() {
            Ok(ws) => ws.get(id).cloned(),
            Err(e) => {
                self.banner = Some(e);
                cx.notify();
                return;
            }
        };
        let Some(w) = w else { return };
        self.wsp.current = Some(w.id.clone());
        let n = self
            .add_cold_tabs(&w, true, self.connect_restored, window, cx)
            .len();
        self.info = Some(format!(
            "Opened \u{201c}{}\u{201d}: {n} {} added, not connected.",
            w.name,
            if n == 1 { "tab" } else { "tabs" }
        ));
        cx.notify();
    }

    pub(super) fn open_template(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let w = match self.saved_workspaces() {
            Ok(ws) => ws.template(id).cloned(),
            Err(e) => {
                self.banner = Some(e);
                cx.notify();
                return;
            }
        };
        let Some(w) = w else { return };
        // A new, unsaved workspace: Save asks for its name.
        self.wsp.current = None;
        let n = self
            .add_cold_tabs(&w, true, self.connect_restored, window, cx)
            .len();
        self.info = Some(format!(
            "New workspace from \u{201c}{}\u{201d}: {n} {} added, not connected. Save workspace to keep it.",
            w.name,
            if n == 1 { "tab" } else { "tabs" }
        ));
        cx.notify();
    }

    pub(super) fn open_workspaces_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        if let Err(e) = self.saved_workspaces() {
            self.banner = Some(e);
        }
        let i = match self.tabs.iter().position(|t| matches!(t, Tab::Workspaces)) {
            Some(i) => i,
            None => {
                self.tabs.push(Tab::Workspaces);
                self.tabs.len() - 1
            }
        };
        self.activate(i, window, cx);
    }

    // ---------------------------------------------------------------- last session

    /// Start: the last session's tabs, cold (only with "Restore last session on start").
    pub(super) fn restore_last_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.last_path() else { return };
        match wsf::load_last(&path) {
            Ok(Some(w)) => {
                self.wsp.last_written = Some(wsf::last_text(&w));
                self.add_cold_tabs(&w, true, self.connect_restored, window, cx);
            }
            Ok(None) => {}
            Err(e) => {
                self.banner = Some(format!(
                    "The last session couldn't be restored ({e}); the file was left untouched."
                ));
            }
        }
    }

    /// The tabs changed: write the last session a few seconds later (coalesced; nothing while the setting is off).
    pub(super) fn tabs_changed(&mut self, cx: &mut Context<Self>) {
        if !self.restore_last || self.demo || self.wsp.last_task.is_some() {
            return;
        }
        self.wsp.last_task = Some(cx.spawn(async move |ws, cx| {
            cx.background_executor().timer(LAST_WRITE_DELAY).await;
            let _ = ws.update(cx, |ws, cx| {
                ws.wsp.last_task = None;
                ws.write_last_session_now(cx);
            });
        }));
    }

    /// Writes the last session now (skipped when the text is unchanged; an empty window removes the file).
    pub(super) fn write_last_session_now(&mut self, cx: &mut Context<Self>) {
        if !self.restore_last {
            return;
        }
        let Some(path) = self.last_path() else { return };
        let w = self.snapshot(true, cx);
        if w.tabs.is_empty() {
            if self.wsp.last_written.is_some() || path.exists() {
                let _ = wsf::delete_last(&path);
                self.wsp.last_written = None;
            }
            return;
        }
        let text = wsf::last_text(&w);
        if self.wsp.last_written.as_deref() == Some(text.as_str()) {
            return;
        }
        match wsf::save_last(&path, &w) {
            Ok(()) => self.wsp.last_written = Some(text),
            Err(e) => self.banner = Some(format!("The open tabs couldn't be remembered: {e}")),
        }
    }

    /// Settings → Restore last session. Off deletes the file (the list of hosts goes with it, R1 S2).
    pub(super) fn set_restore_last(&mut self, on: bool) {
        self.restore_last = on;
        if !on {
            self.wsp.last_task = None;
            self.wsp.last_written = None;
            if let Some(p) = self.last_path()
                && let Err(e) = wsf::delete_last(&p)
            {
                self.banner = Some(format!("The remembered tabs couldn't be deleted: {e}"));
            }
        }
    }

    // ---------------------------------------------------------------- name sheet

    pub(super) fn open_name_sheet(
        &mut self,
        mode: NameMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.menu = None;
        self.palette = None;
        let current = self.wsp.current.clone();
        let empty = matches!(mode, NameMode::SaveWorkspace | NameMode::SaveTemplate)
            && self.snapshot(false, cx).tabs.is_empty();
        let ws = match self.saved_workspaces() {
            Ok(ws) => ws,
            Err(e) => {
                self.banner = Some(e);
                cx.notify();
                return;
            }
        };
        if let Some(why) = ws.read_only() {
            self.banner = Some(format!("Can't save workspaces: {why}."));
            cx.notify();
            return;
        }
        let default = match &mode {
            NameMode::SaveWorkspace => current
                .as_deref()
                .and_then(|id| ws.get(id))
                .map(|w| w.name.clone())
                .unwrap_or_else(|| {
                    let mut n = ws.workspaces().len() + 1;
                    while ws.by_name(&format!("Workspace {n}")).is_some() {
                        n += 1;
                    }
                    format!("Workspace {n}")
                }),
            NameMode::SaveTemplate => {
                let mut n = ws.templates().len() + 1;
                while ws
                    .templates()
                    .iter()
                    .any(|t| t.name.eq_ignore_ascii_case(&format!("Template {n}")))
                {
                    n += 1;
                }
                format!("Template {n}")
            }
            NameMode::Rename { id, .. } => ws
                .get(id)
                .or_else(|| ws.template(id))
                .map(|w| w.name.clone())
                .unwrap_or_default(),
        };
        if empty {
            self.banner =
                Some("No session tabs to save: open a session or a local terminal first.".into());
            cx.notify();
            return;
        }
        let input = cx.new(|cx| {
            TextInput::new("名称", &default, cx)
                .bare()
                .first_line_paste()
                .max_len(wsf::MAX_NAME * 4)
        });
        input.update(cx, |i, cx| i.select_whole(cx));
        let sub = cx.subscribe(&input, |ws, _, _: &crate::text_input::InputEvent, cx| {
            if let Some(s) = ws.wsp.sheet.as_mut() {
                s.error = None;
                s.replace = None;
                s.on_replace = false;
            }
            cx.notify();
        });
        let ret = window.focused(cx);
        window.focus(&input.focus_handle(cx), cx);
        self.wsp.sheet = Some(NameSheet {
            mode,
            input,
            error: None,
            replace: None,
            on_replace: false,
            buttons: cx.focus_handle(),
            ret,
            _sub: sub,
        });
        cx.notify();
    }

    fn close_name_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(s) = self.wsp.sheet.take() {
            match s.ret {
                Some(f) => window.focus(&f, cx),
                None => self.refocus_active(window, cx),
            }
        }
        cx.notify();
    }

    /// Enter in the field, or the primary button.
    fn commit_name_sheet(&mut self, replace: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sheet) = self.wsp.sheet.as_ref() else {
            return;
        };
        let name = sheet.input.read(cx).text();
        let mode = sheet.mode.clone();
        let pending_replace = sheet.replace.clone();
        let snapshot = self.snapshot(true, cx);
        let ws = match self.saved_workspaces() {
            Ok(ws) => ws,
            Err(e) => {
                self.banner = Some(e);
                return self.close_name_sheet(window, cx);
            }
        };
        let result: Result<String, String> = match &mode {
            NameMode::SaveWorkspace => {
                if let Some((id, _, _)) = pending_replace.filter(|_| replace) {
                    ws.replace(&id, snapshot.tabs.clone(), snapshot.active)
                        .map(|()| id)
                        .map_err(|e| e.to_string())
                } else if let Some(existing) = ws.by_name(name.trim()) {
                    // Second state of the same sheet: "Replace", Cancel first (R1 Q9).
                    let (id, n, tabs) = (
                        existing.id.clone(),
                        existing.name.clone(),
                        existing.tabs.len(),
                    );
                    if let Some(s) = self.wsp.sheet.as_mut() {
                        s.replace = Some((id, n, tabs));
                        s.on_replace = false;
                        let f = s.buttons.clone();
                        window.focus(&f, cx);
                    }
                    cx.notify();
                    return;
                } else {
                    ws.create(&name, snapshot.tabs.clone(), snapshot.active)
                        .map_err(|e| e.to_string())
                }
            }
            NameMode::SaveTemplate => ws
                .add_template(&snapshot, &name)
                .map(|(id, left)| {
                    if left > 0 {
                        format!("{id}\n{left}")
                    } else {
                        id
                    }
                })
                .map_err(|e| e.to_string()),
            NameMode::Rename { id, .. } => ws
                .rename(id, &name)
                .map(|()| id.clone())
                .map_err(|e| e.to_string()),
        };
        match result {
            Ok(id) => {
                let n = snapshot.tabs.len();
                self.info = Some(match &mode {
                    NameMode::SaveWorkspace => {
                        let id = id.clone();
                        self.wsp.current = Some(id);
                        format!(
                            "Saved workspace \u{201c}{}\u{201d} ({n} {}).",
                            name.trim(),
                            if n == 1 { "tab" } else { "tabs" }
                        )
                    }
                    NameMode::SaveTemplate => match id.split_once('\n') {
                        Some((_, left)) => format!(
                            "Saved template \u{201c}{}\u{201d}. Left out: {left} unsaved {} (save it as a session to keep it).",
                            name.trim(),
                            if left == "1" { "host" } else { "hosts" }
                        ),
                        None => format!("Saved template \u{201c}{}\u{201d}.", name.trim()),
                    },
                    NameMode::Rename { .. } => {
                        format!("Renamed to \u{201c}{}\u{201d}.", name.trim())
                    }
                });
                self.close_name_sheet(window, cx);
            }
            Err(e) => {
                if let Some(s) = self.wsp.sheet.as_mut() {
                    s.error = Some(e);
                    s.replace = None;
                    let f = s.input.focus_handle(cx);
                    window.focus(&f, cx);
                }
                cx.notify();
            }
        }
    }

    pub(super) fn name_sheet_box(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let s = self.wsp.sheet.as_ref()?;
        let title = match &s.mode {
            NameMode::SaveWorkspace => "保存工作区",
            NameMode::SaveTemplate => "将标签页保存为模板",
            NameMode::Rename { template: true, .. } => "重命名模板",
            NameMode::Rename { .. } => "重命名工作区",
        };
        let note = match &s.mode {
            NameMode::SaveWorkspace => {
                let w = self.snapshot(true, cx);
                format!(
                    "{} {}, with splits and tab names. Sessions are saved by reference; no passwords or terminal output.",
                    w.tabs.len(),
                    if w.tabs.len() == 1 { "tab" } else { "tabs" }
                )
            }
            NameMode::SaveTemplate => {
                "Saved sessions and local shells only: no folders, no unsaved hosts. Tab names are kept.".into()
            }
            NameMode::Rename { .. } => String::new(),
        };
        let replace = s.replace.clone();
        let on_replace = s.on_replace;
        let mut body = div().flex().flex_col().gap_2().child(
            div()
                .h(px(30.0))
                .px_2()
                .flex()
                .items_center()
                .rounded(px(size::R_MD))
                .border_1()
                .border_color(c(if s.error.is_some() {
                    color::ERROR
                } else {
                    color::ACCENT
                }))
                .bg(c(crate::text_input::field_fill(theme::theme())))
                .on_key_down(cx.listener(|ws, ev: &KeyDownEvent, window, cx| {
                    match ev.keystroke.key.as_str() {
                        "enter" => ws.commit_name_sheet(false, window, cx),
                        "escape" => ws.close_name_sheet(window, cx),
                        _ => return,
                    }
                    cx.stop_propagation();
                }))
                .child(s.input.clone()),
        );
        if let Some(e) = &s.error {
            body = body.child(div().text_color(c(color::ERROR)).child(e.clone()));
        }
        if !note.is_empty() {
            body = body.child(
                div()
                    .text_size(px(size::UI_SECONDARY))
                    .text_color(c(color::TEXT_SECONDARY))
                    .child(note),
            );
        }
        let buttons = match &replace {
            Some((_, name, tabs)) => {
                let now = self.snapshot(true, cx).tabs.len();
                body = body.child(div().text_color(c(color::TEXT)).child(format!(
                    "\u{201c}{name}\u{201d} exists: replace its {tabs} {} with these {now}?",
                    if *tabs == 1 { "tab" } else { "tabs" }
                )));
                div()
                    .track_focus(&s.buttons)
                    .on_key_down(cx.listener(|ws, ev: &KeyDownEvent, window, cx| {
                        match ev.keystroke.key.as_str() {
                            "tab" | "left" | "right" => {
                                if let Some(s) = ws.wsp.sheet.as_mut() {
                                    s.on_replace = !s.on_replace;
                                }
                                cx.notify();
                            }
                            "enter" | "space" => {
                                let yes = ws.wsp.sheet.as_ref().is_some_and(|s| s.on_replace);
                                if yes {
                                    ws.commit_name_sheet(true, window, cx);
                                } else {
                                    ws.close_name_sheet(window, cx);
                                }
                            }
                            "escape" => ws.close_name_sheet(window, cx),
                            _ => return,
                        }
                        cx.stop_propagation();
                    }))
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Self::button_kind("ws-cancel", "", "取消", ButtonKind::Secondary)
                            .when(!on_replace, |d| d.shadow(theme::focus_ring()))
                            .on_click(
                                cx.listener(|ws, _, window, cx| ws.close_name_sheet(window, cx)),
                            ),
                    )
                    .child(
                        Self::button_kind(
                            "ws-replace",
                            "",
                            format!("Replace \u{201c}{name}\u{201d}"),
                            ButtonKind::Danger,
                        )
                        .when(on_replace, |d| d.shadow(theme::focus_ring()))
                        .on_click(
                            cx.listener(|ws, _, window, cx| ws.commit_name_sheet(true, window, cx)),
                        ),
                    )
            }
            None => div()
                .flex()
                .justify_end()
                .gap_2()
                .child(
                    Self::button_kind("ws-cancel", "", "取消", ButtonKind::Secondary)
                        .on_click(cx.listener(|ws, _, window, cx| ws.close_name_sheet(window, cx))),
                )
                .child(
                    Self::button_kind(
                        "ws-save",
                        "",
                        if matches!(s.mode, NameMode::Rename { .. }) {
                            "重命名"
                        } else {
                            "保存"
                        },
                        ButtonKind::Primary,
                    )
                    .on_click(
                        cx.listener(|ws, _, window, cx| ws.commit_name_sheet(false, window, cx)),
                    ),
                ),
        };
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
                                .child(title),
                        )
                        .child(body)
                        .child(buttons)
                        .child(
                            div()
                                .text_size(px(size::CAPTION))
                                .text_color(c(color::TEXT_TERTIARY))
                                .child(if replace.is_some() {
                                    "tab to Replace, then \u{21a9} \u{b7} esc cancels"
                                } else {
                                    "\u{21a9} saves \u{b7} esc cancels"
                                }),
                        ),
                ),
        )
    }

    // ---------------------------------------------------------------- restore bar

    /// One bar per restore or bulk open (R1 Q3): what isn't connected, what can connect in bulk, what stays manual.
    pub(super) fn restore_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        // A paused queue always shows its Resume / Cancel the rest, even after the bar was closed (RC2 S12.07).
        if !self.wsp.bar && self.wsp.queue.paused().is_none() {
            return None;
        }
        let s = self.cold_summary(cx);
        if !cold::bar_shown(self.wsp.bar, self.wsp.queue.paused().is_some(), s.cold) {
            return None;
        }
        let paused = self.wsp.queue.paused().map(str::to_string);
        let waiting = self.wsp.queue.waiting();
        let text = match &paused {
            Some(p) => p.clone(),
            None if waiting > 0 => format!(
                "Connecting {} at a time \u{b7} {waiting} waiting",
                cold::MAX_CONCURRENT
            ),
            None => cold::bar_text(s.cold, &s.excluded),
        };
        let eligible = s.eligible.len();
        let mut bar = div()
            .h(px(30.0))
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
            .child(icon("plug", 14.0, color::TEXT_SECONDARY))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(text),
            );
        if paused.is_some() {
            bar = bar
                .child(
                    Self::button_kind("cold-resume", "", "继续", ButtonKind::Secondary)
                        .h(px(22.0))
                        .on_click(cx.listener(|ws, _, window, cx| {
                            ws.wsp.queue.resume();
                            ws.queue_run(window, cx);
                            cx.notify();
                        })),
                )
                .child(
                    Self::button_kind("cold-cancel", "", "取消其余连接", ButtonKind::Ghost)
                        .h(px(22.0))
                        .on_click(cx.listener(|ws, _, _, cx| {
                            ws.wsp.queue.cancel();
                            cx.notify();
                        })),
                );
        } else if waiting > 0 {
            bar = bar.child(
                Self::button_kind("cold-cancel", "", "取消其余连接", ButtonKind::Ghost)
                    .h(px(22.0))
                    .on_click(cx.listener(|ws, _, _, cx| {
                        ws.wsp.queue.cancel();
                        cx.notify();
                    })),
            );
        } else if eligible > 0 {
            bar = bar.child(
                Self::button_kind(
                    "cold-connect-all",
                    "",
                    format!("Connect {eligible} eligible"),
                    ButtonKind::Secondary,
                )
                .h(px(22.0))
                .on_click(cx.listener(|ws, _, window, cx| ws.connect_all_eligible(window, cx))),
            );
        }
        Some(
            bar.child(
                focusable(div().id("cold-bar-close"))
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
                        ws.wsp.bar = false;
                        ws.refocus_active(window, cx);
                        cx.notify();
                    }))
                    .child(icon("close", 12.0, color::TEXT_TERTIARY)),
            ),
        )
    }

    // ---------------------------------------------------------------- cold card

    /// Tab or Shift+Tab on cold tab `key`'s card: focus moves between the card and its Connect button and never
    /// leaves the card (RC2 S7.06). Enter then presses Connect only where Connect has the focus ring.
    fn cold_card_tab(&mut self, key: u64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Tab::Cold(t)) = self.tab_index(key).and_then(|i| self.tabs.get(i)) {
            let at = if t.connect_focus.is_focused(window) {
                cold::CardFocus::Connect
            } else {
                cold::CardFocus::Body
            };
            let target = match cold::card_tab(at) {
                cold::CardFocus::Connect => t.connect_focus.clone(),
                cold::CardFocus::Body => t.body_focus.clone(),
            };
            window.focus(&target, cx);
            // Keyboard navigation: the focus ring shows (R3 C5).
            self.tab_nav = true;
            cx.notify();
        }
    }

    /// The content of a cold tab: what it will connect to, pane by pane, and its Connect button. Keys are dropped
    /// here, never kept for the session (R1 M8).
    pub(super) fn cold_card(
        &self,
        t: &ColdTab,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let key = t.uid;
        let prod = t.prod;
        let excl = self.cold_exclusion(t);
        let missing = excl == Some(Exclusion::Missing);
        let queued = self.wsp.queue.position(key);
        let connect_on = t.connect_focus.is_focused(window);
        let mut panes = div().flex().flex_col().gap_2();
        for (j, p) in t.saved.panes.iter().enumerate() {
            let entry = p.session.as_deref().and_then(|id| self.saved_entry(id));
            let (what, how) = match (p.kind, entry) {
                (PaneKind::Session, Some(e)) => (e.name.clone(), e.label()),
                (PaneKind::Session, None) => (self.saved_pane_title(p), "missing".to_string()),
                (PaneKind::Local, _) => (
                    "本地终端".to_string(),
                    p.cwd.clone().unwrap_or_else(shell_name),
                ),
                (PaneKind::Ssh, _) => (
                    p.address.clone().unwrap_or_else(|| "未保存的主机".into()),
                    "unsaved host: never connects in bulk".into(),
                ),
            };
            let cmd = entry
                .and_then(|e| e.ssh.remote_command.clone())
                .filter(|c| !c.trim().is_empty());
            let env = match entry {
                Some(e) => e.environment.clone(),
                None => p.environment.clone(),
            };
            let was_prod = entry.is_some_and(|e| !e.is_prod())
                && myxterm_sessions::is_prod_tag(p.environment.as_deref());
            let error = t.errors.get(j).cloned().flatten();
            let removable = p.kind == PaneKind::Session && entry.is_none() && self.store.is_some();
            let mut row = div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .p_2()
                .rounded(px(size::R_MD))
                .bg(c(color::RAISED))
                .border_1()
                .border_color(c(if self.pane_prod(p) {
                    color::PROD
                } else {
                    color::BORDER
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .when_some(env.clone(), |d, e| d.child(env_plate(&e, true)))
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(c(color::TEXT))
                                .child(what),
                        )
                        .child(mono_fact(how)),
                );
            if let Some(cmd) = cmd {
                row = row.child(
                    div()
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::TEXT_SECONDARY))
                        .child(format!("Runs on connect: {cmd}")),
                );
            }
            if was_prod {
                row = row.child(
                    div()
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::TEXT_SECONDARY))
                        .child("Was PROD when saved: treated as PROD here."),
                );
            }
            if let Some(e) = error {
                row = row.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::TEXT))
                        .child(icon("warning", 14.0, color::WARN))
                        .child(div().flex_1().child(e))
                        .when(removable, |d| {
                            d.child(
                                Self::button_kind(
                                    ("cold-remove", j),
                                    "",
                                    "从标签页中移除",
                                    ButtonKind::Ghost,
                                )
                                .h(px(22.0))
                                .on_click(cx.listener(
                                    move |ws, _, window, cx| {
                                        ws.remove_cold_pane(key, j, window, cx)
                                    },
                                )),
                            )
                        }),
                );
            } else if missing && p.kind == PaneKind::Session && entry.is_none() {
                row = row.child(
                    div()
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::TEXT_SECONDARY))
                        .child(if self.store.is_none() {
                            "Saved sessions are unavailable right now.".to_string()
                        } else {
                            "This session no longer exists in your saved sessions.".to_string()
                        })
                        .when(removable, |d| {
                            d.child(
                                Self::button_kind(
                                    ("cold-remove", j),
                                    "",
                                    "从标签页中移除",
                                    ButtonKind::Ghost,
                                )
                                .h(px(22.0))
                                .on_click(cx.listener(
                                    move |ws, _, window, cx| {
                                        ws.remove_cold_pane(key, j, window, cx)
                                    },
                                )),
                            )
                        }),
                );
            }
            panes = panes.child(row);
        }
        let status = match queued {
            Some((n, of)) => cold::queued_text(n, of),
            None if missing => "Can't connect as saved: see below.".into(),
            None if prod => {
                "PROD: Tab to Connect, then \u{21a9}. Nothing connects by itself.".into()
            }
            None if excl == Some(Exclusion::SystemClient) => {
                "Opens in another app, so it never opens by itself. \u{21a9} opens it.".into()
            }
            None => "Not connected. \u{21a9} connects.".into(),
        };
        let connect = Self::button_kind("cold-connect", "plug", "连接", ButtonKind::Primary)
            .track_focus(&t.connect_focus)
            .when(connect_on, |d| d.shadow(theme::focus_ring()))
            .when(missing, |d| d.opacity(0.5))
            .on_click(cx.listener(move |ws, _, window, cx| {
                if let Some(i) = ws.tab_index(key) {
                    ws.connect_cold(i, Why::Asked, window, cx);
                }
            }))
            .on_key_down(cx.listener(move |ws, ev: &KeyDownEvent, window, cx| {
                if matches!(ev.keystroke.key.as_str(), "enter" | "space")
                    && !ev.keystroke.modifiers.modified()
                {
                    if let Some(i) = ws.tab_index(key) {
                        ws.connect_cold(i, Why::Asked, window, cx);
                    }
                    cx.stop_propagation();
                }
            }));
        let body_focus = t.body_focus.clone();
        div()
            .size_full()
            .flex()
            .justify_center()
            .items_start()
            .bg(c(color::APP))
            .pt(px(48.0))
            .child(
                div()
                    .id(("cold-card", key as usize))
                    .track_focus(&body_focus)
                    .key_context("ColdTab")
                    // R1 M8: there is no terminal behind a cold tab, so typed keys reach nothing and nothing is kept
                    // for later. Tab / Shift+Tab move between the card and Connect; every other key goes on to app
                    // shortcuts. Tab is the workspace's FocusNextControl binding, which runs before key handlers and
                    // used to move focus out of the card to "New session" (RC2 S7.06: "Tab to Connect", then Enter
                    // opened the session editor), so the card takes those actions itself.
                    .on_action(cx.listener(move |ws, _: &FocusNextControl, window, cx| {
                        ws.cold_card_tab(key, window, cx)
                    }))
                    .on_action(cx.listener(move |ws, _: &FocusPrevControl, window, cx| {
                        ws.cold_card_tab(key, window, cx)
                    }))
                    .w(px(560.0))
                    .max_w(gpui::relative(0.92))
                    .p_4()
                    .rounded(px(size::R_XL))
                    .bg(c(color::SURFACE))
                    .border_1()
                    .border_color(c(if prod { color::PROD } else { color::BORDER }))
                    .focus_visible(|s| s.shadow(theme::focus_ring()))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(prod, |d| d.child(env_plate("prod", true)))
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(color::TEXT))
                                    .child(
                                        self.tab_names
                                            .get(&key)
                                            .cloned()
                                            .unwrap_or_else(|| self.cold_title(t)),
                                    ),
                            )
                            .when(t.saved.panes.len() > 1, |d| {
                                d.child(count_chip(t.saved.panes.len()))
                            }),
                    )
                    .child(panes)
                    .child(
                        div().flex().items_center().gap_3().child(connect).child(
                            div()
                                .text_size(px(size::UI_SECONDARY))
                                .text_color(c(color::TEXT_SECONDARY))
                                .child(status),
                        ),
                    ),
            )
            .into_any_element()
    }

    // ---------------------------------------------------------------- the Workspaces page

    /// Rows of the page: (template, id).
    fn ws_page_rows(&self) -> Vec<(bool, String)> {
        let Some(w) = self.wsp.saved.as_ref() else {
            return Vec::new();
        };
        w.workspaces()
            .iter()
            .map(|x| (false, x.id.clone()))
            .chain(w.templates().iter().map(|x| (true, x.id.clone())))
            .collect()
    }

    /// A name sheet or a confirmation is up: the page's keys and clicks leave the keyboard alone (RC1 S12.06).
    fn page_blocked(&self) -> bool {
        self.wsp.sheet.is_some() || self.tree.confirm.is_some()
    }

    fn page_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.ws_page_rows();
        if rows.is_empty() || self.page_blocked() {
            return;
        }
        let k = &ev.keystroke;
        if k.modifiers.modified() {
            return;
        }
        let cur = self.wsp.page_cursor.min(rows.len() - 1);
        match k.key.as_str() {
            "down" => self.wsp.page_cursor = (cur + 1).min(rows.len() - 1),
            "up" => self.wsp.page_cursor = cur.saturating_sub(1),
            "home" => self.wsp.page_cursor = 0,
            "end" => self.wsp.page_cursor = rows.len() - 1,
            "enter" => {
                let (template, id) = rows[cur].clone();
                if template {
                    self.open_template(&id, window, cx);
                } else {
                    self.open_saved_workspace(&id, window, cx);
                }
            }
            "f2" => {
                let (template, id) = rows[cur].clone();
                self.open_name_sheet(NameMode::Rename { id, template }, window, cx);
            }
            "delete" | "backspace" => {
                let (_, id) = rows[cur].clone();
                self.ask_delete_workspace(&id, window, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn ask_delete_workspace(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(w) = self.wsp.saved.as_ref() else {
            return;
        };
        let (x, template) = match (w.get(id), w.template(id)) {
            (Some(x), _) => (x.clone(), false),
            (None, Some(x)) => (x.clone(), true),
            _ => return,
        };
        let what = if template { "template" } else { "workspace" };
        self.ask(
            sidebar_tree::Confirm {
                title: format!("Delete {what} \u{201c}{}\u{201d}?", x.name),
                lines: vec![
                    format!(
                        "It lists {} {}. Open tabs stay open; no session is deleted.",
                        x.tabs.len(),
                        if x.tabs.len() == 1 { "tab" } else { "tabs" }
                    ),
                    "此操作无法撤销。".into(),
                ],
                prod: 0,
                button: "删除".into(),
                action: sidebar_tree::ConfirmAction::DeleteWorkspace(x.id.clone()),
                on_confirm: false,
            },
            window,
            cx,
        );
    }

    pub(super) fn delete_workspace(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self
            .saved_workspaces()
            .and_then(|w| w.delete(id).map_err(|e| e.to_string()))
        {
            Ok(true) => {
                if self.wsp.current.as_deref() == Some(id) {
                    self.wsp.current = None;
                }
                self.info = Some("已删除。".into());
            }
            Ok(false) => {}
            Err(e) => self.banner = Some(format!("Couldn't delete: {e}")),
        }
        if matches!(self.tabs.get(self.active), Some(Tab::Workspaces)) {
            window.focus(&self.wsp.page_focus, cx);
        }
        cx.notify();
    }

    fn duplicate_workspace(&mut self, id: &str, cx: &mut Context<Self>) {
        match self
            .saved_workspaces()
            .and_then(|w| w.duplicate(id).map_err(|e| e.to_string()))
        {
            Ok(_) => self.info = Some("已复制。".into()),
            Err(e) => self.banner = Some(format!("无法复制：{e}")),
        }
        cx.notify();
    }

    fn template_from_workspace(&mut self, id: &str, cx: &mut Context<Self>) {
        let res = self.saved_workspaces().and_then(|w| {
            let name = w.get(id).map(|x| x.name.clone()).unwrap_or_default();
            let mut n = name.clone();
            let mut k = 2;
            while w
                .templates()
                .iter()
                .any(|t| t.name.eq_ignore_ascii_case(&n))
            {
                n = format!("{name} {k}");
                k += 1;
            }
            w.save_template(id, &n)
                .map(|(_, left)| (n, left))
                .map_err(|e| e.to_string())
        });
        match res {
            Ok((n, 0)) => self.info = Some(format!("Saved template \u{201c}{n}\u{201d}.")),
            Ok((n, left)) => {
                self.info = Some(format!(
                    "Saved template \u{201c}{n}\u{201d}. Left out: {left} unsaved {}.",
                    if left == 1 { "host" } else { "hosts" }
                ))
            }
            Err(e) => self.banner = Some(format!("Couldn't save the template: {e}")),
        }
        cx.notify();
    }

    pub(super) fn workspaces_page(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let page_focused = self.wsp.page_focus.is_focused(window);
        let rows = self.ws_page_rows();
        let cursor = self.wsp.page_cursor.min(rows.len().saturating_sub(1));
        let mut list = div().flex().flex_col().gap_1();
        let read_only = self
            .wsp
            .saved
            .as_ref()
            .and_then(|w| w.read_only().map(str::to_string));
        let saved = self.wsp.saved.as_ref();
        let mut last_template = None;
        for (n, (template, id)) in rows.iter().enumerate() {
            let Some(x) = saved.and_then(|w| if *template { w.template(id) } else { w.get(id) })
            else {
                continue;
            };
            if last_template != Some(*template) {
                last_template = Some(*template);
                list = list.child(
                    div()
                        .pt_3()
                        .pb_1()
                        .text_size(px(size::UI_SECONDARY))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(c(color::TEXT_TERTIARY))
                        .child(if *template { "模板" } else { "工作区" }),
                );
            }
            let prod = self.workspace_prod(x);
            let missing = x
                .session_ids()
                .iter()
                .filter(|id| self.saved_entry(id).is_none())
                .count();
            let mut facts = vec![format!(
                "{} {}",
                x.tabs.len(),
                if x.tabs.len() == 1 { "tab" } else { "tabs" }
            )];
            if missing > 0 {
                facts.push(format!("{missing} missing"));
            }
            if self.wsp.current.as_deref() == Some(id.as_str()) {
                facts.push("opened last".into());
            }
            let on = page_focused && n == cursor;
            let (id1, id2, id3, id4, id5) =
                (id.clone(), id.clone(), id.clone(), id.clone(), id.clone());
            let t = *template;
            let mut actions = div().flex().items_center().gap_1().child(
                Self::button_kind(
                    ("wsp-open", n),
                    "",
                    if t { "新建工作区" } else { "打开" },
                    ButtonKind::Secondary,
                )
                .h(px(24.0))
                .on_click(cx.listener(move |ws, _, window, cx| {
                    if t {
                        ws.open_template(&id1, window, cx)
                    } else {
                        ws.open_saved_workspace(&id1, window, cx)
                    }
                })),
            );
            if read_only.is_none() {
                if !t {
                    actions = actions
                        .child(
                            Self::button_kind(("wsp-dup", n), "", "复制会话", ButtonKind::Ghost)
                                .h(px(24.0))
                                .on_click(cx.listener(move |ws, _, _, cx| {
                                    ws.duplicate_workspace(&id2, cx)
                                })),
                        )
                        .child(
                            Self::button_kind(("wsp-tpl", n), "", "另存为模板", ButtonKind::Ghost)
                                .h(px(24.0))
                                .on_click(cx.listener(move |ws, _, _, cx| {
                                    ws.template_from_workspace(&id3, cx)
                                })),
                        );
                }
                actions = actions
                    .child(
                        Self::button_kind(("wsp-rename", n), "", "重命名", ButtonKind::Ghost)
                            .h(px(24.0))
                            .on_click(cx.listener(move |ws, _, window, cx| {
                                ws.open_name_sheet(
                                    NameMode::Rename {
                                        id: id4.clone(),
                                        template: t,
                                    },
                                    window,
                                    cx,
                                )
                            })),
                    )
                    .child(
                        Self::button_kind(("wsp-delete", n), "", "删除…", ButtonKind::Ghost)
                            .h(px(24.0))
                            .on_click(cx.listener(move |ws, _, window, cx| {
                                ws.ask_delete_workspace(&id5, window, cx)
                            })),
                    );
            }
            list = list.child(
                div()
                    .id(("wsp-row", n))
                    .px_3()
                    .py_2()
                    .flex()
                    .items_center()
                    .gap_3()
                    .rounded(px(size::R_MD))
                    .bg(c(if on { color::SELECTED } else { color::RAISED }))
                    .border_1()
                    .border_color(c(if on { color::ACCENT } else { color::BORDER }))
                    .on_click(cx.listener(move |ws, _, window, cx| {
                        ws.wsp.page_cursor = n;
                        // RC1 S12.06: a click on the row's Rename or Delete… also lands here, after that button opened
                        // its sheet. Taking the keyboard back to the page then sent Backspace in the name field to
                        // the page, which opened Delete. The sheet keeps the keyboard.
                        if !ws.page_blocked() {
                            window.focus(&ws.wsp.page_focus, cx);
                        }
                        cx.notify();
                    }))
                    .child(icon("grid", 16.0, color::TEXT_SECONDARY))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(c(color::TEXT))
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .child(x.name.clone()),
                                    )
                                    .when(prod > 0, |d| {
                                        d.child(plate(format!("PROD {prod}"), color::PROD, false))
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(size::UI_SECONDARY))
                                    .text_color(c(color::TEXT_SECONDARY))
                                    .child(facts.join(" \u{b7} ")),
                            ),
                    )
                    .child(actions),
            );
        }
        let empty = rows.is_empty();
        div()
            .id("workspaces-page")
            .size_full()
            .overflow_y_scroll()
            .bg(c(color::APP))
            .track_focus(&self.wsp.page_focus)
            .on_key_down(cx.listener(|ws, ev: &KeyDownEvent, window, cx| ws.page_key(ev, window, cx)))
            .child(
                div()
                    .max_w(px(820.0))
                    .mx_auto()
                    .p_6()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(18.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(color::TEXT))
                                    .child("工作区"),
                            )
                            .when(read_only.is_none(), |d| {
                                d.child(
                                    Self::button_kind(
                                        "wsp-save-current",
                                        "download",
                                        "保存打开的标签页…",
                                        ButtonKind::Primary,
                                    )
                                    .on_click(cx.listener(|ws, _, window, cx| {
                                        ws.open_name_sheet(NameMode::SaveWorkspace, window, cx)
                                    })),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(size::UI_SECONDARY))
                            .text_color(c(color::TEXT_SECONDARY))
                            .child(
                                "Open adds a workspace's tabs after yours, not connected: each waits for Connect. \
                                 \u{2191}\u{2193} choose \u{b7} \u{21a9} open \u{b7} F2 rename \u{b7} Delete deletes.",
                            ),
                    )
                    .when_some(read_only, |d, why| {
                        d.child(div().text_color(c(color::TEXT)).child(format!("{why}.")))
                    })
                    .when_some(self.wsp.load_error.clone(), |d, e| {
                        d.child(div().text_color(c(color::TEXT)).child(e))
                    })
                    .when(empty, |d| {
                        d.child(
                            div()
                                .pt_4()
                                .text_color(c(color::TEXT_SECONDARY))
                                .child("尚无已存工作区。打开常用标签页，然后选择“保存打开的标签页”。"),
                        )
                    })
                    .child(list),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    /// The body of `fn <name>` in this file (to its first closing brace at method indentation).
    fn body(name: &str) -> &'static str {
        let src = include_str!("workspaces_view.rs");
        let start = src.find(&format!("fn {name}(")).expect(name);
        &src[start..start + src[start..].find("\n    }\n").unwrap()]
    }

    /// RC1 S12.06: whether a cold tab's saved session still exists is asked of the saved sessions only, never of the
    /// identities kept for open tabs of deleted sessions; else a deleted session's tab showed its endpoint and a
    /// working Connect instead of "This session no longer exists…" and Remove from tab.
    #[test]
    fn a_deleted_session_is_missing_on_cold_tabs() {
        let lookup = body("saved_entry");
        assert!(lookup.contains("s.get(id)") && !lookup.contains("detached"));
        for f in ["pane_facts", "plan_pane", "cold_card", "cold_hosts"] {
            let b = body(f);
            assert!(b.contains("self.saved_entry(id)"), "{f}");
        }
        assert!(!body("pane_facts").contains("entry_by_id"));
        assert!(!body("plan_pane").contains("entry_by_id"));
    }

    /// RC1 S5.04: both ways a tab closes (the close guard's `close_now` and a last pane ending in `close`) remember it
    /// for Reopen closed tab before it is removed, and the strip menu gets the count.
    #[test]
    fn closing_a_tab_remembers_it_for_reopen() {
        let ws = include_str!("workspace.rs");
        for f in ["fn close_now(", "fn close("] {
            let at = ws.find(f).expect(f);
            let b = &ws[at..at + ws[at..].find("\n    }\n").unwrap()];
            let remember = b.find("self.remember_closed_tab(i, cx);").expect(f);
            assert!(remember < b.find("self.tabs.remove(i)").expect(f), "{f}");
        }
        let view = include_str!("tab_menu_view.rs");
        assert!(view.contains("tab_menu::strip_rows(self.closed_tabs())"));
        assert!(view.contains("self.reopen_closed_tab(window, cx);"));
    }

    /// RC1 S12.06: Rename / Delete… on a workspace row open a sheet; the row's own click handler (which runs for the
    /// same click) must not take the keyboard back to the page, and the page's keys do nothing while a sheet is up.
    /// Fails while Backspace in the Rename field opened Delete workspace.
    #[test]
    fn a_workspace_sheet_keeps_the_keyboard() {
        assert!(
            body("page_blocked")
                .contains("self.wsp.sheet.is_some() || self.tree.confirm.is_some()")
        );
        assert!(body("page_key").contains("|| self.page_blocked()"));
        let page = body("workspaces_page");
        let row = &page[page.find(".id((\"wsp-row\", n))").expect("row")..];
        let click = &row[row.find(".on_click(").expect("row click")..];
        let click = &click[..click.find("cx.notify();").expect("end of the click")];
        assert!(click.contains("if !ws.page_blocked() {\n"), "{click}");
    }
}

/// Open all with the real workspace, in a throw-away profile (the child process pattern of `hosts_ui_tests`): saved
/// sessions to 127.0.0.1 port 1, so every connection is refused at once and no password is involved.
#[cfg(test)]
mod open_all_ui_tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use std::time::{Duration, Instant};

    const PROFILE: &str = "MYXTERM_TEST_PROFILE";

    /// Runs test `name` of this binary in a child process whose home and config folders are a fresh temporary
    /// directory, so the workspace reads nothing of the user's own profile and writes nothing into it.
    fn in_profile(name: &str) {
        let leaf = name.rsplit("::").next().unwrap_or(name);
        let dir =
            std::env::temp_dir().join(format!("myxterm-open-all-{}-{leaf}", std::process::id()));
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

    /// Four lab sessions and one PROD session in folder "Lab", all to 127.0.0.1 port 1 (refused), built-in engine.
    fn profile() {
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
        for name in ["lab-1", "lab-2", "lab-3", "lab-4", "lab-prod"] {
            let mut e = Entry {
                name: name.into(),
                host: "127.0.0.1".into(),
                port: Some(1),
                user: Some("qa".into()),
                folder: vec!["Lab".into()],
                kind: Kind::Ssh,
                environment: (name == "lab-prod").then(|| "PROD".into()),
                ..Entry::default()
            };
            e.ssh.engine = myxterm_sessions::Engine::Builtin;
            store.add(e).expect("add");
        }
    }

    fn id_of(ws: &Workspace, name: &str) -> String {
        ws.store
            .as_ref()
            .and_then(|s| s.entries().iter().find(|e| e.name == name))
            .map(|e| e.id.clone())
            .expect("saved session")
    }

    /// Each tab's state: (session name, Some(attempts, ended) for a terminal tab, None while it waits for Connect).
    fn tabs(
        ws: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Vec<(String, Option<(u32, bool)>)> {
        ws.read_with(cx, |ws, cx| {
            let name = |id: Option<&str>| {
                id.and_then(|id| ws.entry_by_id(id))
                    .map(|e| e.name.clone())
                    .unwrap_or_default()
            };
            ws.tabs
                .iter()
                .filter_map(|t| match t {
                    Tab::Terminal(tt) => {
                        let p = &tt.panes[0];
                        let v = p.view.read(cx);
                        Some((
                            name(p.session.as_deref()),
                            Some((v.link().attempts(), v.link().is_down())),
                        ))
                    }
                    Tab::Cold(c) => Some((name(c.saved.panes[0].session.as_deref()), None)),
                    _ => None,
                })
                .collect()
        })
    }

    /// Real connections on real threads: wait for `done`, at most 20 s (a refused connect takes about 2 s on Windows).
    fn wait(
        ws: &Entity<Workspace>,
        cx: &mut VisualTestContext,
        what: &str,
        done: impl Fn(&[(String, Option<(u32, bool)>)]) -> bool,
    ) {
        let start = Instant::now();
        loop {
            cx.run_until_parked();
            let t = tabs(ws, cx);
            if done(&t) {
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "{what}: {t:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn all_ended(t: &[(String, Option<(u32, bool)>)]) -> bool {
        t.iter().all(|(_, s)| matches!(s, Some((_, true))))
    }

    /// REG-140 (BUG-085), B15 as QA ran it: lab-1 is open and failed (connection refused), lab-prod too; Open all on
    /// the folder. Before: "1 was already open", lab-1's tab kept its failed state. Now lab-1 connects again in its
    /// own tab (no second tab), the three new tabs start in the same moment (none waits as "Not connected"), and the
    /// PROD tab is left as it was and said so. A second Open all connects every ended tab again, still in place.
    #[gpui::test]
    #[ignore = "runs in a throw-away profile, started by open_all_reconnects_ended_tabs_in_place"]
    fn open_all_ended(cx: &mut TestAppContext) {
        // Real sockets: the sessions' I/O threads wake the views' tasks from their own threads.
        cx.executor().allow_parking();
        profile();
        let (ws, cx) = cx.add_window_view(Workspace::new);
        cx.simulate_resize(gpui::size(px(1280.0), px(800.0)));
        cx.run_until_parked();
        let names = ["lab-1", "lab-2", "lab-3", "lab-4", "lab-prod"];
        let ids: Vec<String> =
            ws.read_with(cx, |ws, _| names.iter().map(|n| id_of(ws, n)).collect());
        for id in [&ids[0], &ids[4]] {
            ws.update_in(cx, |ws, window, cx| {
                let e = ws.entry_by_id(id).cloned().expect("entry");
                ws.open_entry(&e, false, window, cx);
            });
        }
        wait(&ws, cx, "lab-1 and lab-prod fail", |t| {
            t.len() == 2 && all_ended(t)
        });

        // The line Open all leaves (a toast once drawn).
        let info = ws.update_in(cx, |ws, window, cx| {
            ws.open_many(&ids, window, cx);
            ws.info.clone().unwrap_or_default()
        });
        cx.run_until_parked();
        let t = tabs(&ws, cx);
        assert_eq!(t.len(), 5, "one tab per session, none twice: {t:?}");
        assert!(
            t.iter().all(|(_, s)| s.is_some()),
            "every tab started at once, none waits: {t:?}"
        );
        let lab1 = t.iter().find(|(n, _)| n == "lab-1").expect("lab-1");
        assert_eq!(lab1.1.map(|s| s.0), Some(1), "lab-1 reconnected in place");
        let prod = t.iter().find(|(n, _)| n == "lab-prod").expect("lab-prod");
        assert_eq!(prod.1, Some((0, true)), "PROD is never connected in bulk");
        assert!(
            info.contains("1 ended tab connects again")
                && info.contains("1 ended PROD tab was not reconnected"),
            "{info}"
        );
        wait(&ws, cx, "all refused", all_ended);

        // Again: every ended tab connects in place; still five tabs.
        ws.update_in(cx, |ws, window, cx| ws.open_many(&ids, window, cx));
        cx.run_until_parked();
        let t = tabs(&ws, cx);
        assert_eq!(t.len(), 5, "{t:?}");
        for (n, s) in &t {
            let attempts = s.map(|s| s.0).expect("a terminal tab");
            match n.as_str() {
                "lab-prod" => assert_eq!(attempts, 0),
                "lab-1" => assert_eq!(attempts, 2),
                _ => assert_eq!(attempts, 1, "{n}"),
            }
        }
        wait(&ws, cx, "all refused again", all_ended);
    }

    #[test]
    fn open_all_reconnects_ended_tabs_in_place() {
        in_profile("workspace::workspaces_view::open_all_ui_tests::open_all_ended");
    }
}
