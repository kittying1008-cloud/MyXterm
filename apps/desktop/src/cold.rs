//! Cold tabs (WS-001, UI_SPEC §10) and bulk connect (SESS-102): the pure rules, tested without a window.
//!
//! A cold tab shows a saved tab's identity (titles, environment, split layout) and connects nothing until the user
//! asks for that tab (WORKSPACES_R1). Rules:
//! - Focusing a cold tab never connects a remote session; only local shells start on first activation (R1 N4).
//! - Bulk connect (restore with "connect automatically", "Connect all eligible", Open all / Open selected) takes only
//!   **eligible** tabs: no PROD pane (current entry *or* saved snapshot), no startup command, no unsaved destination,
//!   nothing missing ([`exclusion`]). Everything else waits for its own Connect button.
//! - Bulk connect goes through one [`ConnectQueue`]: at most [`MAX_CONCURRENT`] tabs signing in at once. A started
//!   tab holds its slot until it is signed in ([`pane_hold`]: connecting, waiting for the user and checking an answer
//!   all count), and a tab that fails or ends while signing in pauses the whole queue (an expired password must not
//!   be tried thirty times: account lockout; R1 M3, RC2 S12.07).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Tabs connecting or waiting for sign-in at the same time (OpenSSH `MaxStartups` starts dropping at 10).
pub(crate) const MAX_CONCURRENT: usize = 4;
/// A started tab holds its slot at least this long, so a connection that fails at once is seen as a failure.
pub(crate) const MIN_SLOT: Duration = Duration::from_millis(1500);
/// A free place while tabs still wait (a tab turned out not to start): the queue looks again this much later, once.
/// The queue has no repeating timer: pane events drive it, and [`ConnectQueue::wake`] names the only moments when
/// time alone changes anything (BUG-076; a sign-in card that waits for the user needs no timer at all).
pub(crate) const RETRY: Duration = Duration::from_millis(250);
/// The shortest one-shot the queue ever arms.
pub(crate) const WAKE_FLOOR: Duration = Duration::from_millis(20);
/// Opening more tabs than this at once asks first (SESS-102).
pub(crate) const ASK_ABOVE: usize = 10;

/// Why a cold tab is not connected in bulk (it still connects with its own Connect button, unless `Missing`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Exclusion {
    /// A pane's session no longer exists, or saved sessions are unavailable: the tab can't connect as saved.
    Missing,
    /// A pane is PROD: PROD never connects in bulk.
    Prod,
    /// A pane runs a command on connect (`RemoteCommand`): never run without consent (M07 T7.3, R1 M2).
    StartupCommand,
    /// A pane is an unsaved destination: nothing ever classified it (R1 M9).
    Unsaved,
    /// A remote desktop that opens in another application (the system RDP/VNC client): a background queue never
    /// starts another app in front of the user (UI_SPEC §2: no background event moves keyboard focus).
    SystemClient,
}

impl Exclusion {
    /// How the restore bar names a group of excluded tabs ("2 PROD").
    pub(crate) fn noun(self, n: usize) -> String {
        let s = |one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        match self {
            Exclusion::Missing => s("missing a session", "missing a session"),
            Exclusion::Prod => format!("{n} PROD"),
            Exclusion::StartupCommand => s("with a startup command", "with startup commands"),
            Exclusion::Unsaved => s("unsaved", "unsaved"),
            Exclusion::SystemClient => s("opening in another app", "opening in another app"),
        }
    }
}

/// What one pane contributes to the decision.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PaneFacts {
    pub missing: bool,
    pub prod: bool,
    pub startup_command: bool,
    pub unsaved: bool,
    /// Opening it may start the system RDP/VNC client.
    pub system_client: bool,
}

/// Why a tab with these panes is not eligible for bulk connect (the most important reason first), or `None`.
pub(crate) fn exclusion(panes: &[PaneFacts]) -> Option<Exclusion> {
    if panes.iter().any(|p| p.missing) {
        Some(Exclusion::Missing)
    } else if panes.iter().any(|p| p.prod) {
        Some(Exclusion::Prod)
    } else if panes.iter().any(|p| p.startup_command) {
        Some(Exclusion::StartupCommand)
    } else if panes.iter().any(|p| p.unsaved) {
        Some(Exclusion::Unsaved)
    } else if panes.iter().any(|p| p.system_client) {
        Some(Exclusion::SystemClient)
    } else {
        None
    }
}

/// Whether the keyboard goes to a tab that just connected in place of its cold card: only when that tab is the one
/// on screen, and then only if the user asked for it or the keyboard was already on its card. A conversion the
/// queue made in the background never moves the keyboard (R1 Q9), whatever kind of tab it becomes.
pub(crate) fn keyboard_follows(trigger: Trigger, active: bool, had_focus: bool) -> bool {
    active && (had_focus || trigger != Trigger::Queue)
}

/// Whether the restore bar shows: while cold tabs remain and the user hasn't closed it, and always while the queue is
/// paused, so Resume / Cancel the rest come back even after the bar was closed (RC2/RC3 S12.07).
pub(crate) fn bar_shown(open: bool, paused: bool, cold: usize) -> bool {
    cold > 0 && (open || paused)
}

/// The restore bar's sentence: "22 tabs not connected · 2 PROD, 1 with a startup command stay manual".
pub(crate) fn bar_text(cold: usize, excluded: &[(Exclusion, usize)]) -> String {
    let mut s = format!(
        "{cold} {} not connected",
        if cold == 1 { "tab" } else { "tabs" }
    );
    let parts: Vec<String> = excluded
        .iter()
        .filter(|(_, n)| *n > 0)
        .map(|(e, n)| e.noun(*n))
        .collect();
    if !parts.is_empty() {
        s.push_str(" \u{b7} ");
        s.push_str(&parts.join(", "));
        s.push_str(" stay manual");
    }
    s
}

/// The confirmation sheet's lines for opening `n` sessions at once (SESS-102, R1 S4): per mode, with the PROD count.
pub(crate) fn open_many_lines(
    n: usize,
    prod: usize,
    cold_mode: bool,
    cut_from: Option<usize>,
) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(total) = cut_from {
        lines.push(format!("Only the first {n} of {total} open at once."));
    }
    if cold_mode {
        lines.push(
            "They open as tabs without connecting; press Connect in each, or Connect all.".into(),
        );
    } else {
        lines.push(format!(
            "They connect a few at a time ({MAX_CONCURRENT} at once); a failed sign-in pauses the rest."
        ));
        if prod > 0 {
            lines.push(format!(
                "{prod} {} PROD: {} without connecting; press Connect in each.",
                if prod == 1 { "is" } else { "are" },
                if prod == 1 { "it opens" } else { "they open" }
            ));
        }
    }
    lines
}

/// Where a session that Open all / Open selected asks for already is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AlreadyOpen {
    /// In no tab: Open all adds one.
    No,
    /// In a tab that is connected, connecting or showing a remote desktop: counted, not opened again.
    Live,
    /// Only in a tab that is not connected (restored, reopened, or opened without connecting): tab `key`.
    Cold(u64),
    /// Only in a terminal tab whose panes of it have all ended (connection refused, sign-in cancelled or failed,
    /// disconnected): tab `key`. Open all connects them again there, never in a second tab (BUG-085).
    Ended(u64),
}

/// What Open all does with the sessions asked for (SESS-102).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct OpenMany {
    /// Sessions that get a new tab, in the order asked.
    pub new: Vec<String>,
    /// Tabs that are already there but not connected: they join the same queue as the new ones (BUG-079), each once.
    pub cold: Vec<u64>,
    /// Sessions already open in a live tab.
    pub live: usize,
    /// Sessions whose tab is there but has ended: (tab, session), reconnected in place (BUG-085).
    pub ended: Vec<(u64, String)>,
}

/// Splits Open all's sessions by where they already are. BUG-079 (B14): a not-connected tab of one of the sessions
/// counted as "already open", so Open all left it out of the queue: three tabs signed in and the fourth stayed "Not
/// connected" with nothing to start it. The user asked for every session in the folder, so such a tab connects with
/// the others (eligibility still decides: PROD and the other exclusions stay manual).
pub(crate) fn open_many_split<'a>(
    ids: impl IntoIterator<Item = &'a str>,
    open: impl Fn(&str) -> AlreadyOpen,
) -> OpenMany {
    let mut out = OpenMany::default();
    for id in ids {
        match open(id) {
            AlreadyOpen::No => out.new.push(id.to_string()),
            AlreadyOpen::Live => out.live += 1,
            // A tab with several of the sessions joins once.
            AlreadyOpen::Cold(key) => {
                if !out.cold.contains(&key) {
                    out.cold.push(key);
                }
            }
            AlreadyOpen::Ended(key) => out.ended.push((key, id.to_string())),
        }
    }
    out
}

