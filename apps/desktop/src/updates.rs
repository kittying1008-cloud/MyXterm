//! The desktop side of the update system (UPD-001, UPD-002): `myxterm-update` decides, this module wires it to this
//! process (paths, the install probe, the policy file, staging with the OS's own archive tools, the quit-time swap,
//! the Windows helper) and keeps the state the Updates page shows. The GPUI parts are in `update_view.rs`.
//!
//! Nothing here runs before the first frame except [`early_start`] (file reads only, no network): it finishes an
//! interrupted swap and rolls back a version that failed to start twice, before the session store is read. On
//! Windows every swap (install, rollback, revert) and the MSI install run from a helper after this process exits,
//! because a running executable can't be replaced.
// The Flatpak build (no `update-checker`) keeps the page and the state but has no network or install path.
#![cfg_attr(not(feature = "update-checker"), allow(dead_code, unused_imports))]

use crate::about;
use myxterm_update::boot::{self, Layout, Notice, Start};
use myxterm_update::decision::{self, Offer, Snooze};
use myxterm_update::policy::{self, Loaded};
use myxterm_update::schedule::{self, Consent, Environment, Frequency, Trigger};
use myxterm_update::source::Policy;
use myxterm_update::state::{self, State};
use myxterm_update::target::{self, InstallKind, Method, Os, Probe};
use myxterm_update::verify::KeyRecord;
use myxterm_update::{Secs, now_secs, version};
use std::path::{Path, PathBuf};

/// `<data dir>/updates`. Portable mode (another branch) moves the data dir next to the exe; this follows it through
/// `myxterm_sessions::data_dir()` (hook: once portable mode lands, the resolver there decides).
pub fn dir() -> Option<PathBuf> {
    if std::env::var_os("MYXTERM_DEMO").is_some() {
        return None; // demo mode never persists anything and never checks
    }
    myxterm_sessions::data_dir().map(|d| d.join("updates"))
}

pub fn layout() -> Option<Layout> {
    dir().map(Layout::new)
}

/// `$APPIMAGE`, only when this executable runs from that image's mount (`$APPDIR`); see
/// [`target::trusted_appimage`].
fn own_appimage(exe: &Path) -> Option<PathBuf> {
    let image = std::env::var_os("APPIMAGE").map(PathBuf::from)?;
    let appdir = std::env::var_os("APPDIR").and_then(|d| std::fs::canonicalize(d).ok());
    let exe = std::fs::canonicalize(exe).ok()?;
    let is_file = std::fs::symlink_metadata(&image).is_ok_and(|m| m.is_file());
    target::trusted_appimage(Some(&image), appdir.as_deref(), &exe, is_file)
}

/// Whether the installed `myxterm` .deb lists this executable (Linux; [`target::dpkg_lists`]). Reads one bounded file.
fn dpkg_owns(exe: &Path) -> bool {
    use std::io::Read;
    if !cfg!(target_os = "linux") {
        return false;
    }
    let Ok(f) = std::fs::File::open(target::DPKG_LIST) else {
        return false;
    };
    let mut list = String::new();
    if f.take(target::DPKG_LIST_MAX)
        .read_to_string(&mut list)
        .is_err()
    {
        return false;
    }
    let exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    target::dpkg_lists(&list, &exe, |p| std::fs::canonicalize(p).ok())
}

/// The Scoop app this executable belongs to (Windows; [`target::scoop_app`]). File checks only.
fn scoop_app(exe: &Path) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    target::scoop_app(exe, &crate::platform::scoop_roots(), |p| p.is_file())
}

/// [`probe`] without the write test (what start-up uses: no file is created).
fn probe_paths() -> Probe {
    let exe = std::env::current_exe().unwrap_or_default();
    Probe {
        portable_marker: exe
            .parent()
            .is_some_and(|d| d.join(target::PORTABLE_MARKER).is_file()),
        appimage: own_appimage(&exe),
        flatpak: Path::new("/.flatpak-info").exists(),
        store_build: myxterm_paths::is_store_build(),
        scoop: scoop_app(&exe),
        dpkg_owns: dpkg_owns(&exe),
        program_files: crate::platform::program_files(),
        writable: false,
        exe,
    }
}

/// What this process looks like on disk (for [`target::detect`]).
pub fn probe() -> Probe {
    let exe = std::env::current_exe().unwrap_or_default();
    let appimage = own_appimage(&exe);
    let replaced: Option<PathBuf> = match (&appimage, target::mac_bundle(&exe)) {
        (Some(a), _) => a.parent().map(Path::to_path_buf),
        (None, Some(b)) => b.parent().map(Path::to_path_buf),
        (None, None) => exe.parent().map(Path::to_path_buf),
    };
    let file_ok = appimage
        .as_ref()
        .is_none_or(|a| std::fs::metadata(a).is_ok_and(|m| !m.permissions().readonly()));
    Probe {
        portable_marker: exe
            .parent()
            .is_some_and(|d| d.join(target::PORTABLE_MARKER).is_file()),
        writable: file_ok && replaced.as_deref().is_some_and(dir_writable),
        dpkg_owns: dpkg_owns(&exe),
        scoop: scoop_app(&exe),
        exe,
        appimage,
        flatpak: Path::new("/.flatpak-info").exists(),
        store_build: myxterm_paths::is_store_build(),
        program_files: crate::platform::program_files(),
    }
}