/// A tab the bulk queue holds back, on its card and the status strip: why it isn't connecting yet (B15: QA read a
/// queued tab's "Not connected" as stuck).
pub(crate) fn queued_text(n: usize, of: usize) -> String {
    format!(
        "Queued: {n} of {of}. Starts when one of the {MAX_CONCURRENT} tabs signing in is done; \u{21a9} connects now."
    )
}

/// What Open all did with tabs of its sessions that had ended (BUG-085).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Retried {
    /// Panes connecting again in place.
    pub started: usize,
    /// Panes whose reconnect couldn't start (the reason is on their reconnect bar).
    pub failed: usize,
    /// PROD panes left as they were.
    pub prod: usize,
}

impl std::ops::AddAssign for Retried {
    fn add_assign(&mut self, o: Retried) {
        self.started += o.started;
        self.failed += o.failed;
        self.prod += o.prod;
    }
}

fn tabs(n: usize) -> &'static str {
    if n == 1 { "tab" } else { "tabs" }
}

/// The line Open all leaves after it ran: sessions already open (live), ended tabs connected again in place (or that
/// couldn't be), ended PROD tabs left as they were, and new PROD tabs opened without connecting. Empty when there is
/// nothing to say.
pub(crate) fn open_many_notes(live: usize, retried: Retried, prod_new: usize) -> String {
    let mut notes = Vec::new();
    if live > 0 {
        notes.push(format!(
            "{live} {} already open",
            if live == 1 { "was" } else { "were" }
        ));
    }
    let Retried {
        started,
        failed,
        prod,
    } = retried;
    if started > 0 {
        notes.push(format!(
            "{started} ended {} again",
            if started == 1 {
                "tab connects"
            } else {
                "tabs connect"
            }
        ));
    }
    if failed > 0 {
        notes.push(format!(
            "{failed} ended {} couldn't reconnect (see the tab)",
            tabs(failed)
        ));
    }
    if prod > 0 {
        notes.push(format!(
            "{prod} ended PROD {} not reconnected: press Reconnect in {}",
            if prod == 1 { "tab was" } else { "tabs were" },
            if prod == 1 { "it" } else { "each" }
        ));
    }
    if prod_new > 0 {
        notes.push(format!(
            "{prod_new} PROD {} without connecting",
            if prod_new == 1 {
                "tab opened"
            } else {
                "tabs opened"
            }
        ));
    }
    if notes.is_empty() {
        String::new()
    } else {
        format!("{}.", notes.join("; "))
    }
}

/// Whether a folder a local shell reported (OSC 7) is on this machine: no host, `localhost`, or this host's name (a
/// remote shell inside a local one reports its own host, R1 M9).
pub(crate) fn cwd_is_local(reported_host: &str, this_host: &str) -> bool {
    let h = reported_host.trim().to_ascii_lowercase();
    let me = this_host.trim().to_ascii_lowercase();
    let short = |s: &str| s.split('.').next().unwrap_or("").to_string();
    h.is_empty() || h == "localhost" || (!me.is_empty() && (h == me || short(&h) == short(&me)))
}

/// What asks a cold tab to connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Trigger {
    /// The tab was shown (activated, Ctrl+Tab, restore): only local shells start (R1 Q2/N4).
    Looked,
    /// The user asked for this tab: its Connect, its menu, or opening that session explicitly. PROD included.
    Asked,
    /// The bulk queue: eligible tabs only, checked at dequeue (R1 M3).
    Queue,
}

/// Whether a cold tab may start now. Looking never starts a remote session; the queue never starts PROD, a startup
/// command, an unsaved host or a missing session.
pub(crate) fn may_start(trigger: Trigger, local_only: bool, exclusion: Option<Exclusion>) -> bool {
    match trigger {
        Trigger::Looked => local_only,
        Trigger::Queue => exclusion.is_none(),
        Trigger::Asked => true,
    }
}

/// Where the keyboard is on a cold tab's card: the card itself, or its Connect button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CardFocus {
    Body,
    Connect,
}

/// Where a cold tab's keyboard starts: Connect (one Enter connects) unless PROD, which starts on the card so that
/// Enter alone does nothing ("PROD: Tab to Connect, then ↩", RC2 S7.06).
pub(crate) fn card_start(prod: bool) -> CardFocus {
    if prod {
        CardFocus::Body
    } else {
        CardFocus::Connect
    }
}

/// Tab and Shift+Tab on a cold card: the card and its Connect button are the only two stops, so focus never leaves
/// the card for another control (RC2 S7.06: Tab used to land on "New session", and Enter opened the editor).
pub(crate) fn card_tab(at: CardFocus) -> CardFocus {
    match at {
        CardFocus::Body => CardFocus::Connect,
        CardFocus::Connect => CardFocus::Body,
    }
}

/// How many of `total` sessions open at once (at most `cap`), and whether to ask first (more than [`ASK_ABOVE`]).
pub(crate) fn open_many_plan(total: usize, cap: usize) -> (usize, bool) {
    let n = total.min(cap);
    (n, n > ASK_ABOVE)
}

/// Why a pane whose saved session can't be found doesn't connect (R1 M10/Q5): "unavailable" is not "deleted".
pub(crate) fn missing_session_text(store_available: bool, name: Option<&str>, id: &str) -> String {
    if !store_available {
        return "已保存的会话当前不可用".into();
    }
    let name = name.filter(|n| !n.is_empty()).unwrap_or(id);
    format!("\u{201c}{name}\u{201d} no longer exists in your saved sessions")
}

/// Which saved tabs become cold tabs (in order; a tab with no pane is skipped) and which of them is shown.
pub(crate) fn restore_order(tabs: &[usize], active: usize) -> (Vec<usize>, usize) {
    let keep: Vec<usize> = tabs
        .iter()
        .enumerate()
        .filter(|(_, panes)| **panes > 0)
        .map(|(i, _)| i)
        .collect();
    let shown = keep.iter().position(|&i| i >= active).unwrap_or(0);
    let shown = shown.min(keep.len().saturating_sub(1));
    (keep, shown)
}

/// How a started tab is doing, as the workspace sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Slot {
    /// Connecting or waiting for the user (sign-in card, host key): keeps its slot.
    Busy,
    /// Up (or gone, or skipped): frees the slot.
    Done,
    /// Ended while signing in: frees the slot and pauses the queue.
    Failed,
}

/// A system-ssh pane that nothing confirms as signed in (it rides another tab's connection, or runs without a
/// control master, or asks in the terminal) holds its place this long after its last sign-in question.
pub(crate) const SETTLE: Duration = Duration::from_secs(10);

/// What a pane's in-pane sign-in knows (SSH panes; read from the sign-in cards).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AuthFacts {
    /// A card waits for the user (password, host key, passphrase).
    pub card: bool,
    /// The sign-in failed (wrong password too often, host key refused).
    pub failed: bool,
    /// Signed in: the built-in engine connected, or OpenSSH confirmed it.
    pub signed_in: bool,
    /// System OpenSSH through MyXterm's askpass: a sign-in is confirmed only when the pane's own control master
    /// comes up, so there may be no confirmation at all.
    pub system: bool,
    /// Since the pane opened or a card was last shown or answered.
    pub quiet: Duration,
}

/// One pane of a tab the queue started, as the workspace reads it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PaneState {
    pub exited: bool,
    /// The user disconnected it (not a failure).
    pub by_user: bool,
    /// Another question waits for the user in the pane (a ZMODEM card).
    pub attention: bool,
    pub auth: Option<AuthFacts>,
    /// An SSH or mosh pane without in-pane sign-in: ssh asks in the terminal and nothing reports the outcome.
    pub unreported_ssh: bool,
    /// Since the pane opened.
    pub age: Duration,
}

/// The slot of [`pane_hold`] alone.
#[cfg(test)]
pub(crate) fn pane_slot(p: &PaneState) -> Slot {
    pane_hold(p).0
}

/// How one started pane holds its tab's place in the queue (RC2 S12.07): until it is signed in, a tab is still
/// connecting and keeps its slot, so no more than [`MAX_CONCURRENT`] tabs reach their servers before signing in.
/// A pane that ends or fails before it was signed in is a failure, which pauses the queue.
///
/// With it, for a busy pane, how long until time alone ends the wait ([`SETTLE`]). `None` for a busy pane means
/// only an event ends it (a card answered, signed in, failed, ended): every such change is a pane event, so the
/// queue keeps no timer for it (BUG-076).
pub(crate) fn pane_hold(p: &PaneState) -> (Slot, Option<Duration>) {
    let signed_in = p.auth.is_some_and(|a| a.signed_in);
    if p.auth.is_some_and(|a| a.failed) {
        return (Slot::Failed, None);
    }
    if p.exited {
        return if p.by_user || signed_in {
            (Slot::Done, None)
        } else {
            (Slot::Failed, None)
        };
    }
    if p.attention || p.auth.is_some_and(|a| a.card) {
        return (Slot::Busy, None);
    }
    if signed_in {
        return (Slot::Done, None);
    }
    let settled = |since: Duration| {
        if since >= SETTLE {
            (Slot::Done, None)
        } else {
            (Slot::Busy, Some(SETTLE - since))
        }
    };
    match p.auth {
        // The built-in engine says when it is signed in or failed.
        Some(a) if !a.system => (Slot::Busy, None),
        Some(a) => settled(a.quiet),
        None if p.unreported_ssh => settled(p.age),
        // Local shells, serial and telnet: nothing to sign in to here ([`MIN_SLOT`] still applies).
        None => (Slot::Done, None),
    }
}

/// A tab's slot from its panes: any failure fails it, any pane still signing in keeps it busy.
#[cfg(test)]
pub(crate) fn tab_slot(panes: impl IntoIterator<Item = Slot>) -> Slot {
    tab_hold(panes.into_iter().map(|s| (s, None))).0
}

/// A tab's slot from its panes (any failure fails it, any pane still signing in keeps it busy), with the time after
/// which a busy tab is worth another look: the latest of its panes' waits, and `None` as soon as one busy pane
/// waits for an event.
pub(crate) fn tab_hold(
    panes: impl IntoIterator<Item = (Slot, Option<Duration>)>,
) -> (Slot, Option<Duration>) {
    let mut busy: Option<Option<Duration>> = None;
    for (s, wait) in panes {
        match s {
            Slot::Failed => return (Slot::Failed, None),
            Slot::Busy => {
                busy = Some(match (busy, wait) {
                    (None, w) => w,
                    (Some(Some(a)), Some(b)) => Some(a.max(b)),
                    _ => None,
                })
            }
            Slot::Done => {}
        }
    }
    match busy {
        Some(wait) => (Slot::Busy, wait),
        None => (Slot::Done, None),
    }
}

/// The bulk-connect queue (tab keys).
#[derive(Debug, Default)]
pub(crate) struct ConnectQueue {
    waiting: VecDeque<u64>,
    slots: Vec<(u64, Instant)>,
    paused: Option<String>,
}

impl ConnectQueue {
    /// Adds tabs at the end (each once).
    pub fn push(&mut self, keys: impl IntoIterator<Item = u64>) {
        for k in keys {
            if !self.waiting.contains(&k) && !self.slots.iter().any(|(s, _)| *s == k) {
                self.waiting.push_back(k);
            }
        }
    }

    /// Whether there is anything to do (pane events reach the queue only while this is true): a started tab is
    /// still signing in, or tabs wait and the queue isn't paused. A paused queue with nothing in flight does
    /// nothing (idle stays at zero); Resume starts it again.
    pub fn is_active(&self) -> bool {
        !self.slots.is_empty() || (!self.waiting.is_empty() && self.paused.is_none())
    }

    /// A place is free and tabs wait for it: the next [`ConnectQueue::step`] starts some.
    pub fn has_room(&self) -> bool {
        self.paused.is_none() && !self.waiting.is_empty() && self.slots.len() < MAX_CONCURRENT
    }

    /// After a [`ConnectQueue::step`]: how long until time alone changes something, for **one** one-shot timer, or
    /// `None` when only a pane event can (BUG-076: the queue used to look four times a second for as long as any
    /// sign-in card waited). Time matters in three cases: a finished tab still inside its [`MIN_SLOT`], a
    /// system-ssh tab that nothing confirms ([`SETTLE`]), and a free place left by a tab that didn't start
    /// ([`RETRY`]). `hold(key)` is the tab's [`tab_hold`].
    pub fn wake(
        &self,
        now: Instant,
        hold: impl Fn(u64) -> (Slot, Option<Duration>),
    ) -> Option<Duration> {
        let slots = self.slots.iter().filter_map(|(k, since)| {
            let min = MIN_SLOT.saturating_sub(now.saturating_duration_since(*since));
            match hold(*k) {
                (Slot::Busy, None) => None,
                (Slot::Busy, Some(settle)) => Some(settle.max(min)),
                // `step` frees these once their minimum time is over.
                (Slot::Done | Slot::Failed, _) => Some(min),
            }
        });
        let retry = self.has_room().then_some(RETRY);
        // Never a busy loop, whatever the clocks say.
        slots.chain(retry).min().map(|d| d.max(WAKE_FLOOR))
    }

    /// Tabs still waiting to start.
    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// Where `key` is in the queue (1-based) and how many wait, if it waits.
    pub fn position(&self, key: u64) -> Option<(usize, usize)> {
        self.waiting
            .iter()
            .position(|k| *k == key)
            .map(|i| (i + 1, self.waiting.len()))
    }

    /// Why the queue is paused, if it is.
    pub fn paused(&self) -> Option<&str> {
        self.paused.as_deref()
    }

    pub fn resume(&mut self) {
        self.paused = None;
    }

    /// Drops every waiting tab (they stay cold); returns how many.
    pub fn cancel(&mut self) -> usize {
        let n = self.waiting.len();
        self.waiting.clear();
        self.paused = None;
        n
    }

    /// Tab `key` connects now: the queue started it, or the user pressed its own Connect. It no longer waits, but a
    /// slot the queue gave it **stays** until its sign-in ends ([`ConnectQueue::step`]: signed in, failed, cancelled)
    /// or its tab closes ([`ConnectQueue::remove`]). RC3 S12.07: the conversion used to call `remove`, which freed
    /// the slot the moment the tab started, so each tick started four more (all twelve reached their servers before
    /// one password was answered) and a failed sign-in was never seen, so nothing paused.
    pub fn connecting(&mut self, key: u64) {
        self.waiting.retain(|k| *k != key);
        self.unpause_if_nothing_waits();
    }

    /// Forgets `key` entirely, its slot included: its tab closed.
    pub fn remove(&mut self, key: u64) {
        self.waiting.retain(|k| *k != key);
        self.slots.retain(|(k, _)| *k != key);
        self.unpause_if_nothing_waits();
    }

    /// A pause holds back the tabs that waited when a sign-in failed. Once none of them waits any more (closed, or
    /// connected by hand), it protects nothing: kept, it held back the next Open all, whose tabs then waited behind
    /// a message about a tab that was gone (BUG-079).
    fn unpause_if_nothing_waits(&mut self) {
        if self.waiting.is_empty() {
            self.paused = None;
        }
    }

    /// Frees the slot of a tab that turned out not to start (ineligible at dequeue, R1 M3).
    pub fn release(&mut self, key: u64) {
        self.slots.retain(|(k, _)| *k != key);
    }