/// Whether this user can create files in `dir` (tried, then removed).
fn dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".myxterm-write-test-{}", std::process::id()));
    match std::fs::File::create(&probe) {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Runs once in `main`, before the window and before the session store is read.
pub enum Early {
    /// Go on; show this line (if any) once the window is up.
    Continue(Option<Notice>),
    /// The previous version was restored and relaunched: exit now.
    Exit,
}

/// This process's claim on the updates folder while a new version is on probation ([`boot::Running`]).
static RUNNING: std::sync::Mutex<Option<boot::Running>> = std::sync::Mutex::new(None);

/// At a normal quit: this start was not a failed one.
pub fn clean_exit() {
    if let Some(r) = RUNNING.lock().ok().and_then(|mut r| r.take()) {
        r.clean_exit();
    }
}

pub fn early_start() -> Early {
    // The Store package is updated by the Store (ADR-0012): it keeps no swap journal and no probation record, and
    // it must not act on one left in the shared data folder by an MSI or zip copy of MyXterm.
    if myxterm_paths::is_store_build() {
        return Early::Continue(None);
    }
    let Some(l) = layout() else {
        return Early::Continue(None);
    };
    let _ = myxterm_update::swap::private_dir(&l.dir);
    let now = now_secs();
    let mut notice = None;
    let (start, running) = boot::on_start(&l, about::version());
    if let Ok(mut r) = RUNNING.lock() {
        *r = running;
    }
    match start {
        Start::Rollback(rec) => {
            let data = myxterm_sessions::data_dir().unwrap_or_default();
            if cfg!(windows) {
                // This executable is the one to replace: the helper does it after this process has exited.
                if spawn_helper(
                    &l,
                    &data,
                    HelperTask::GoBack {
                        why: boot::Back::Rollback,
                    },
                    true,
                )
                .is_ok()
                {
                    return Early::Exit;
                }
            } else {
                match boot::go_back(&l, &data, &rec, boot::Back::Rollback, now) {
                    Ok(()) => {
                        mark_rolled_back(&l, &rec.to);
                        if relaunch().is_ok() {
                            return Early::Exit;
                        }
                    }
                    Err(e) => boot::set_notice(
                        &l,
                        &Notice::SwapFailed {
                            reason: format!("returning to {} failed: {e}", rec.from),
                        },
                    ),
                }
            }
        }
        Start::FirstAfterUpdate { from, to } => notice = Some(Notice::Updated { from, to }),
        Start::Probation { .. } | Start::Normal => {}
    }
    boot::prune(&l, now);
    Early::Continue(boot::take_notice(&l).or(notice))
}

/// Starts this install's executable again (after an update or a rollback), detached.
pub fn relaunch() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let mut cmd = match target::mac_bundle(&exe) {
        Some(bundle) => {
            let mut c = std::process::Command::new("/usr/bin/open");
            c.arg("-n").arg(bundle);
            c
        }
        None => std::process::Command::new(exe),
    };
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

/// Where an update is in its life.
#[derive(Debug, Clone)]
pub enum Phase {
    Idle,
    Checking {
        since: Secs,
    },
    Downloading {
        bytes: u64,
        total: u64,
    },
    Verifying,
    /// Staged: installs when the app quits.
    Ready {
        version: String,
    },
    Failed(String),
}

/// What the status-bar indicator says (DES-002 §5.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Indicator {
    Available(String),
    Security(String),
    BelowMinSafe,
    Downloading(u64),
    Ready(String),
    Attention,
}

impl Indicator {
    pub fn text(&self) -> String {
        match self {
            Indicator::Available(v) => format!("{v} available"),
            Indicator::Security(v) => format!("Security update {v}"),
            Indicator::BelowMinSafe => "This version has a known security issue".into(),
            Indicator::Downloading(p) => format!("Update · {p}%"),
            Indicator::Ready(v) => format!("{v} installs when you quit"),
            Indicator::Attention => "Update check needs attention".into(),
        }
    }

    /// Accessible name (UI_SPEC: the full sentence).
    pub fn accessible(&self) -> String {
        match self {
            Indicator::Security(v) => format!("Security update {v} available, high severity"),
            other => other.text(),
        }
    }

    pub fn warning(&self) -> bool {
        matches!(
            self,
            Indicator::Security(_) | Indicator::BelowMinSafe | Indicator::Attention
        )
    }
}

/// A verified file ready to install, and how.
#[derive(Debug, Clone)]
pub enum Prepared {
    /// (install path, staged new copy) pairs for the journaled swap.
    Swap { pairs: Vec<(PathBuf, PathBuf)> },
    /// A verified MSI and its signed hash/size (re-checked right before `msiexec` runs).
    Msi {
        file: PathBuf,
        target: myxterm_update::metadata::Target,
    },
}

/// The restart sheet's buttons (DES-002 §5.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SheetButton {
    InstallOnQuit,
    RestartNow,
    Cancel,
}

/// What a key does on the restart sheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SheetAction {
    InstallOnQuit,
    RestartNow,
    Cancel,
    Focus(SheetButton),
    Nothing,
}

/// Whether "Restart now" must go through the restart sheet (DES-002 §5.4) instead of quitting at once: live
/// sessions, an open session editor, or anything else a restart would stop: running tunnels, transfers and file
/// operations (BUG-064: those were stopped without a question when no session was open). On the sheet Enter installs
/// at quit and never restarts ([`sheet_key`]).
pub fn restart_asks(
    live_sessions: usize,
    editor_open: bool,
    work: &crate::close_sheet::Sharing,
) -> bool {
    live_sessions > 0 || editor_open || !work.is_empty()
}

/// The sheet's keyboard rules: Esc cancels; **Enter always means "Install when I quit"**, whatever has focus; the
/// restart button is reached with Tab and pressed with Space (or a click). Unsaved work disables restart.
pub fn sheet_key(key: &str, focus: SheetButton, restart_enabled: bool) -> SheetAction {
    use SheetButton as B;
    let order: &[B] = if restart_enabled {
        &[B::InstallOnQuit, B::RestartNow, B::Cancel]
    } else {
        &[B::InstallOnQuit, B::Cancel]
    };
    let pos = order.iter().position(|b| *b == focus).unwrap_or(0);
    match key {
        "escape" => SheetAction::Cancel,
        "enter" => SheetAction::InstallOnQuit,
        "space" => match focus {
            B::InstallOnQuit => SheetAction::InstallOnQuit,
            B::RestartNow if restart_enabled => SheetAction::RestartNow,
            B::RestartNow => SheetAction::Nothing,
            B::Cancel => SheetAction::Cancel,
        },
        "tab" | "right" | "down" => SheetAction::Focus(order[(pos + 1) % order.len()]),
        "shift-tab" | "left" | "up" => {
            SheetAction::Focus(order[(pos + order.len() - 1) % order.len()])
        }
        _ => SheetAction::Nothing,
    }
}