    /// One step: frees finished slots (a failure pauses, naming `failed_name(key)`), then returns the tabs to start
    /// now. Eligibility is the caller's, checked when it starts each one.
    pub fn step(
        &mut self,
        now: Instant,
        state: impl Fn(u64) -> Slot,
        failed_name: impl Fn(u64) -> String,
    ) -> Vec<u64> {
        let mut failed = None;
        self.slots.retain(|(k, since)| {
            let s = state(*k);
            if s == Slot::Failed {
                failed.get_or_insert(*k);
                return false;
            }
            now.duration_since(*since) < MIN_SLOT || s == Slot::Busy
        });
        if let Some(k) = failed
            && !self.waiting.is_empty()
        {
            self.paused = Some(format!(
                "Paused: \u{201c}{}\u{201d} ended while signing in. The other tabs wait so a wrong password isn't tried on each.",
                failed_name(k)
            ));
        }
        if self.paused.is_some() {
            return Vec::new();
        }
        let mut out = Vec::new();
        while self.slots.len() < MAX_CONCURRENT
            && let Some(k) = self.waiting.pop_front()
        {
            self.slots.push((k, now));
            out.push(k);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(prod: bool, cmd: bool, unsaved: bool, missing: bool) -> PaneFacts {
        PaneFacts {
            prod,
            startup_command: cmd,
            unsaved,
            missing,
            system_client: false,
        }
    }

    /// REG-127 (BUG-073): a remote desktop that would open in the system client is never started by the queue
    /// (another app would come to the front by itself), and a queued conversion of any kind of tab moves the keyboard
    /// only if it was already on that tab's card.
    #[test]
    fn the_queue_never_starts_another_app_and_never_moves_the_keyboard() {
        let outside = PaneFacts {
            system_client: true,
            ..PaneFacts::default()
        };
        assert_eq!(exclusion(&[outside]), Some(Exclusion::SystemClient));
        assert!(!may_start(
            Trigger::Queue,
            false,
            Some(Exclusion::SystemClient)
        ));
        // Its own Connect still opens it: the user asked for that tab.
        assert!(may_start(
            Trigger::Asked,
            false,
            Some(Exclusion::SystemClient)
        ));
        // PROD, a startup command and a missing session are the more important reasons.
        let prod_outside = PaneFacts {
            prod: true,
            ..outside
        };
        assert_eq!(exclusion(&[prod_outside]), Some(Exclusion::Prod));
        assert_eq!(
            bar_text(3, &[(Exclusion::Prod, 1), (Exclusion::SystemClient, 2)]),
            "3 tabs not connected \u{b7} 1 PROD, 2 opening in another app stay manual"
        );

        // A background tab: never, whoever started it (activation is the caller's own, explicit step).
        for t in [Trigger::Queue, Trigger::Asked, Trigger::Looked] {
            assert!(!keyboard_follows(t, false, false), "{t:?}");
            assert!(!keyboard_follows(t, false, true), "{t:?}");
        }
        // The tab on screen: the queue leaves the keyboard where it is (sidebar, search box, another pane)...
        assert!(!keyboard_follows(Trigger::Queue, true, false));
        // ...unless it was on this very card, which is going away.
        assert!(keyboard_follows(Trigger::Queue, true, true));
        assert!(keyboard_follows(Trigger::Asked, true, false));
        assert!(keyboard_follows(Trigger::Looked, true, false));
    }

    /// REG-127: the queue's remote-desktop path opens the tab in the cold tab's place and never goes through the
    /// routes that activate a tab or start the system client.
    #[test]
    fn a_queued_remote_desktop_never_activates_or_leaves_the_app() {
        let src = include_str!("workspaces_view.rs");
        let body = |name: &str| -> String {
            src.split(&format!("fn {name}("))
                .nth(1)
                .and_then(|b| b.split("\n    pub(super) fn ").next())
                .and_then(|b| b.split("\n    fn ").next())
                .unwrap_or_else(|| panic!("fn {name}"))
                .to_string()
        };
        let convert = body("connect_cold");
        let queued = convert
            .split("if why == Why::Queue {")
            .nth(1)
            .and_then(|b| b.split("\n            }").next())
            .expect("the queue's remote-desktop branch");
        assert!(queued.contains("return self.queue_desktop("));
        assert!(convert.contains("cold::keyboard_follows("));
        for name in ["queue_desktop", "desktop_into_cold"] {
            let b = body(name);
            for banned in [
                "self.activate(",
                "self.open_entry(",
                "open_entry_ready(",
                "open_remote_desktop(",
                "open_rdp_tab(",
                "open_in_system_client(",
            ] {
                assert!(!b.contains(banned), "{name} calls {banned}");
            }
        }
        let place = body("desktop_into_cold");
        assert!(
            place.contains("cold::may_start("),
            "eligibility is checked again"
        );
        assert!(place.contains("cold::keyboard_follows(cold::Trigger::Queue"));
        assert!(
            place.contains("set_visible(false"),
            "a hidden RDP tab draws nothing"
        );
    }

    #[test]
    fn looking_at_a_cold_tab_never_connects_a_remote_session() {
        // Activation / Ctrl+Tab through 30 cold tabs: nothing remote starts.
        assert!(!may_start(Trigger::Looked, false, None));
        assert!(!may_start(Trigger::Looked, false, Some(Exclusion::Prod)));
        // Local shells start when shown (no network, no credentials).
        assert!(may_start(Trigger::Looked, true, None));
        // The queue never starts PROD, startup commands, unsaved or missing.
        for e in [
            Exclusion::Prod,
            Exclusion::StartupCommand,
            Exclusion::Unsaved,
            Exclusion::Missing,
        ] {
            assert!(!may_start(Trigger::Queue, false, Some(e)), "{e:?}");
        }
        assert!(may_start(Trigger::Queue, false, None));
        // Its own Connect is consent, PROD included.
        assert!(may_start(Trigger::Asked, false, Some(Exclusion::Prod)));
    }

    #[test]
    fn opening_a_folder_asks_above_ten_and_caps_at_the_limit() {
        assert_eq!(open_many_plan(3, 50), (3, false));
        assert_eq!(open_many_plan(10, 50), (10, false));
        assert_eq!(open_many_plan(11, 50), (11, true));
        assert_eq!(open_many_plan(80, 50), (50, true));
    }

    #[test]
    fn a_deleted_session_is_explained_and_unavailable_is_not_deleted() {
        assert_eq!(
            missing_session_text(true, Some("old-router"), "s-1"),
            "\u{201c}old-router\u{201d} no longer exists in your saved sessions"
        );
        assert_eq!(
            missing_session_text(true, None, "s-1"),
            "\u{201c}s-1\u{201d} no longer exists in your saved sessions"
        );
        assert_eq!(
            missing_session_text(false, Some("old-router"), "s-1"),
            "已保存的会话当前不可用"
        );
    }

    #[test]
    fn restore_keeps_tab_order_and_shows_the_saved_active_tab() {
        assert_eq!(restore_order(&[1, 2, 1], 1), (vec![0, 1, 2], 1));
        // An empty tab is skipped; the active index follows the tabs that remain.
        assert_eq!(restore_order(&[1, 0, 3], 2), (vec![0, 2], 1));
        assert_eq!(restore_order(&[1, 1], 9), (vec![0, 1], 0));
        assert_eq!(restore_order(&[], 0), (vec![], 0));
    }

    #[test]
    fn only_folders_on_this_machine_count_as_local() {
        assert!(cwd_is_local("", "mac.local"));
        assert!(cwd_is_local("localhost", "mac.local"));
        assert!(cwd_is_local("MAC", "mac.local"));
        assert!(!cwd_is_local("fw-edge-01", "mac.local"));
    }

    #[test]
    fn prod_startup_commands_unsaved_and_missing_never_connect_in_bulk() {
        assert_eq!(exclusion(&[f(false, false, false, false)]), None);
        assert_eq!(
            exclusion(&[f(false, false, false, false), f(true, false, false, false)]),
            Some(Exclusion::Prod),
            "one PROD pane gates the whole tab"
        );
        assert_eq!(
            exclusion(&[f(false, true, false, false)]),
            Some(Exclusion::StartupCommand)
        );
        assert_eq!(
            exclusion(&[f(false, false, true, false)]),
            Some(Exclusion::Unsaved)
        );
        assert_eq!(
            exclusion(&[f(true, true, true, true)]),
            Some(Exclusion::Missing)
        );
        assert_eq!(exclusion(&[]), None);
    }

    #[test]
    fn the_bar_says_what_stays_manual_and_why() {
        assert_eq!(bar_text(1, &[]), "1 tab not connected");
        assert_eq!(
            bar_text(
                22,
                &[
                    (Exclusion::Prod, 2),
                    (Exclusion::StartupCommand, 1),
                    (Exclusion::Unsaved, 0)
                ]
            ),
            "22 tabs not connected \u{b7} 2 PROD, 1 with a startup command stay manual"
        );
    }

    #[test]
    fn open_many_text_never_says_prod_connects() {
        let live = open_many_lines(12, 2, false, None).join(" ");
        assert!(live.contains("2 are PROD: they open without connecting"));
        assert!(!live.contains("connects right away"));
        let cold = open_many_lines(12, 2, true, Some(80)).join(" ");
        assert!(cold.starts_with("Only the first 12 of 80"));
        assert!(cold.contains("without connecting"));
    }

    #[test]
    fn at_most_four_start_and_busy_tabs_hold_their_slots() {
        let mut q = ConnectQueue::default();
        q.push(1..=10);
        q.push([3]); // already queued: once
        let t0 = Instant::now();
        let first = q.step(t0, |_| Slot::Busy, |_| String::new());
        assert_eq!(first, [1, 2, 3, 4]);
        assert_eq!(q.position(5), Some((1, 6)));
        // Done but inside the minimum slot: nothing new.
        assert!(
            q.step(
                t0 + Duration::from_millis(100),
                |_| Slot::Done,
                |_| String::new()
            )
            .is_empty()
        );
        // Waiting for the user: still held.
        assert!(
            q.step(
                t0 + Duration::from_secs(5),
                |_| Slot::Busy,
                |_| String::new()
            )
            .is_empty()
        );
        // Two came up: two more start.
        let next = q.step(
            t0 + Duration::from_secs(6),
            |k| if k <= 2 { Slot::Done } else { Slot::Busy },
            |_| String::new(),
        );
        assert_eq!(next, [5, 6]);
        assert!(q.is_active());
    }

    #[test]
    fn a_failed_sign_in_pauses_everything_until_resumed() {
        let mut q = ConnectQueue::default();
        q.push(1..=6);
        let t0 = Instant::now();
        assert_eq!(q.step(t0, |_| Slot::Busy, |_| String::new()).len(), 4);
        let none = q.step(
            t0 + Duration::from_millis(200),
            |k| if k == 2 { Slot::Failed } else { Slot::Busy },
            |k| format!("tab {k}"),
        );
        assert!(none.is_empty(), "a failure inside the slot pauses at once");
        assert!(q.paused().unwrap().contains("tab 2"));
        assert!(
            q.step(
                t0 + Duration::from_secs(9),
                |_| Slot::Done,
                |_| String::new()
            )
            .is_empty()
        );
        q.resume();
        assert_eq!(
            q.step(
                t0 + Duration::from_secs(10),
                |_| Slot::Done,
                |_| String::new()
            ),
            [5, 6]
        );
        assert_eq!(q.cancel(), 0);
    }

    fn ssh(system: bool) -> PaneState {
        PaneState {
            auth: Some(AuthFacts {
                system,
                ..AuthFacts::default()
            }),
            age: Duration::from_secs(1),
            ..PaneState::default()
        }
    }

    fn with(mut p: PaneState, f: impl FnOnce(&mut AuthFacts)) -> PaneState {
        if let Some(a) = p.auth.as_mut() {
            f(a);
        }
        p
    }

    /// RC2 S12.07: a started tab keeps its place until it is signed in, not until 1.5 s passed or its first card
    /// was answered. Failing or ending before the sign-in is a failure; ending after it, or by the user, is not.
    #[test]
    fn a_tab_holds_its_slot_until_signed_in() {
        // Built-in engine: connecting, then a card, then the answer is being checked: busy all along.
        let connecting = ssh(false);
        assert_eq!(pane_slot(&connecting), Slot::Busy);
        assert_eq!(
            pane_slot(&with(ssh(false), |a| a.quiet = Duration::from_secs(60))),
            Slot::Busy,
            "the engine says when it is signed in; time alone never frees the slot"
        );
        assert_eq!(pane_slot(&with(ssh(false), |a| a.card = true)), Slot::Busy);
        assert_eq!(
            pane_slot(&with(ssh(false), |a| a.signed_in = true)),
            Slot::Done
        );
        // Wrong password too often, or a refused host key: failed.
        assert_eq!(
            pane_slot(&with(ssh(false), |a| a.failed = true)),
            Slot::Failed
        );
        // Ended before signing in: failed; after signing in, or by the user: done.
        let ended = PaneState {
            exited: true,
            ..ssh(false)
        };
        assert_eq!(pane_slot(&ended), Slot::Failed);
        assert_eq!(pane_slot(&with(ended, |a| a.signed_in = true)), Slot::Done);
        assert_eq!(
            pane_slot(&PaneState {
                by_user: true,
                ..ended
            }),
            Slot::Done
        );
        // System OpenSSH: confirmed by OpenSSH, or settled once no question came for a while.
        assert_eq!(pane_slot(&ssh(true)), Slot::Busy);
        assert_eq!(
            pane_slot(&with(ssh(true), |a| a.signed_in = true)),
            Slot::Done
        );
        assert_eq!(
            pane_slot(&with(ssh(true), |a| a.quiet = SETTLE - Duration::from_millis(1))),
            Slot::Busy
        );
        assert_eq!(
            pane_slot(&with(ssh(true), |a| a.quiet = SETTLE)),
            Slot::Done
        );
        assert_eq!(
            pane_slot(&with(ssh(true), |a| {
                a.quiet = SETTLE * 3;
                a.card = true;
            })),
            Slot::Busy,
            "a card up always holds"
        );
        // ssh asking in the terminal (no in-pane sign-in): held for a while from the start.
        let plain = PaneState {
            unreported_ssh: true,
            age: Duration::from_secs(2),
            ..PaneState::default()
        };
        assert_eq!(pane_slot(&plain), Slot::Busy);
        assert_eq!(
            pane_slot(&PaneState {
                age: SETTLE,
                ..plain
            }),
            Slot::Done
        );
        // A local shell, serial or telnet: nothing to sign in to; a ZMODEM question still holds.
        assert_eq!(pane_slot(&PaneState::default()), Slot::Done);
        assert_eq!(
            pane_slot(&PaneState {
                attention: true,
                ..PaneState::default()
            }),
            Slot::Busy
        );
        assert_eq!(
            pane_slot(&PaneState {
                exited: true,
                ..PaneState::default()
            }),
            Slot::Failed
        );
        // A tab: any failure fails it, any pane signing in keeps it.
        assert_eq!(tab_slot([Slot::Done, Slot::Busy]), Slot::Busy);
        assert_eq!(tab_slot([Slot::Busy, Slot::Failed]), Slot::Failed);
        assert_eq!(tab_slot([Slot::Done, Slot::Done]), Slot::Done);
        assert_eq!(tab_slot([]), Slot::Done);
    }

    /// RC2 S12.07, as the tester ran it: eight tabs queued behind four slots, every server slow to sign in. No fifth
    /// tab starts while the first four are still signing in, however long that takes; the first tab that runs out of
    /// password attempts pauses the rest (with Resume / Cancel the rest on the bar), and only Resume goes on.
    #[test]
    fn open_all_signs_in_four_at_a_time_and_a_failed_sign_in_pauses() {
        let mut q = ConnectQueue::default();
        q.push(1..=8);
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        // Each started tab's one pane, by tab key.
        let mut panes: std::collections::HashMap<u64, PaneState> = Default::default();
        let step =
            |q: &mut ConnectQueue, now, panes: &std::collections::HashMap<u64, PaneState>| {
                q.step(
                    now,
                    |k| panes.get(&k).map_or(Slot::Done, pane_slot),
                    |k| format!("lab-{k:02}"),
                )
            };
        let first = step(&mut q, t0, &panes);
        assert_eq!(first, [1, 2, 3, 4]);
        for k in &first {
            panes.insert(*k, ssh(false));
        }
        // Well past the minimum slot: the four are still connecting or waiting at their password cards.
        for k in 1..=4 {
            panes.insert(k, with(ssh(false), |a| a.card = k % 2 == 0));
        }
        for s in [2, 5, 30] {
            assert!(
                step(&mut q, at(s), &panes).is_empty(),
                "nothing more reaches a server while four sign in ({s} s)"
            );
        }
        assert_eq!(q.waiting(), 4);
        // Tab 2 signed in: exactly one more starts.
        panes.insert(2, with(ssh(false), |a| a.signed_in = true));
        assert_eq!(step(&mut q, at(31), &panes), [5]);
        panes.insert(5, ssh(false));
        // Tab 1 ran out of password attempts: the queue pauses with three still waiting.
        panes.insert(1, with(ssh(false), |a| a.failed = true));
        assert!(step(&mut q, at(40), &panes).is_empty());
        let why = q.paused().expect("paused");
        assert!(
            why.starts_with("Paused: \u{201c}lab-01\u{201d} ended while signing in"),
            "{why}"
        );
        assert_eq!(q.waiting(), 3);
        // Others signing in meanwhile doesn't resume it.
        for k in [3, 4, 5] {
            panes.insert(k, with(ssh(false), |a| a.signed_in = true));
        }
        assert!(step(&mut q, at(50), &panes).is_empty());
        q.resume();
        assert_eq!(step(&mut q, at(51), &panes), [6, 7, 8]);
    }

    /// RC2 S7.06: a PROD cold tab starts on the card (Enter alone does nothing); Tab and Shift+Tab move between the
    /// card and Connect only, never to another control, so "Tab to Connect, then ↩" connects.
    #[test]
    fn a_prod_cold_card_is_tab_then_enter() {
        assert_eq!(card_start(true), CardFocus::Body);
        assert_eq!(card_start(false), CardFocus::Connect);
        assert_eq!(card_tab(CardFocus::Body), CardFocus::Connect);
        assert_eq!(card_tab(CardFocus::Connect), CardFocus::Body);
        let src = include_str!("workspaces_view.rs");
        let card = src
            .split("pub(super) fn cold_card(")
            .nth(1)
            .and_then(|b| b.split("\n    pub(super) fn ").next())
            .expect("fn cold_card");
        // Tab / Shift+Tab are workspace actions that run before key handlers: the card must take them itself.
        assert!(card.contains("_: &FocusNextControl"));
        assert!(card.contains("_: &FocusPrevControl"));
        assert!(card.contains("ws.cold_card_tab(key, window, cx)"));
        assert!(
            card.contains("\"PROD: Tab to Connect, then \\u{21a9}. Nothing connects by itself.\""),
            "the card says how"
        );
    }

    #[test]
    fn cancel_and_remove_leave_nothing_to_do() {
        let mut q = ConnectQueue::default();
        q.push([1, 2, 3, 4, 5, 6]);
        let t0 = Instant::now();
        q.step(t0, |_| Slot::Busy, |_| String::new());
        assert_eq!(q.cancel(), 2);
        for k in 1..=4 {
            q.remove(k);
        }
        assert!(!q.is_active(), "no timer keeps running for an empty queue");
    }

    /// How finely the lab's clock moves.
    const TICK: Duration = Duration::from_millis(250);

    /// The workspace's side of the queue, step for step as `Workspace::queue_run`, `start_queued` and `connect_cold`
    /// do it (the contract tests below pin those calls), against a lab server that counts its TCP connections. As
    /// in the app, the queue is looked at only when a pane event arrived or its one one-shot timer is due.
    struct Lab {
        q: ConnectQueue,
        /// Started tabs' one pane each; a key not here is still cold (the workspace reads cold tabs as `Done`).
        panes: std::collections::HashMap<u64, PaneState>,
        prod: std::collections::HashSet<u64>,
        /// What a started tab's pane is at first.
        opens_as: PaneState,
        /// Connections the server accepted.
        accepted: usize,
        now: Instant,
        /// A pane event (or a user action on the queue) waits to be delivered.
        event: bool,
        /// The one-shot timer, if one is armed.
        armed: Option<Instant>,
        /// Timers armed so far, and looks at the queue so far.
        timers: usize,
        looks: usize,
    }

    impl Lab {
        fn open_all(n: u64, prod: &[u64]) -> Lab {
            let mut q = ConnectQueue::default();
            // `enqueue_eligible`: PROD never enters the queue (S7.06).
            q.push((1..=n).filter(|k| !prod.contains(k)));
            Lab {
                q,
                panes: Default::default(),
                prod: prod.iter().copied().collect(),
                // Built-in engine: connecting, then the password card is up and waits for the user.
                opens_as: with(ssh(false), |a| a.card = true),
                accepted: 0,
                now: Instant::now(),
                // `enqueue_eligible` runs the queue at once.
                event: true,
                armed: None,
                timers: 0,
                looks: 0,
            }
        }

        /// [`TICK`] passes. The queue is looked at only if a pane event arrived meanwhile or its timer is due
        /// (`Workspace::queue_event`, the one-shot of `Workspace::queue_run`). Returns the tabs started.
        fn tick(&mut self) -> Vec<u64> {
            self.now += TICK;
            for p in self.panes.values_mut() {
                p.age += TICK;
                if let Some(a) = p.auth.as_mut() {
                    a.quiet += TICK;
                }
            }
            let due = self.armed.is_some_and(|at| at <= self.now);
            if !std::mem::take(&mut self.event) && !due {
                return Vec::new();
            }
            self.look()
        }

        /// `Workspace::queue_run`: one step, then at most one one-shot timer (the earlier one is dropped).
        fn look(&mut self) -> Vec<u64> {
            self.looks += 1;
            let panes = &self.panes;
            let start = self.q.step(
                self.now,
                |k| {
                    panes
                        .get(&k)
                        .map_or(Slot::Done, |p| tab_slot([pane_slot(p)]))
                },
                |k| format!("lab-{k:02}"),
            );
            for &k in &start {
                // `connect_cold`: eligibility again at dequeue (R1 M3); PROD stays cold and frees its slot.
                if self.prod.contains(&k) {
                    self.q.release(k);
                    continue;
                }
                self.q.connecting(k);
                self.accepted += 1;
                self.panes.insert(k, self.opens_as);
            }
            let panes = &self.panes;
            let wake = self.q.wake(self.now, |k| {
                panes
                    .get(&k)
                    .map_or((Slot::Done, None), |p| tab_hold([pane_hold(p)]))
            });
            self.armed = wake.map(|d| self.now + d);
            self.timers += usize::from(wake.is_some());
            start
        }

        fn ticks(&mut self, d: Duration) {
            let n = d.as_millis() / TICK.as_millis();
            for _ in 0..n {
                self.tick();
            }
        }

        /// The sign-in of tab `k` changes: its pane tells the workspace (`AuthEvent::Changed`).
        fn set(&mut self, k: u64, f: impl FnOnce(&mut AuthFacts)) {
            let p = self.panes.get_mut(&k).expect("started");
            if let Some(a) = p.auth.as_mut() {
                f(a);
                a.quiet = Duration::ZERO;
            }
            self.event = true;
        }

        /// Tab `k`'s pane ends (`TerminalEvent::Exited`), by the user's Disconnect or not.
        fn exit(&mut self, k: u64, by_user: bool) {
            let p = self.panes.get_mut(&k).expect("started");
            p.exited = true;
            p.by_user = by_user;
            self.event = true;
        }

        /// The user closes tab `k` (`Workspace::close` → `forget_tab`, then a look at the queue).
        fn close(&mut self, k: u64) {
            self.q.remove(k);
            self.panes.remove(&k);
            self.event = true;
        }

        /// The password was right: the card closes and the engine reports the connection.
        fn sign_in(&mut self, k: u64) {
            self.set(k, |a| {
                a.card = false;
                a.signed_in = true;
            });
        }

        /// Tabs started and still signing in (connected to the server, not signed in).
        fn signing_in(&self) -> usize {
            self.panes
                .values()
                .filter(|p| pane_slot(p) == Slot::Busy)
                .count()
        }
    }

    /// RC3 S12.07, as QA ran it: Open all on 12 profiles. Four connect and their password prompts wait; for a whole
    /// minute nothing else reaches the server (QA saw 4 → 16 connections at once). One sign-in finishing starts exactly
    /// one more; closing a tab that holds a slot frees it; the user's own Disconnect frees it without pausing.
    #[test]
    fn open_all_keeps_four_connections_until_their_sign_ins_end() {
        let mut lab = Lab::open_all(12, &[]);
        assert_eq!(lab.tick(), [1, 2, 3, 4]);
        assert_eq!(lab.accepted, 4);
        assert_eq!(lab.q.waiting(), 8, "four connecting, eight waiting");
        // A pending prompt keeps the slot, however long the user takes.
        lab.ticks(Duration::from_secs(60));
        assert_eq!(
            lab.accepted, 4,
            "no new server connection while four prompts wait"
        );
        assert_eq!(lab.signing_in(), 4);
        assert_eq!(lab.q.waiting(), 8);
        assert_eq!(
            (lab.looks, lab.timers),
            (1, 0),
            "nothing looked at the queue, and no timer ran, while the prompts waited (BUG-076)"
        );
        // The answer is being checked (card gone, not signed in yet): still held.
        lab.set(1, |a| a.card = false);
        lab.ticks(Duration::from_secs(5));
        assert_eq!(lab.accepted, 4);
        // Signed in: exactly one more starts.
        lab.sign_in(1);
        assert_eq!(lab.tick(), [5]);
        lab.ticks(Duration::from_secs(5));
        assert_eq!(lab.accepted, 5);
        // The tab holding slot 2 is closed (`forget_tab`): its slot frees, one more starts.
        lab.close(2);
        assert_eq!(lab.tick(), [6]);
        // The user disconnects tab 3 while it signs in: a choice, not a failure; it frees the slot and doesn't pause.
        lab.exit(3, true);
        assert_eq!(lab.tick(), [7]);
        assert!(lab.q.paused().is_none());
        assert_eq!(lab.accepted, 7);
        assert!(lab.signing_in() <= MAX_CONCURRENT);
    }

    /// RC3 S12.07 second half: a profile that uses up its password attempts pauses the queue (no further connection),
    /// the bar with Resume / Cancel the rest shows even if it was closed, the timer stops once nothing is in flight,
    /// Resume goes on four at a time, Cancel the rest leaves the waiting tabs cold. PROD never connects (S7.06).
    #[test]
    fn used_up_password_attempts_pause_open_all_until_resumed() {
        let mut lab = Lab::open_all(12, &[6]);
        assert_eq!(lab.tick(), [1, 2, 3, 4]);
        lab.ticks(Duration::from_secs(3));
        // Wrong password until the engine gives up on tab 1.
        lab.set(1, |a| {
            a.card = false;
            a.failed = true;
        });
        assert!(lab.tick().is_empty());
        let why = lab.q.paused().expect("paused").to_string();
        assert!(
            why.starts_with("Paused: \u{201c}lab-01\u{201d} ended while signing in"),
            "{why}"
        );
        assert!(
            bar_shown(false, true, 8),
            "the paused bar comes back after it was closed"
        );
        assert!(bar_shown(true, false, 8) && !bar_shown(false, false, 8));
        assert!(
            !bar_shown(true, true, 0),
            "no cold tab left: nothing to resume"
        );
        // The others sign in meanwhile: free slots, but nothing starts while paused.
        for k in 2..=4 {
            lab.sign_in(k);
        }
        lab.ticks(Duration::from_secs(30));
        assert_eq!(lab.accepted, 4, "paused: no new connection");
        assert!(
            !lab.q.is_active(),
            "paused with nothing in flight: the timer stops (idle stays at zero)"
        );
        // Resume: four at a time again; PROD tab 6 is never in the queue.
        lab.q.resume();
        lab.event = true; // the Resume button runs the queue
        assert!(lab.q.is_active());
        assert_eq!(lab.tick(), [5, 7, 8, 9]);
        lab.ticks(Duration::from_secs(10));
        assert_eq!(lab.accepted, 8);
        // Ended before signing in (ssh exited, e.g. the server dropped it after the last attempt): pauses too.
        lab.exit(7, false);
        assert!(lab.tick().is_empty());
        assert!(lab.q.paused().is_some());
        // Cancel the rest: the waiting tabs stay cold, nothing more connects.
        assert_eq!(lab.q.cancel(), 3);
        for k in [5, 8, 9] {
            lab.sign_in(k);
        }
        lab.ticks(Duration::from_secs(10));
        assert_eq!(lab.accepted, 8);
        assert!(!lab.panes.contains_key(&6), "PROD stayed cold");
        assert!(!lab.q.is_active());
    }

    /// BUG-076: the queue used to wake four times a second (and redraw the window each time) for as long as any
    /// sign-in card waited. Now a waiting card arms nothing: whatever happens next (an answer, a failure, the tab
    /// closing) is an event, and only that looks at the queue again.
    #[test]
    fn a_waiting_sign_in_card_keeps_no_timer() {
        let mut lab = Lab::open_all(12, &[]);
        assert_eq!(lab.tick(), [1, 2, 3, 4]);
        assert_eq!(
            lab.armed, None,
            "four cards wait: no timer, repeating or not"
        );
        lab.ticks(Duration::from_secs(600));
        assert_eq!((lab.looks, lab.timers), (1, 0), "ten idle minutes");
        assert_eq!(lab.accepted, 4);
        // The answer is being checked, then the engine reports the sign-in: two events, two looks, still no timer
        // while the other three cards wait (the tab was held far longer than MIN_SLOT).
        lab.set(1, |a| a.card = false);
        assert!(lab.tick().is_empty());
        lab.sign_in(1);
        assert_eq!(lab.tick(), [5]);
        assert_eq!((lab.looks, lab.timers), (3, 0));
        assert_eq!(lab.armed, None);
        // The rule itself: a busy pane that waits for an event names no time.
        for p in [
            ssh(false),
            with(ssh(false), |a| a.card = true),
            with(ssh(true), |a| a.card = true),
            PaneState {
                attention: true,
                ..PaneState::default()
            },
        ] {
            assert_eq!(pane_hold(&p), (Slot::Busy, None), "{p:?}");
        }
    }

    /// Time alone matters in three cases, each one one-shot: a finished tab inside its minimum time, a system-ssh
    /// tab that nothing confirms, and a place left free by a tab that didn't start. When the work is done nothing
    /// is armed.
    #[test]
    fn the_queue_arms_one_shot_timers_only_when_time_matters() {
        // Local shells are up at once: each batch of four holds its places for MIN_SLOT, then the next four start.
        let mut lab = Lab::open_all(12, &[]);
        lab.opens_as = PaneState::default();
        assert_eq!(lab.tick(), [1, 2, 3, 4]);
        assert_eq!(lab.armed, Some(lab.now + MIN_SLOT));
        lab.ticks(MIN_SLOT - TICK);
        assert_eq!(lab.accepted, 4, "not before the minimum time");
        assert_eq!(lab.tick(), [5, 6, 7, 8]);
        lab.ticks(MIN_SLOT);
        assert_eq!(lab.accepted, 12);
        lab.ticks(Duration::from_secs(60));
        assert!(!lab.q.is_active());
        assert_eq!(lab.armed, None, "done: nothing armed");
        assert_eq!(
            (lab.looks, lab.timers),
            (4, 3),
            "one look per batch and one to free the last places; one timer after each batch, none at the end"
        );

        // System ssh that nothing confirms: one timer for the rest of SETTLE, not a look every tick.
        let mut lab = Lab::open_all(5, &[]);
        lab.opens_as = PaneState {
            age: Duration::ZERO,
            ..ssh(true)
        };
        assert_eq!(lab.tick(), [1, 2, 3, 4]);
        assert_eq!(lab.armed, Some(lab.now + SETTLE));
        lab.ticks(SETTLE - TICK);
        assert_eq!((lab.accepted, lab.looks, lab.timers), (4, 1, 1));
        assert_eq!(lab.tick(), [5]);
        // A password card in one pane: its tab waits for the answer, whatever the other pane's time says.
        let hold = tab_hold([
            pane_hold(&with(ssh(true), |a| a.quiet = Duration::from_secs(4))),
            pane_hold(&with(ssh(true), |a| a.card = true)),
        ]);
        assert_eq!(hold, (Slot::Busy, None));
        // Otherwise a tab is worth a look when the last of its panes has settled.
        let hold = tab_hold([
            pane_hold(&with(ssh(true), |a| a.quiet = Duration::from_secs(4))),
            pane_hold(&with(ssh(true), |a| a.quiet = Duration::from_secs(7))),
            pane_hold(&PaneState::default()),
        ]);
        assert_eq!(hold, (Slot::Busy, Some(Duration::from_secs(6))));

        // Tabs that turn out not to start when their turn comes (edited to PROD while they waited) free their
        // places: the queue looks again after RETRY, once, and stops.
        let mut lab = Lab::open_all(6, &[]);
        lab.prod = (1..=4).collect();
        assert_eq!(lab.tick(), [1, 2, 3, 4]);
        assert_eq!((lab.accepted, lab.armed), (0, Some(lab.now + RETRY)));
        assert_eq!(lab.tick(), [5, 6]);
        assert_eq!(lab.accepted, 2);
        lab.ticks(Duration::from_secs(60));
        assert_eq!((lab.looks, lab.timers), (2, 1));
    }

    /// The workspace's part of BUG-076: no loop around a timer, one place that arms the one-shot, and every pane
    /// event that can change a tab's place (sign-in cards, exit) or free one (a closed tab) looks at the queue.
    #[test]
    fn the_workspace_drives_the_queue_from_pane_events() {
        let src = include_str!("workspaces_view.rs");
        let run = src
            .split("fn queue_run(")
            .nth(1)
            .and_then(|b| b.split("\n    fn ").next())
            .expect("fn queue_run");
        assert!(!run.contains("loop"), "a one-shot, never a repeating timer");
        assert_eq!(run.matches(".timer(").count(), 1);
        assert!(run.contains("self.wsp.queue_task = None;"));
        assert!(run.contains("self.queue_wake(cx)"));
        assert_eq!(
            src.matches("queue_task = Some(").count(),
            1,
            "one place arms the queue's timer"
        );
        let ws = include_str!("workspace.rs");
        let wire = ws
            .split("fn wire_pane(")
            .nth(1)
            .and_then(|b| b.split("\n    fn ").next())
            .expect("fn wire_pane");
        assert!(wire.contains("ws.queue_event(window, cx);"));
        let close = ws
            .split("\n    fn close(")
            .nth(1)
            .and_then(|b| b.split("\n    fn ").next())
            .expect("fn close");
        assert!(close.contains("self.queue_event(window, cx);"));
    }

    /// The contract the simulation above relies on: converting a cold tab only takes it off the waiting list (its
    /// slot stays until the sign-in ends), only a closed tab is removed outright, and the paused bar's rule is
    /// [`bar_shown`]. RC3 S12.07 was `queue.remove(uid)` in `connect_cold`.
    #[test]
    fn the_workspace_keeps_the_slot_when_a_queued_tab_connects() {
        let src = include_str!("workspaces_view.rs");
        let body = |name: &str| {
            src.split(&format!("fn {name}("))
                .nth(1)
                .and_then(|b| b.split("\n    pub(super) fn ").next())
                .and_then(|b| b.split("\n    fn ").next())
                .unwrap_or_else(|| panic!("fn {name}"))
                .to_string()
        };
        let convert = body("connect_cold");
        assert!(convert.contains("self.wsp.queue.connecting(uid);"));
        assert!(!convert.contains("queue.remove("), "frees the slot at once");
        assert!(!convert.contains("queue.release("));
        let start = body("start_queued");
        assert!(
            start.contains("self.wsp.queue.release(k)"),
            "only a tab that didn't start frees its slot"
        );
        assert!(body("restore_bar").contains("cold::bar_shown("));
        assert_eq!(
            src.matches("queue.remove(").count(),
            0,
            "only a closed tab (workspace.rs forget_tab) leaves the queue with its slot"
        );
        let ws = include_str!("workspace.rs");
        let forget = ws
            .split("fn forget_tab(")
            .nth(1)
            .and_then(|b| b.split("\n    fn ").next())
            .expect("fn forget_tab");
        assert!(forget.contains("self.wsp.queue.remove(key);"));
    }

    /// REG-133 (BUG-079), B14 as QA saw it: Open all on a folder of four sessions where one of them already had a
    /// tab that wasn't connected (restored, reopened, or opened without connecting). That tab counted as "already
    /// open", so it never entered the queue: three host-key cards, and the fourth tab stayed "Not connected" for
    /// good. Now it joins the queue with the new tabs and all four start in the first look.
    #[test]
    fn open_all_connects_a_waiting_tab_of_the_same_sessions() {
        let ids = ["lab-1", "lab-2", "lab-3", "lab-4"];
        // lab-4 is already in tab 4, not connected; the others get new tabs 1-3 (the workspace's keys).
        let where_ = |id: &str| match id {
            "lab-4" => AlreadyOpen::Cold(4),
            _ => AlreadyOpen::No,
        };
        // The old rule (anything in a tab is already open) queued only the three new tabs: tab 4 never starts.
        let mut old = Lab::open_all(0, &[]);
        old.q.push(1..=3);
        assert_eq!(old.tick(), [1, 2, 3]);
        old.ticks(Duration::from_secs(70));
        assert!(!old.panes.contains_key(&4) && old.q.position(4).is_none());
        assert_eq!(old.armed, None, "nothing would ever start it");
        // Now: the waiting tab is queued with the new ones.
        let split = open_many_split(ids, where_);
        assert_eq!(split.new, ["lab-1", "lab-2", "lab-3"]);
        assert_eq!((split.cold.as_slice(), split.live), (&[4u64][..], 0));
        let mut lab = Lab::open_all(0, &[]);
        lab.q
            .push([1, 2, 3].into_iter().chain(split.cold.iter().copied()));
        assert_eq!(lab.tick(), [1, 2, 3, 4]);
        assert_eq!(lab.signing_in(), 4, "four cards");
        // A live tab still counts as open (never a second connection), and a tab holding two of the sessions
        // joins once.
        let split = open_many_split(ids, |id| match id {
            "lab-1" => AlreadyOpen::Live,
            "lab-2" | "lab-3" => AlreadyOpen::Cold(7),
            _ => AlreadyOpen::No,
        });
        assert_eq!(
            split,
            OpenMany {
                new: vec!["lab-4".into()],
                cold: vec![7],
                live: 1,
                ended: Vec::new(),
            }
        );
    }

    /// REG-140 (BUG-085), B15: a session whose tab ended (refused, sign-in cancelled) is neither "already open" nor
    /// opened twice: Open all reconnects it in that tab. Each session of such a tab is listed (only its panes are
    /// reconnected). The line Open all leaves says what it did, PROD left alone included.
    #[test]
    fn open_all_reconnects_ended_tabs_and_counts_prod() {
        let split = open_many_split(["lab-1", "lab-2", "lab-3", "lab-4"], |id| match id {
            "lab-1" => AlreadyOpen::Ended(9),
            "lab-2" => AlreadyOpen::Live,
            "lab-3" => AlreadyOpen::Ended(9),
            _ => AlreadyOpen::No,
        });
        assert_eq!(
            split,
            OpenMany {
                new: vec!["lab-4".into()],
                cold: Vec::new(),
                live: 1,
                ended: vec![(9, "lab-1".into()), (9, "lab-3".into())],
            }
        );
        let r = |started, failed, prod| Retried {
            started,
            failed,
            prod,
        };
        assert_eq!(open_many_notes(0, Retried::default(), 0), "");
        assert_eq!(
            open_many_notes(1, r(1, 0, 0), 0),
            "1 was already open; 1 ended tab connects again."
        );
        assert_eq!(
            open_many_notes(0, r(2, 1, 1), 1),
            "2 ended tabs connect again; 1 ended tab couldn't reconnect (see the tab); 1 ended PROD tab was not \
             reconnected: press Reconnect in it; 1 PROD tab opened without connecting."
        );
        // The workspace: a terminal tab is live while any pane of the session runs or connects.
        let ws = include_str!("workspace.rs");
        let body = ws
            .split("fn already_open(")
            .nth(1)
            .and_then(|b| b.split("\n    fn ").next())
            .expect("fn already_open");
        assert!(body.contains("if mine.any(|p| !p.view.read(cx).link().is_down()) {"));
        assert!(body.contains("(Some(k), _) => AlreadyOpen::Ended(k),"));
        let retry = ws
            .split("fn reconnect_ended(")
            .nth(1)
            .and_then(|b| b.split("\n    fn ").next())
            .expect("fn reconnect_ended");
        assert!(
            retry.contains("if prod || view.read(cx).link().prod() {"),
            "PROD is never reconnected by Open all"
        );
    }

    /// REG-133 (BUG-079): a pause outlives nothing it protects. Once every tab it held back is closed (or connected
    /// by hand), the next Open all starts at once instead of queueing behind a message about a tab that is gone.
    #[test]
    fn a_pause_ends_when_nothing_it_held_back_waits() {
        let mut lab = Lab::open_all(8, &[]);
        assert_eq!(lab.tick(), [1, 2, 3, 4]);
        lab.set(1, |a| {
            a.card = false;
            a.failed = true;
        });
        assert!(lab.tick().is_empty());
        assert!(lab.q.paused().is_some());
        for k in 2..=4 {
            lab.sign_in(k);
        }
        // Closing some of the held-back tabs keeps the pause for the rest.
        for k in 5..=7 {
            lab.close(k);
        }
        assert!(lab.q.paused().is_some(), "tab 8 still waits behind it");
        // Tab 8 connected by its own Connect: nothing waits, the pause is over.
        lab.q.connecting(8);
        assert!(lab.q.paused().is_none());
        lab.ticks(MIN_SLOT * 2);
        // The next Open all: four start in the first look.
        lab.q.push(9..=12);
        lab.event = true;
        assert_eq!(lab.tick(), [9, 10, 11, 12]);
        // Closing the last waiting tab ends a pause too.
        let mut q = ConnectQueue::default();
        q.push(1..=5);
        let t0 = Instant::now();
        q.step(t0, |_| Slot::Busy, |_| String::new());
        q.step(
            t0,
            |k| if k == 1 { Slot::Failed } else { Slot::Busy },
            |_| "x".into(),
        );
        assert!(q.paused().is_some());
        q.remove(5);
        assert!(q.paused().is_none());
    }

    /// REG-133 (BUG-079): every way a place frees outside a pane event looks at the queue (a pane closed in a split
    /// tab; a remote desktop that turned out not to start after its keychain read), and Open all queues the waiting
    /// tabs of the same sessions with its new ones.
    #[test]
    fn places_freed_outside_pane_events_look_at_the_queue() {
        let ws = include_str!("workspace.rs");
        let pane = ws
            .split("fn close_pane_of(")
            .nth(1)
            .and_then(|b| b.split("self.close(ti, window, cx);").next())
            .expect("fn close_pane_of");
        assert!(pane.contains("self.queue_event(window, cx);"));
        let src = include_str!("workspaces_view.rs");
        let desktop = src
            .split("fn queue_desktop(")
            .nth(1)
            .and_then(|b| b.split("\n    fn ").next())
            .expect("fn queue_desktop");
        let after_release = desktop
            .split("ws.wsp.queue.release(uid);")
            .nth(1)
            .expect("release");
        assert!(after_release.contains("ws.queue_event(window, cx);"));
        let many = src
            .split("pub(super) fn open_many(")
            .nth(1)
            .and_then(|b| b.split("\n    pub(super) fn ").next())
            .expect("fn open_many");
        assert!(many.contains("cold::open_many_split("));
        assert!(many.contains("keys.iter().chain(&split.cold)"));
        assert!(
            !many.contains("self.is_open(id)"),
            "a waiting tab is not already open"
        );
    }
}