/// The app's update controller (one per window).
pub struct Updater {
    pub state: State,
    layout: Option<Layout>,
    pub kind: InstallKind,
    /// The policy in force (empty when there is none, or when it is ignored or damaged).
    pub policy: Policy,
    /// What the policy lookup found (a damaged policy makes updates unavailable; an untrusted one is shown).
    pub policy_load: Loaded,
    /// Why this build can't check (no checker, no keys, demo, no data dir, damaged policy); `None` = it can.
    pub unavailable: Option<String>,
    /// The compiled-in signing keys (`None`: not configured).
    anchors: Option<myxterm_update::keys::Anchors>,
    pub phase: Phase,
    /// The first-run strip is showing (this launch).
    pub strip: bool,
    pub notice: Option<Notice>,
    #[cfg(feature = "update-checker")]
    pub found: Option<Box<myxterm_update::check::Found>>,
    #[cfg(feature = "update-checker")]
    ctx: Option<myxterm_update::check::Context>,
    pub prepared: Option<Prepared>,
    /// Restart right after installing at quit ("Restart now").
    pub restart_after: bool,
    /// A revert to the previous version is armed for quit.
    pub revert_on_quit: bool,
    /// The running check was "Check now" (only those show their failure as the current state; automatic ones
    /// fail silently into "Last check").
    manual: bool,
    /// Download cancel flag.
    pub cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Updater {
    pub fn new(notice: Option<Notice>) -> Updater {
        let layout = layout();
        let mut state = layout
            .as_ref()
            .map(|l| state::load(&l.state()))
            .unwrap_or_default();
        if let Some(l) = &layout {
            state.keys = state::load_keys(&l.keys());
        }
        state.count_launch();
        let policy_load = policy::load();
        let policy = policy_load.policy();
        let kind = target::detect(
            Os::current(),
            target::PACKAGE_MARKER,
            &Probe {
                writable: true,
                ..probe_paths()
            },
        );
        let mut u = Updater {
            unavailable: None,
            anchors: myxterm_update::keys::compiled().ok(),
            strip: false,
            phase: Phase::Idle,
            notice,
            #[cfg(feature = "update-checker")]
            found: None,
            #[cfg(feature = "update-checker")]
            ctx: None,
            prepared: None,
            restart_after: false,
            revert_on_quit: false,
            manual: false,
            cancel: Default::default(),
            state,
            layout,
            kind,
            policy,
            policy_load,
        };
        u.unavailable = u.why_unavailable();
        match u.policy.checks.as_deref() {
            Some("on") if u.state.consent == Consent::Undecided => u.state.consent = Consent::On,
            Some("manual") => u.state.frequency = Frequency::OnlyWhenAsked,
            _ => {}
        }
        let preset = u.policy.checks.is_some()
            || matches!(
                u.kind,
                InstallKind::Deb
                    | InstallKind::Rpm
                    | InstallKind::Flatpak
                    | InstallKind::MicrosoftStore
                    | InstallKind::Scoop { .. }
            );
        u.strip = u.unavailable.is_none()
            && schedule::show_consent_strip(u.state.consent, u.state.launches, preset);
        #[cfg(feature = "update-checker")]
        {
            // BUG-061: the update found before is the version running now (or older): drop it and its "is
            // available" line, before anything shows them.
            if let Ok(installed) = version::parse(about::version()) {
                myxterm_update::check::forget_installed_offer(&mut u.state, &installed);
            }
            u.ctx = u.context();
            if let Some(ctx) = &u.ctx {
                u.found = myxterm_update::check::restore(&u.state, ctx, now_secs()).map(Box::new);
            }
        }
        u.save();
        u
    }

    /// Re-detects the install kind with the write test (only before a check or a download, never at start).
    pub fn refresh_kind(&mut self) {
        self.kind = target::detect(Os::current(), target::PACKAGE_MARKER, &probe());
        #[cfg(feature = "update-checker")]
        {
            self.ctx = self.context();
        }
    }

    fn why_unavailable(&self) -> Option<String> {
        if self.layout.is_none() {
            return Some("Update checks are off in demo mode and without a home folder.".into());
        }
        if self.kind == InstallKind::MicrosoftStore {
            return Some(target::STORE_UPDATES.into());
        }
        if !myxterm_update::has_checker() || self.kind == InstallKind::Flatpak {
            return Some(
                "此为本地中文定制版，自动更新已停用。升级官方版本后需重新适配汉化。".into(),
            );
        }
        if self.anchors.is_none() {
            return Some("Updates are not configured for this build (no signing keys yet).".into());
        }
        if let Loaded::Damaged(why) = &self.policy_load {
            return Some(format!(
                "Updates are off: the update policy set by your administrator can't be used ({why})."
            ));
        }
        None
    }

    /// Reads the policy again (before a download: an offer found earlier must follow today's policy).
    pub fn reload_policy(&mut self) {
        self.policy_load = policy::load();
        self.policy = self.policy_load.policy();
        self.unavailable = self.why_unavailable();
        #[cfg(feature = "update-checker")]
        {
            self.ctx = self.context();
        }
    }

    /// "Try again" on a version that failed to start here.
    pub fn retry(&mut self, version: &str) {
        self.state.decisions.retry(version);
        self.save();
    }

    #[cfg(feature = "update-checker")]
    fn context(&self) -> Option<myxterm_update::check::Context> {
        if self.unavailable.is_some() {
            return None;
        }
        Some(myxterm_update::check::Context {
            installed: version::parse(about::version()).ok()?,
            os: Os::current(),
            arch: target::Arch::current(),
            kind: self.kind.clone(),
            anchors: self.anchors.clone()?,
            policy: self.policy.clone(),
            previews: self.previews(),
        })
    }

    /// Saves the key record first (so a crash between the two never loses a key rotation), then the state.
    pub fn save(&self) {
        if let Some(l) = &self.layout {
            if let KeyRecord::Known(k) = &self.state.keys
                && state::load_keys(&l.keys()) != KeyRecord::Known(k.clone())
            {
                let _ = state::save_keys(&l.keys(), k);
            }
            let _ = state::save(&l.state(), &self.state);
        }
    }

    pub fn layout(&self) -> Option<&Layout> {
        self.layout.as_ref()
    }

    /// "Include preview builds" in effect (owner decision 3; policy can lock it off). Left untouched, it is on while
    /// this copy is itself a pre-release ([`State::previews`], BUG-051).
    pub fn previews(&self) -> bool {
        match version::parse(about::version()) {
            Ok(installed) => self.state.previews(&self.policy, &installed),
            Err(_) => self.state.include_previews && self.policy.allow_previews != Some(false),
        }
    }

    pub fn env(&self) -> Environment {
        Environment {
            offline: false,
            policy_off: self.policy.checks.as_deref() == Some("off"),
            unavailable: self.unavailable.is_some(),
        }
    }

    /// The first-run answer (1 step). "Turn on" schedules the first check 10 s later, never instantly.
    pub fn answer(&mut self, on: bool) {
        self.state.consent = if on { Consent::On } else { Consent::Off };
        self.strip = false;
        self.save();
    }

    pub fn dismiss_strip(&mut self) {
        self.strip = false;
    }

    pub fn set_frequency(&mut self, f: Frequency) {
        self.state.frequency = f;
        if f == Frequency::Off {
            self.state.consent = Consent::Off;
        } else if self.state.consent != Consent::On {
            self.state.consent = Consent::On;
        }
        self.save();
    }

    pub fn set_previews(&mut self, on: bool) {
        self.state.set_previews(on);
        #[cfg(feature = "update-checker")]
        {
            self.ctx = self.context();
        }
        self.save();
    }

    /// The offer as the decision logic sees it.
    pub fn offer(&self) -> Option<Offer> {
        #[cfg(feature = "update-checker")]
        {
            let f = self.found.as_ref()?;
            let installed = version::parse(about::version()).ok()?;
            let r = &f.verified.release;
            Some(decision::offer(
                &installed,
                &r.version,
                r.severity,
                r.min_safe_version.as_ref(),
            ))
        }
        #[cfg(not(feature = "update-checker"))]
        None
    }

    /// The status-bar indicator, if any.
    pub fn indicator(&self) -> Option<Indicator> {
        match &self.phase {
            Phase::Downloading { bytes, total } if *total > 0 => {
                return Some(Indicator::Downloading(bytes * 100 / total));
            }
            Phase::Ready { version } => return Some(Indicator::Ready(version.clone())),
            _ => {}
        }
        if self.state.last_result.as_ref().is_some_and(|r| r.attention) {
            return Some(Indicator::Attention);
        }
        let offer = self.offer()?;
        if !self.state.decisions.indicator_visible(&offer, now_secs()) {
            return None;
        }
        Some(if offer.installed_unsafe {
            Indicator::BelowMinSafe
        } else if offer.severity.is_high() {
            Indicator::Security(offer.version.to_string())
        } else {
            Indicator::Available(offer.version.to_string())
        })
    }

    /// How this copy installs the current offer.
    pub fn method(&self) -> Method {
        #[cfg(feature = "update-checker")]
        if let Some(f) = &self.found {
            return f.method(&self.kind);
        }
        target::method(&self.kind, None)
    }

    pub fn skip(&mut self) -> Option<decision::SkipOutcome> {
        let o = self.offer()?;
        let r = self.state.decisions.skip(&o, now_secs());
        self.save();
        Some(r)
    }

    pub fn remind_later(&mut self, s: Snooze) -> Option<Secs> {
        let o = self.offer()?;
        let r = self.state.decisions.remind_later(&o, s, now_secs());
        self.save();
        Some(r)
    }

    /// UI thread: may a check run now? On yes the attempt is stamped and saved before the request leaves.
    #[cfg(feature = "update-checker")]
    pub fn begin(
        &mut self,
        trigger: Trigger,
    ) -> Option<(
        myxterm_update::schedule::Permit,
        myxterm_update::check::Context,
        State,
    )> {
        if self.ctx.is_some() {
            self.refresh_kind();
        }
        let ctx = self.ctx.clone()?;
        if matches!(
            self.phase,
            Phase::Checking { .. } | Phase::Downloading { .. }
        ) {
            return None;
        }
        let env = self.env();
        let now = now_secs();
        match myxterm_update::check::begin(&mut self.state, env, trigger, now) {
            Ok(p) => {
                self.save();
                self.phase = Phase::Checking { since: now };
                self.manual = trigger == Trigger::Manual;
                Some((p, ctx, self.state.clone()))
            }
            Err(schedule::Gate::NotYet(t)) if trigger == Trigger::Manual => {
                self.phase = Phase::Failed(format!(
                    "Checked moments ago; you can check again in {} s.",
                    (t - now).max(1)
                ));
                None
            }
            Err(schedule::Gate::Refused(why)) if trigger == Trigger::Manual => {
                self.phase = Phase::Failed(why.to_string());
                None
            }
            Err(_) => None,
        }
    }

    /// UI thread: starts a check on a worker thread if the schedule allows it (the attempt is stamped and saved
    /// first). This is the only way the app makes an update request; the GUI timers and "Check now" call it.
    #[cfg(feature = "update-checker")]
    pub fn start_check(
        &mut self,
        trigger: Trigger,
    ) -> Option<futures::channel::oneshot::Receiver<myxterm_update::check::Outcome>> {
        let (permit, ctx, state) = self.begin(trigger)?;
        let (tx, rx) = futures::channel::oneshot::channel();
        let spawned = std::thread::Builder::new()
            .name("myxterm-update-check".into())
            .spawn(move || {
                let now = now_secs();
                let out = match myxterm_update::net::Client::system() {
                    Ok(c) => myxterm_update::check::check(&c, &permit, &ctx, &state, now),
                    Err(error) => myxterm_update::check::Outcome::Failed(
                        myxterm_update::check::Failure::Network {
                            source: "this computer".into(),
                            error,
                        },
                    ),
                };
                let _ = tx.send(out);
            });
        if spawned.is_err() {
            self.phase = Phase::Failed("couldn't start the update check".into());
            return None;
        }
        Some(rx)
    }

    /// Tests: throwaway signing keys, so a check can run at all (the positive control of the zero-network test).
    #[cfg(all(test, feature = "update-checker"))]
    fn use_test_anchors(&mut self) {
        let key = |b: &str| myxterm_update::keys::Key::from_base64(b).expect("test key");
        self.anchors = Some(myxterm_update::keys::Anchors {
            root: key("RWQBAQEBAQEBAQICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgIC"),
            release: key("RWQDAwMDAwMDAwQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE"),
            release_seq: 0,
        });
        self.unavailable = self.why_unavailable();
        self.ctx = self.context();
        self.strip = schedule::show_consent_strip(self.state.consent, self.state.launches, false);
    }

    /// UI thread: the check's result.
    #[cfg(feature = "update-checker")]
    pub fn finish(&mut self, outcome: myxterm_update::check::Outcome) {
        use myxterm_update::check::Outcome;
        let now = now_secs();
        myxterm_update::check::finish(&mut self.state, &outcome, now);
        self.phase = match &outcome {
            Outcome::Failed(f) if self.manual => Phase::Failed(f.to_string()),
            _ => Phase::Idle,
        };
        match outcome {
            Outcome::Available(f) => {
                // A newer version replaces a snooze of an older one.
                if self
                    .found
                    .as_ref()
                    .is_some_and(|old| old.version() != f.version())
                {
                    self.state.decisions.update_now();
                }
                self.found = Some(f);
            }
            Outcome::UpToDate { .. } | Outcome::NothingPublished { .. } => self.found = None,
            Outcome::Failed(_) => {}
        }
        self.save();
    }

    /// When the daily timer should fire next (`None`: no automatic checks).
    pub fn next_due(&self) -> Option<Secs> {
        schedule::next_due(
            self.state.consent,
            self.state.frequency,
            &self.state.schedule,
            self.env(),
        )
    }

    /// The staging folder for `version`.
    pub fn staging(&self, version: &str) -> Option<PathBuf> {
        self.layout.as_ref().map(|l| l.staging(version))
    }

    /// Runs at quit: installs a staged update (or a revert), then relaunches if asked. Never elevates.
    pub fn apply_at_quit(&mut self) {
        clean_exit();
        let Some(l) = self.layout.clone() else { return };
        let data = myxterm_sessions::data_dir().unwrap_or_default();
        let now = now_secs();
        if self.revert_on_quit {
            if cfg!(windows) {
                let task = HelperTask::GoBack {
                    why: boot::Back::Revert,
                };
                if let Err(e) = spawn_helper(&l, &data, task, self.restart_after) {
                    boot::set_notice(
                        &l,
                        &Notice::SwapFailed {
                            reason: format!("the revert helper didn't start: {e}"),
                        },
                    );
                }
                return;
            }
            if let Some(rec) = boot::read_installed(&l) {
                match boot::go_back(&l, &data, &rec, boot::Back::Revert, now) {
                    Ok(()) if self.restart_after => {
                        let _ = relaunch();
                    }
                    Ok(()) => {}
                    Err(e) => boot::set_notice(
                        &l,
                        &Notice::SwapFailed {
                            reason: format!("returning to {} failed: {e}", rec.from),
                        },
                    ),
                }
            }
            return;
        }
        let Some(prepared) = self.prepared.take() else {
            return;
        };
        // Asked again here, whatever was staged: a package manager's copy never replaces its own files.
        if !target::replaces_itself(&self.kind) {
            return;
        }
        let Phase::Ready { version: to } = self.phase.clone() else {
            return;
        };
        match prepared {
            Prepared::Swap { pairs } => {
                if cfg!(windows) {
                    let task = HelperTask::Install {
                        pairs,
                        from: about::version().into(),
                        to,
                    };
                    if let Err(e) = spawn_helper(&l, &data, task, self.restart_after) {
                        boot::set_notice(
                            &l,
                            &Notice::SwapFailed {
                                reason: format!("the update helper didn't start: {e}"),
                            },
                        );
                    }
                    return;
                }
                let Ok(plan) = boot::prepare(&to, &pairs) else {
                    return;
                };
                if boot::apply(&l, &data, about::version(), &to, plan, now, &mut |_| false).is_ok()
                    && self.restart_after
                {
                    let _ = relaunch();
                }
            }
            Prepared::Msi { file, target } => {
                // A checked helper copy re-verifies the MSI through a write-locked handle after this process has
                // exited and runs System32\msiexec.exe; Windows shows its own permission prompt.
                #[cfg(windows)]
                if let Err(e) = spawn_msi_helper(&l, &file, &target) {
                    boot::set_notice(
                        &l,
                        &Notice::SwapFailed {
                            reason: format!("the installer helper didn't start: {e}"),
                        },
                    );
                }
                #[cfg(not(windows))]
                let _ = (file, target);
            }
        }
    }
}

/// Extracts / prepares a verified download for the swap, with the OS's own tools (structured arguments only).
pub fn stage(
    kind: &InstallKind,
    file: &Path,
    staging: &Path,
) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let out = staging.join("x");
    let _ = myxterm_update::swap::remove_tree(&out);
    std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    let run = |cmd: &mut std::process::Command| -> Result<(), String> {
        let s = cmd
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_err(|e| e.to_string())?;
        s.success()
            .then_some(())
            .ok_or_else(|| format!("unpacking failed ({s})"))
    };
    match kind {
        InstallKind::MacApp { bundle } => {
            run(std::process::Command::new("/usr/bin/ditto")
                .args(["-x", "-k"])
                .arg(file)
                .arg(&out))?;
            let app = find_named(&out, "MyXterm.app", 2).ok_or("the archive has no MyXterm.app")?;
            if !app.join("Contents/MacOS/MyXterm").is_file() {
                return Err("the new MyXterm.app is incomplete".into());
            }
            Ok(vec![(bundle.clone(), app)])
        }
        InstallKind::AppImage { file: installed } => {
            let name = installed.file_name().ok_or("no file name")?;
            let new = out.join(name);
            std::fs::copy(file, &new).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))
                    .map_err(|e| e.to_string())?;
            }
            Ok(vec![(installed.clone(), new)])
        }
        InstallKind::WindowsPortable { dir } | InstallKind::WindowsZip { dir } => {
            let tar = crate::platform::system32()
                .map(|s| s.join("tar.exe"))
                .ok_or("no System32")?;
            run(std::process::Command::new(tar)
                .arg("-xf")
                .arg(file)
                .arg("-C")
                .arg(&out))?;
            let exe = find_named(&out, "myxterm.exe", 2).ok_or("the archive has no myxterm.exe")?;
            let folder = exe.parent().ok_or("no folder")?.to_path_buf();
            let mut pairs = Vec::new();
            for e in std::fs::read_dir(&folder).map_err(|e| e.to_string())? {
                let e = e.map_err(|e| e.to_string())?;
                if e.file_type().map_err(|e| e.to_string())?.is_file() {
                    pairs.push((dir.join(e.file_name()), e.path()));
                }
            }
            Ok(pairs)
        }
        _ => Err("this copy does not update itself".into()),
    }
}

fn find_named(dir: &Path, name: &str, depth: u32) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if e.file_name() == name {
            return Some(p);
        }
        if depth > 0
            && e.file_type().is_ok_and(|t| t.is_dir())
            && let Some(f) = find_named(&p, name, depth - 1)
        {
            return Some(f);
        }
    }
    None
}

/// What the Windows helper does once the app has exited.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum HelperTask {
    /// Swap the staged new files in.
    Install {
        pairs: Vec<(PathBuf, PathBuf)>,
        from: String,
        to: String,
    },
    /// Rollback or revert: the previous version (read from `installed.json`) comes back.
    GoBack { why: boot::Back },
}

#[cfg_attr(not(windows), allow(dead_code))] // the helper side runs on Windows only (main.rs)
/// The Windows swap helper's job file (`<updates>/helper/job.json`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HelperJob {
    pub layout: PathBuf,
    pub data: PathBuf,
    pub task: HelperTask,
    /// The executable that must have exited first.
    pub wait_for: PathBuf,
    pub relaunch: bool,
}

/// Windows: a file shared for reading only (no writer, no delete or rename) while the handle lives.
#[cfg(windows)]
fn open_read_locked(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
}

/// Copies `src` to `dst` and returns `dst` opened read-only with writes and deletes locked out, after checking it
/// is byte-for-byte `src`: whatever is started from `dst` while the handle lives is what was checked (another
/// process of the same user can't swap it in between).
#[cfg(windows)]
fn copy_locked(src: &Path, dst: &Path) -> std::io::Result<std::fs::File> {
    let _ = std::fs::remove_file(dst);
    std::fs::copy(src, dst)?;
    let mut held = open_read_locked(dst)?;
    let want = myxterm_update::download::sha256_file(src)?;
    let size = std::fs::metadata(src)?.len();
    myxterm_update::download::verify_open(&mut held, size, &want)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(held)
}

/// The helper's folder (fresh each time).
#[cfg(windows)]
fn helper_dir(l: &Layout) -> std::io::Result<PathBuf> {
    let d = l.dir.join("helper");
    let _ = myxterm_update::swap::remove_tree(&d);
    myxterm_update::swap::private_dir(&d)?;
    Ok(d)
}

/// Windows: the swap (install, rollback or revert) runs after this process exits, unelevated, from a checked copy
/// of an executable that knows the job: the new one for an install, this one for going back.
#[cfg(windows)]
fn spawn_helper(l: &Layout, data: &Path, task: HelperTask, relaunch: bool) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let source = match &task {
        HelperTask::Install { pairs, .. } => pairs
            .iter()
            .find(|(i, _)| i.file_name() == exe.file_name())
            .map(|(_, n)| n.clone())
            .ok_or_else(|| std::io::Error::other("no new executable"))?,
        HelperTask::GoBack { .. } => exe.clone(),
    };
    let dir = helper_dir(l)?;
    let helper = dir.join("myxterm-update-helper.exe");
    let held = copy_locked(&source, &helper)?;
    let job = HelperJob {
        layout: l.dir.clone(),
        data: data.to_path_buf(),
        task,
        wait_for: exe,
        relaunch,
    };
    let job_path = dir.join("job.json");
    let text = serde_json::to_vec_pretty(&job).map_err(std::io::Error::other)?;
    myxterm_update::swap::write_atomic(&job_path, &text)?;
    let spawned = std::process::Command::new(&helper)
        .arg("--apply-update")
        .arg(&job_path)
        .stdin(std::process::Stdio::null())
        .spawn()
        .map(|_| ());
    drop(held); // the image is mapped by now; a running image can't be changed
    spawned
}

#[cfg(not(windows))]
fn spawn_helper(_l: &Layout, _d: &Path, _t: HelperTask, _r: bool) -> std::io::Result<()> {
    Err(std::io::Error::other("the swap helper is for Windows"))
}

/// Windows: the per-machine MSI is installed by a checked helper copy after this process exits. The expected size
/// and SHA-256 come from this process's verified metadata on the command line (not from a file), and the helper
/// keeps the MSI open with writes and deletes locked out from its check until `msiexec` has finished.
#[cfg(windows)]
fn spawn_msi_helper(
    l: &Layout,
    msi: &Path,
    target: &myxterm_update::metadata::Target,
) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let dir = helper_dir(l)?;
    let helper = dir.join("myxterm-update-helper.exe");
    let held = copy_locked(&exe, &helper)?;
    let spawned = std::process::Command::new(&helper)
        .arg("--install-msi")
        .arg(msi)
        .arg(myxterm_update::metadata::hex(&target.sha256))
        .arg(target.size.to_string())
        .arg(&exe)
        .stdin(std::process::Stdio::null())
        .spawn()
        .map(|_| ());
    drop(held);
    spawned
}

#[cfg_attr(not(windows), allow(dead_code))] // the helper side runs on Windows only (main.rs)
/// Waits (≤ 60 s) until `exe` is no longer running.
fn wait_exited(exe: &Path) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !exited(exe) {
        if std::time::Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    true
}

#[cfg_attr(not(windows), allow(dead_code))] // the helper side runs on Windows only (main.rs)
/// The job file must be the one this install writes (`<data dir>/updates/helper/job.json`).
fn job_allowed(job_path: &Path) -> Option<Layout> {
    let l = layout()?;
    let want = std::fs::canonicalize(l.dir.join("helper").join("job.json")).ok()?;
    (std::fs::canonicalize(job_path).ok()? == want).then_some(l)
}

#[cfg_attr(not(windows), allow(dead_code))] // the helper side runs on Windows only (main.rs)
/// `myxterm --apply-update <job.json>` (Windows): waits until the app has exited, runs the job, relaunches if
/// asked. Every failure leaves a notice for the next start. Returns the exit code.
pub fn helper_main(job_path: &Path) -> i32 {
    if myxterm_paths::is_store_build() {
        return 2; // the Store package never replaces its own files (ADR-0012)
    }
    let Some(l) = job_allowed(job_path) else {
        return 2;
    };
    let Some(job) = std::fs::read(job_path)
        .ok()
        .and_then(|t| serde_json::from_slice::<HelperJob>(&t).ok())
    else {
        return 2;
    };
    let fail = |reason: String, code: i32| {
        boot::set_notice(&l, &Notice::SwapFailed { reason });
        code
    };
    if !wait_exited(&job.wait_for) {
        return fail(
            "MyXterm was still running a minute after it quit, so nothing was changed".into(),
            3,
        );
    }
    let now = now_secs();
    match &job.task {
        HelperTask::Install { pairs, from, to } => {
            let plan = match boot::prepare(to, pairs) {
                Ok(p) => p,
                Err(e) => return fail(e.to_string(), 4),
            };
            // apply() leaves its own notice when the swap fails.
            if boot::apply(&l, &job.data, from, to, plan, now, &mut |_| false).is_err() {
                return 5;
            }
        }
        HelperTask::GoBack { why } => {
            let Some(rec) = boot::read_installed(&l) else {
                return fail("there is no previous version to return to".into(), 4);
            };
            if let Err(e) = boot::go_back(&l, &job.data, &rec, *why, now) {
                return fail(format!("returning to {} failed: {e}", rec.from), 5);
            }
            if *why == boot::Back::Rollback {
                mark_rolled_back(&l, &rec.to);
            }
        }
    }
    if job.relaunch {
        let _ = std::process::Command::new(&job.wait_for).spawn();
    }
    0
}

#[cfg_attr(not(windows), allow(dead_code))] // the helper side runs on Windows only (main.rs)
/// `myxterm --install-msi <msi> <sha256> <size> <exe>` (Windows): waits until the app has exited, opens the MSI
/// with writes and deletes locked out, checks size and SHA-256 through that handle, runs
/// `%SystemRoot%\System32\msiexec.exe /i` and keeps the handle until it finishes.
pub fn msi_helper_main(args: &[std::ffi::OsString]) -> i32 {
    if myxterm_paths::is_store_build() {
        return 2; // the Store package never runs an installer (ADR-0012)
    }
    let (Some(msi), Some(sha), Some(size), Some(exe)) =
        (args.first(), args.get(1), args.get(2), args.get(3))
    else {
        return 2;
    };
    let (Some(sha), Some(size)) = (
        sha.to_str().and_then(myxterm_update::metadata::hex32),
        size.to_str().and_then(|s| s.parse::<u64>().ok()),
    ) else {
        return 2;
    };
    let Some(l) = layout() else { return 2 };
    let msi = Path::new(msi);
    let inside = std::fs::canonicalize(msi)
        .ok()
        .zip(std::fs::canonicalize(l.dir.join("staging")).ok())
        .is_some_and(|(m, s)| m.starts_with(s));
    if !inside {
        return 2;
    }
    let fail = |reason: String, code: i32| {
        boot::set_notice(&l, &Notice::SwapFailed { reason });
        code
    };
    if !wait_exited(Path::new(exe)) {
        return fail("MyXterm was still running a minute after it quit".into(), 3);
    }
    run_msi(msi, size, &sha).unwrap_or_else(|e| fail(e, 4))
}

#[cfg(windows)]
fn run_msi(msi: &Path, size: u64, sha: &[u8; 32]) -> Result<i32, String> {
    let mut held = open_read_locked(msi).map_err(|e| e.to_string())?;
    myxterm_update::download::verify_open(&mut held, size, sha).map_err(|e| e.to_string())?;
    let msiexec = crate::platform::system32()
        .map(|s| s.join("msiexec.exe"))
        .ok_or("no System32 folder")?;
    let status = std::process::Command::new(msiexec)
        .arg("/i")
        .arg(msi)
        .status()
        .map_err(|e| e.to_string())?;
    drop(held);
    Ok(status.code().unwrap_or(1))
}

#[cfg_attr(not(windows), allow(dead_code))] // the helper side runs on Windows only (main.rs)
#[cfg(not(windows))]
fn run_msi(_msi: &Path, _size: u64, _sha: &[u8; 32]) -> Result<i32, String> {
    Err("MSI installs are for Windows".into())
}

/// After a rollback: the version is "failed to start here" and its offer goes.
fn mark_rolled_back(l: &Layout, version: &str) {
    let mut st = state::load(&l.state());
    st.decisions.mark_failed(version);
    st.offer = None;
    let _ = state::save(&l.state(), &st);
}

#[cfg(windows)]
fn exited(exe: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    // A running image is open for reading by the loader; opening it with no sharing at all fails until it exits
    // (read access, so this also works for a Program Files install the user can't write).
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(exe)
        .is_ok()
}

#[cfg_attr(not(windows), allow(dead_code))] // the helper side runs on Windows only (main.rs)
#[cfg(not(windows))]
fn exited(_exe: &Path) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// UPD-002 §3: with live sessions, pressing Enter any number of times, from any focus, never restarts.
    /// BUG-064: a running tunnel or transfer alone sends "Restart now" to the sheet, where Enter never restarts.
    #[test]
    fn restart_with_tunnels_or_transfers_running_asks_first() {
        use crate::close_sheet::Sharing;
        let idle = Sharing::default();
        assert!(
            !restart_asks(0, false, &idle),
            "nothing running: restart at once"
        );
        assert!(restart_asks(1, false, &idle));
        assert!(restart_asks(0, true, &idle));
        for work in [
            Sharing {
                tunnels: 1,
                ..Sharing::default()
            },
            Sharing {
                transfers: 1,
                ..Sharing::default()
            },
            Sharing {
                operations: 1,
                ..Sharing::default()
            },
        ] {
            assert!(restart_asks(0, false, &work), "{work:?}");
        }
        // On that sheet Enter never restarts (repeat_enter_on_the_restart_sheet_never_restarts covers every focus).
        assert_eq!(
            sheet_key("enter", SheetButton::RestartNow, true),
            SheetAction::InstallOnQuit
        );
    }

    #[test]
    fn repeat_enter_on_the_restart_sheet_never_restarts() {
        for start in [
            SheetButton::InstallOnQuit,
            SheetButton::RestartNow,
            SheetButton::Cancel,
        ] {
            let mut focus = start;
            for i in 0..200 {
                // Interleave Tab presses so every focus position sees Enter.
                let key = if i % 3 == 2 { "tab" } else { "enter" };
                match sheet_key(key, focus, true) {
                    SheetAction::RestartNow => panic!("restart from {start:?} at step {i}"),
                    SheetAction::Focus(f) => focus = f,
                    SheetAction::InstallOnQuit | SheetAction::Cancel | SheetAction::Nothing => {}
                }
            }
        }
        assert_eq!(
            sheet_key("enter", SheetButton::RestartNow, true),
            SheetAction::InstallOnQuit
        );
    }

    #[test]
    fn restart_needs_tab_then_space_and_is_disabled_by_unsaved_work() {
        let f = match sheet_key("tab", SheetButton::InstallOnQuit, true) {
            SheetAction::Focus(f) => f,
            other => panic!("{other:?}"),
        };
        assert_eq!(f, SheetButton::RestartNow);
        assert_eq!(
            sheet_key("space", f, true),
            SheetAction::RestartNow,
            "floor 2: Tab, Space"
        );
        assert_eq!(sheet_key("escape", f, true), SheetAction::Cancel);
        // Unsaved editor: the restart button is skipped by Tab and Space on it does nothing.
        assert_eq!(
            sheet_key("tab", SheetButton::InstallOnQuit, false),
            SheetAction::Focus(SheetButton::Cancel)
        );
        assert_eq!(
            sheet_key("space", SheetButton::RestartNow, false),
            SheetAction::Nothing
        );
    }

    #[test]
    fn every_restart_sheet_button_is_opaque_so_the_focus_ring_cannot_wash_it_out() {
        use crate::workspace::ButtonKind;
        // Install-on-quit = Primary, restart = Danger (opaque), Cancel = this.
        assert!(crate::workspace::update_view_sheet_cancel() != ButtonKind::Ghost);
    }

    #[test]
    fn indicator_wording_follows_the_spec() {
        assert_eq!(
            Indicator::Available("1.3.0".into()).text(),
            "1.3.0 available"
        );
        assert_eq!(
            Indicator::Ready("1.3.0".into()).text(),
            "1.3.0 installs when you quit"
        );
        assert!(Indicator::Security("1.3.1".into()).warning());
        assert_eq!(
            Indicator::Security("1.3.1".into()).accessible(),
            "Security update 1.3.1 available, high severity"
        );
        assert!(!Indicator::Downloading(42).warning());
        assert_eq!(Indicator::Downloading(42).text(), "Update · 42%");
    }

    #[test]
    fn helper_jobs_round_trip_and_foreign_job_files_are_refused() {
        for task in [
            HelperTask::Install {
                pairs: vec![("D:/MyXterm/myxterm.exe".into(), "D:/s/myxterm.exe".into())],
                from: "1.2.4".into(),
                to: "1.3.0".into(),
            },
            HelperTask::GoBack {
                why: boot::Back::Rollback,
            },
        ] {
            let job = HelperJob {
                layout: "C:/Users/me/AppData/Roaming/MyXterm/updates".into(),
                data: "C:/Users/me/AppData/Roaming/MyXterm".into(),
                task,
                wait_for: "D:/MyXterm/myxterm.exe".into(),
                relaunch: false,
            };
            let back: HelperJob =
                serde_json::from_str(&serde_json::to_string(&job).expect("ser")).expect("de");
            assert_eq!(back, job);
        }
        // Minor 9: only <updates>/helper/job.json is a job; anything else exits before reading it.
        let d = std::env::temp_dir().join(format!("myxterm-job-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).expect("d");
        let elsewhere = d.join("job.json");
        std::fs::write(&elsewhere, "{}").expect("w");
        assert_eq!(helper_main(&elsewhere), 2);
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(helper_main(Path::new("/nonexistent/job.json")), 2);
        assert_eq!(msi_helper_main(&[]), 2);
    }

    /// M8, process level. CI runs this test binary alone under `strace -f -e trace=connect,mkdir` with a fresh HOME
    /// and HTTPS_PROXY set to a closed loopback port (ci.yml, "Zero network before consent"), through the app's real
    /// start-up path (`early_start`, `Updater::new`) and the call the GUI's launch and daily timers make
    /// (`start_check`). The harness fails the job if any connect() happens before the CONSENT-MARKER folder is
    /// created, or none after it ("Turn on" as the positive control).
    #[cfg(feature = "update-checker")]
    #[test]
    #[ignore = "run by the zero-network harness in CI (strace)"]
    fn startup_makes_no_connection_before_consent() {
        let home = std::env::var_os("MYXTERM_ZERO_NET_HOME").expect("run by the harness");
        assert_eq!(std::env::var_os("HOME"), Some(home.clone()), "fresh HOME");
        assert!(matches!(early_start(), Early::Continue(None)));
        let mut u = Updater::new(None);
        u.use_test_anchors();
        assert!(u.unavailable.is_none(), "{:?}", u.unavailable);
        assert!(u.strip, "a fresh profile shows the consent question");
        for _ in 0..3 {
            for trigger in [Trigger::Launch, Trigger::Timer] {
                assert!(
                    u.start_check(trigger).is_none(),
                    "{trigger:?} before consent"
                );
            }
        }
        // Give any stray thread time to act before the marker.
        std::thread::sleep(std::time::Duration::from_secs(3));
        std::fs::create_dir(PathBuf::from(&home).join("CONSENT-MARKER")).expect("marker");
        u.answer(true);
        let rx = u
            .start_check(Trigger::Launch)
            .expect("after Turn on, the launch check runs");
        let out = futures::executor::block_on(rx).expect("outcome");
        assert!(
            matches!(out, myxterm_update::check::Outcome::Failed(_)),
            "the proxy port is closed: {out:?}"
        );
    }
}
