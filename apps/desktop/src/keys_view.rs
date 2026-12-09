//! SSH keys tool tab (SSH-014, SSH-111): the keys in `~/.ssh`, the agent's identities, key generation and the
//! known-hosts manager.
//!
//! Safety (KEY_MANAGER_R1):
//! - Nothing here shows private key material or a passphrase. Passphrase fields are taken out (and wiped) when the form
//!   is submitted or closed. Every string read from a file or an agent is display-safe (`keys::display_safe`).
//! - Listing runs off the UI thread; the agent is contacted only when the user asks (some agents show an unlock window).
//! - Removing known-hosts lines is a deliberate act at the changed-host-key floor (UI_SPEC §5): a confirm card that names
//!   every affected host and fingerprint and the consequence, the last 6 fingerprint characters typed, and not possible
//!   within 5 s of the card opening. `@revoked` and `@cert-authority` lines are listed but never removed here. Nothing
//!   links here from the changed-key card.

use crate::assets::icon;
use crate::secure_input::{Again, SecureInput};
use crate::text_input::{InputEvent, TextInput};
use crate::theme::{c, color, size};
use crate::workspace::{Workspace, plate};
use gpui::{
    App, ClipboardItem, Context, Entity, FocusHandle, Focusable, FontWeight, KeyDownEvent,
    Subscription, Task, UniformListScrollHandle, Window, div, prelude::*, px, uniform_list,
};
use myxterm_ssh::keys::{self, KeyFileEntry, KeyGenRequest, KeyScan, KeyType};
use myxterm_ssh::{AgentListing, AgentSource, HostsView, KnownHostLine, KnownHostsFile};
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// Height of one known-hosts row and of the virtualized list box.
const ROW_H: f32 = 40.0;
const LIST_H: f32 = 360.0;
/// UI_SPEC §5: the removal card can't be confirmed sooner than this after it opened.
const MIN_CONFIRM: Duration = Duration::from_secs(5);
const AGENT_TIMEOUT: Duration = Duration::from_secs(5);

enum Load<T> {
    Loading,
    Ready(T),
    Failed(String),
}

enum AgentState {
    NotAsked,
    Asking,
    Done(Result<Option<AgentListing>, String>),
}

struct GenForm {
    key_type: KeyType,
    name: Entity<TextInput>,
    comment: Entity<TextInput>,
    pass: Entity<SecureInput>,
    again: Entity<SecureInput>,
    no_passphrase: bool,
    busy: bool,
    error: Option<String>,
    /// Focus handles of the form's chips and buttons (its text fields have their own), made on first use.
    stops: RefCell<Vec<(GenStop, FocusHandle)>>,
    _task: Option<Task<()>>,
}

/// One Tab stop of the Generate-key form. The order is explicit ([`gen_tab_order`]): text and secret fields are not
/// GPUI tab stops, and the app's Tab binding is off inside them, so GPUI's window-wide `focus_next` skipped them and
/// Tab did nothing in a field (BUG-077).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum GenStop {
    Type(KeyType),
    Name,
    Comment,
    WithPassphrase,
    NoPassphrase,
    Passphrase,
    Again,
    Cancel,
    Generate,
}

/// The form's Tab order, in visual order: type chips, file name, comment, protection chips, the two passphrase
/// fields (only while a passphrase is chosen), Cancel and Generate (not while a key is being generated). Tab wraps
/// from the last stop to the first.
fn gen_tab_order(no_passphrase: bool, busy: bool) -> Vec<GenStop> {
    let mut v: Vec<GenStop> = KeyType::ALL.iter().map(|&t| GenStop::Type(t)).collect();
    v.extend([
        GenStop::Name,
        GenStop::Comment,
        GenStop::WithPassphrase,
        GenStop::NoPassphrase,
    ]);
    if !no_passphrase {
        v.extend([GenStop::Passphrase, GenStop::Again]);
    }
    if !busy {
        v.extend([GenStop::Cancel, GenStop::Generate]);
    }
    v
}

impl GenForm {
    fn wipe(&self, cx: &mut Context<KeysView>) {
        for f in [&self.pass, &self.again] {
            f.update(cx, |t, cx| t.clear(cx));
        }
    }

    /// The focus handle of `stop`: a field's own, or one the form keeps for a chip or button.
    fn stop_handle(&self, stop: GenStop, cx: &App) -> FocusHandle {
        match stop {
            GenStop::Name => self.name.focus_handle(cx),
            GenStop::Comment => self.comment.focus_handle(cx),
            GenStop::Passphrase => self.pass.focus_handle(cx),
            GenStop::Again => self.again.focus_handle(cx),
            _ => {
                let mut stops = self.stops.borrow_mut();
                if let Some((_, h)) = stops.iter().find(|(s, _)| *s == stop) {
                    return h.clone();
                }
                let h = cx.focus_handle().tab_stop(true);
                stops.push((stop, h.clone()));
                h
            }
        }
    }
}

struct RemoveCard {
    title: String,
    lines: Vec<KnownHostLine>,
    /// What must be typed: the last 6 characters of the first readable fingerprint, else "remove".
    expected: String,
    typed: Entity<TextInput>,
    opened: Instant,
    error: Option<String>,
}

/// Where a public key can be deployed: an open, signed-in SSH pane on the built-in engine (SSH-111).
#[derive(Clone)]
pub struct DeployTarget {
    /// `user@host:port — tab title`, for choosing.
    pub label: String,
    pub prod: bool,
    pub link: myxterm_sshterm::EngineLink,
}

/// A fresh snapshot of the deploy targets (read when the deploy card opens).
pub type TargetSource = std::rc::Rc<dyn Fn(&App) -> Vec<DeployTarget>>;

const DEPLOY_TIMEOUT: Duration = Duration::from_secs(30);

struct DeployCard {
    key_name: String,
    info: keys::KeyInfo,
    /// The exact line that will be sent.
    line: String,
    targets: Vec<DeployTarget>,
    chosen: Option<usize>,
    /// The account read from the chosen pane's connection (its target hop), not from the pane's title.
    account: Option<Result<String, String>>,
    /// PROD: the first press arms, the second sends.
    armed: Option<Instant>,
    busy: bool,
    error: Option<String>,
    _task: Option<Task<()>>,
}

pub struct KeysView {
    targets: TargetSource,
    deploy: Option<DeployCard>,
    focus: FocusHandle,
    key_dir: Option<PathBuf>,
    kh_path: Option<PathBuf>,
    keys: Load<KeyScan>,
    agent: AgentState,
    hosts: Load<Arc<KnownHostsFile>>,
    filter: Entity<TextInput>,
    /// Indices into `hosts.lines` that pass the filter.
    shown: Vec<usize>,
    /// When the filter names one host: that host and the removable lines for it (computed with the filter, off the UI
    /// thread, because hashed lines cost an HMAC each).
    host_lines: Option<(String, u16, Vec<KnownHostLine>)>,
    kh_scroll: UniformListScrollHandle,
    form: Option<GenForm>,
    card: Option<RemoveCard>,
    notice: Option<(bool, String)>,
    _filter_sub: Subscription,
    _keys_task: Option<Task<()>>,
    _hosts_task: Option<Task<()>>,
    _filter_task: Option<Task<()>>,
    _agent_task: Option<Task<()>>,
    _remove_task: Option<Task<()>>,
}

impl Focusable for KeysView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// The known_hosts file this app verifies against: the portable copy in portable mode (ADR-0010), else ~/.ssh's.
fn known_hosts_path() -> Option<PathBuf> {
    myxterm_paths::known_hosts_override().or_else(myxterm_ssh::default_known_hosts)
}

/// Parses a filter that names one host: `host`, `host:port` or `[host]:port`. `None` for patterns and free text.
fn literal_host(q: &str) -> Option<(String, u16)> {
    let q = q.trim();
    if q.is_empty() || q.contains(|c: char| c.is_whitespace() || "*?!,|@".contains(c)) {
        return None;
    }
    if let Some(rest) = q.strip_prefix('[') {
        let (h, p) = rest.split_once("]:")?;
        return Some((h.to_string(), p.parse().ok()?));
    }
    match q.rsplit_once(':') {
        // Exactly one colon: host:port. More colons: an IPv6 address on port 22.
        Some((h, p)) if !h.contains(':') => Some((h.to_string(), p.parse().ok()?)),
        _ => Some((q.to_string(), 22)),
    }
}

type HostLines = Option<(String, u16, Vec<KnownHostLine>)>;

fn host_lines(file: &KnownHostsFile, q: &str) -> HostLines {
    let (h, p) = literal_host(q)?;
    let lines: Vec<KnownHostLine> = file.lines_for_host(&h, p).into_iter().cloned().collect();
    (!lines.is_empty()).then_some((h, p, lines))
}

/// Runs `f`, turning a panic into an error (one bad file costs one message, not the window).
fn guarded<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err("internal error while reading the file".into()))
}

fn filter_lines(file: &KnownHostsFile, q: &str) -> Vec<usize> {
    let q = q.trim();
    if q.is_empty() {
        return (0..file.lines.len()).collect();
    }
    let lit = literal_host(q);
    file.lines
        .iter()
        .enumerate()
        .filter(|(_, l)| {
            l.contains(q)
                || lit.as_ref().is_some_and(|(h, p)| l.matches(h, *p))
                || l.key.as_ref().is_ok_and(|(_, fp)| fp.contains(q))
        })
        .map(|(i, _)| i)
        .collect()
}

fn confirm_text(lines: &[KnownHostLine]) -> String {
    lines
        .iter()
        .find_map(|l| l.key.as_ref().ok())
        .map(|(_, fp)| {
            let n = fp.chars().count();
            fp.chars().skip(n.saturating_sub(6)).collect()
        })
        .unwrap_or_else(|| "remove".to_string())
}

fn hosts_label(h: &HostsView) -> String {
    match h {
        HostsView::Hashed => "hashed entry (name not stored)".into(),
        HostsView::Names(n) => n.join(", "),
    }
}

impl KeysView {
    pub fn new(targets: TargetSource, cx: &mut Context<Self>) -> KeysView {
        let filter = cx.new(|cx| {
            TextInput::new(
                "Filter: host, host:port or fingerprint (hashed entries match the exact host)",
                "",
                cx,
            )
            .mono()
            .first_line_paste()
            .max_len(256)
        });
        let sub = cx.subscribe(&filter, |this: &mut Self, _, _: &InputEvent, cx| {
            this.refilter(cx)
        });
        let mut v = KeysView {
            focus: cx.focus_handle(),
            key_dir: myxterm_ssh::default_ssh_dir(),
            kh_path: known_hosts_path(),
            keys: Load::Loading,
            agent: AgentState::NotAsked,
            hosts: Load::Loading,
            filter,
            shown: Vec::new(),
            host_lines: None,
            kh_scroll: UniformListScrollHandle::new(),
            form: None,
            card: None,
            notice: None,
            _filter_sub: sub,
            _keys_task: None,
            _hosts_task: None,
            _filter_task: None,
            _agent_task: None,
            _remove_task: None,
            targets,
            deploy: None,
        };
        v.reload_keys(cx);
        v.reload_hosts(cx);
        v
    }

    fn reload_keys(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.key_dir.clone() else {
            self.keys = Load::Failed("There is no home directory, so there is no ~/.ssh.".into());
            return;
        };
        self.keys = Load::Loading;
        let scan = cx.background_spawn(async move {
            guarded(|| keys::scan_key_dir(&dir).map_err(|e| e.to_string()))
        });
        self._keys_task = Some(cx.spawn(async move |this, cx| {
            let res = scan.await;
            let _ = this.update(cx, |this, cx| {
                this.keys = match res {
                    Ok(s) => Load::Ready(s),
                    Err(e) => Load::Failed(e),
                };
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn reload_hosts(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.kh_path.clone() else {
            self.hosts =
                Load::Failed("There is no home directory, so there is no known_hosts file.".into());
            return;
        };
        self.hosts = Load::Loading;
        let load = cx.background_spawn(async move {
            guarded(|| KnownHostsFile::load(&path).map_err(|e| e.to_string()))
        });
        self._hosts_task = Some(cx.spawn(async move |this, cx| {
            let res = load.await;
            let _ = this.update(cx, |this, cx| {
                this.hosts = match res {
                    Ok(f) => Load::Ready(Arc::new(f)),
                    Err(e) => Load::Failed(e),
                };
                this.refilter(cx);
            });
        }));
        cx.notify();
    }

    /// Filtering hashes the typed name once per hashed line (HMAC-SHA1): off the UI thread (KEY_MANAGER_R1 S10).
    fn refilter(&mut self, cx: &mut Context<Self>) {
        let Load::Ready(file) = &self.hosts else {
            self.shown.clear();
            self.host_lines = None;
            cx.notify();
            return;
        };
        let file = file.clone();
        let q = self.filter.read(cx).text();
        let work =
            cx.background_spawn(async move { (filter_lines(&file, &q), host_lines(&file, &q)) });
        self._filter_task = Some(cx.spawn(async move |this, cx| {
            let (shown, hl) = work.await;
            let _ = this.update(cx, |this, cx| {
                this.shown = shown;
                this.host_lines = hl;
                cx.notify();
            });
        }));
    }

    fn query_agent(&mut self, cx: &mut Context<Self>) {
        // One query at a time (KEY_MANAGER_R2 S6).
        if matches!(self.agent, AgentState::Asking) {
            return;
        }
        let rt = match myxterm_sshterm::runtime() {
            Ok(rt) => rt,
            Err(e) => {
                self.agent = AgentState::Done(Err(format!("Couldn't start the SSH engine: {e}")));
                cx.notify();
                return;
            }
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let _ = tx.send(myxterm_ssh::agent_identities(&AgentSource::Env, AGENT_TIMEOUT).await);
        });
        self.agent = AgentState::Asking;
        self._agent_task = Some(cx.spawn(async move |this, cx| {
            let res = rx
                .await
                .unwrap_or_else(|_| Err("the agent query stopped".into()));
            let _ = this.update(cx, |this, cx| {
                this.agent = AgentState::Done(res);
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn in_agent(&self, sha256: &str) -> bool {
        matches!(&self.agent, AgentState::Done(Ok(Some(l))) if l.identities.iter().any(|k| k.info.sha256 == sha256))
    }

    // ---- generation ----------------------------------------------------------------------------------------------

    fn open_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let kt = KeyType::default();
        let field = |placeholder: &str, value: &str, max: usize, cx: &mut Context<Self>| {
            let (p, v) = (placeholder.to_string(), value.to_string());
            cx.new(move |cx| {
                TextInput::new(&p, &v, cx)
                    .mono()
                    .first_line_paste()
                    .max_len(max)
            })
        };
        // Passphrase fields: wiped fixed buffers, never a `String` (BUG-074).
        let secret = |placeholder: &'static str, cx: &mut Context<Self>| {
            cx.new(move |cx| SecureInput::new(placeholder, cx))
        };
        let name = field("file name in ~/.ssh", self.free_name(kt).as_str(), 64, cx);
        let form = GenForm {
            key_type: kt,
            name,
            comment: field(
                "comment, e.g. you@laptop (optional)",
                "",
                keys::MAX_COMMENT_CHARS,
                cx,
            ),
            pass: secret("passphrase (at least 5 characters)", cx),
            again: secret("再次输入", cx),
            no_passphrase: false,
            busy: false,
            error: None,
            stops: RefCell::default(),
            _task: None,
        };
        if let Some(old) = self.form.take() {
            old.wipe(cx);
        }
        window.focus(&form.name.focus_handle(cx), cx);
        self.form = Some(form);
        self.notice = None;
        cx.notify();
    }

    /// The type's default name, or `name_2`, `name_3` … if taken (existing keys are never overwritten).
    fn free_name(&self, kt: KeyType) -> String {
        let base = kt.default_file_name();
        let Some(dir) = &self.key_dir else {
            return base.into();
        };
        let taken = |n: &str| {
            let (a, b) = keys::key_paths(dir, n);
            a.exists() || b.exists()
        };
        if !taken(base) {
            return base.into();
        }
        (2..100)
            .map(|i| format!("{base}_{i}"))
            .find(|n| !taken(n))
            .unwrap_or_else(|| base.into())
    }

    fn set_type(&mut self, kt: KeyType, cx: &mut Context<Self>) {
        let suggested = self.free_name(kt);
        let Some(f) = self.form.as_mut() else { return };
        if f.busy {
            return;
        }
        // Follow the type's default name unless the user typed their own.
        let current = f.name.read(cx).text();
        let was_default = KeyType::ALL.iter().any(|t| {
            current == t.default_file_name()
                || current.starts_with(&format!("{}_", t.default_file_name()))
        });
        f.key_type = kt;
        if was_default {
            f.name.update(cx, |t, cx| t.set_text(&suggested, cx));
        }
        cx.notify();
    }

    fn close_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(f) = self.form.take() {
            f.wipe(cx);
        }
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn submit_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dir) = self.key_dir.clone() else {
            return;
        };
        let Some(f) = self.form.as_mut() else { return };
        if f.busy {
            return;
        }
        // The second entry is compared and counted inside the fields; the passphrase leaves only as the zeroizing
        // string the generator takes.
        // The shared "type it again" rule (BUG-088): not empty, the same value, no input method composing.
        let verdict = f.pass.read(cx).check_again(f.again.read(cx));
        let pass_chars = f.pass.read(cx).char_count();
        let pass: Zeroizing<String> = f.pass.update(cx, |t, cx| t.take_zeroizing(cx));
        f.again.update(cx, |t, cx| t.clear(cx));
        let name = f.name.read(cx).text().trim().to_string();
        let comment = f.comment.read(cx).text();
        let fail = |f: &mut GenForm, msg: String, cx: &mut Context<Self>| {
            f.error = Some(msg);
            cx.notify();
        };
        if let Err(e) = keys::validate_key_name(&name) {
            window.focus(&f.name.focus_handle(cx), cx);
            return fail(f, e, cx);
        }
        if let Err(e) = keys::validate_comment(&comment) {
            return fail(f, e, cx);
        }
        let passphrase = if f.no_passphrase {
            None
        } else {
            if let Err(why) = verdict {
                window.focus(&f.pass.focus_handle(cx), cx);
                return fail(f, passphrase_refused(why).into(), cx);
            }
            if pass_chars < keys::MIN_PASSPHRASE_CHARS {
                window.focus(&f.pass.focus_handle(cx), cx);
                return fail(
                    f,
                    format!("Use at least {} characters.", keys::MIN_PASSPHRASE_CHARS),
                    cx,
                );
            }
            Some(pass)
        };
        let req = KeyGenRequest {
            key_type: f.key_type,
            dir,
            name,
            comment,
            passphrase,
        };
        f.busy = true;
        f.error = None;
        // RSA takes seconds: generated on a background thread; the request (and its passphrase) is dropped there.
        let work = cx.background_spawn(async move { keys::generate_key(&req) });
        f._task = Some(cx.spawn_in(window, async move |this, cx| {
            let res = work.await;
            let _ = this.update_in(cx, |this, window, cx| match res {
                Ok(g) => {
                    this.notice = Some((
                        true,
                        format!(
                            "Created {} ({}{}). Fingerprint {}. Public key: {}.",
                            g.private_path.display(),
                            g.info.kind,
                            if g.encrypted {
                                ", passphrase-protected"
                            } else {
                                ", no passphrase"
                            },
                            g.info.sha256,
                            g.public_path.display()
                        ),
                    ));
                    // Refocus only if the user is still here: a finished background job never moves focus
                    // (KEY_MANAGER_R2 M4).
                    let here = this.focus.contains_focused(window, cx);
                    if let Some(f) = this.form.take() {
                        f.wipe(cx);
                    }
                    if here {
                        window.focus(&this.focus, cx);
                    }
                    this.reload_keys(cx);
                }
                Err(e) => {
                    if let Some(f) = this.form.as_mut() {
                        f.busy = false;
                        f.error = Some(e);
                    }
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn on_form_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = self.form.as_ref() else { return };
        // Enter submits only from a text field: on a focused button GPUI clicks on key-up, and the key-down must not
        // also submit (KEY_MANAGER_R2 M2).
        let in_field = [
            f.name.focus_handle(cx),
            f.comment.focus_handle(cx),
            f.pass.focus_handle(cx),
            f.again.focus_handle(cx),
        ]
        .iter()
        .any(|h| h.is_focused(window));
        let m = &ev.keystroke.modifiers;
        match ev.keystroke.key.as_str() {
            // A running generation can't be stopped half-way; the form stays until it ends (R2 S1).
            "escape" if f.busy => {}
            "escape" => self.close_form(window, cx),
            "enter" if in_field => self.submit_form(window, cx),
            // Inside a field the app's Tab binding is off, so the key arrives here (BUG-077).
            "tab" if !(m.control || m.alt || m.platform) => {
                self.move_form_focus(!m.shift, window, cx)
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    /// Tab (`forward`) / Shift+Tab: the next stop of [`gen_tab_order`], wrapping within the form (BUG-077).
    fn move_form_focus(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = self.form.as_ref() else { return };
        let order = gen_tab_order(f.no_passphrase, f.busy);
        let at = order
            .iter()
            .position(|s| f.stop_handle(*s, cx).is_focused(window));
        let Some(next) = crate::session_editor::step(order.len(), at, forward).map(|i| order[i])
        else {
            return;
        };
        window.focus(&f.stop_handle(next, cx), cx);
    }

    // ---- known-hosts removal -------------------------------------------------------------------------------------

    fn open_card(
        &mut self,
        title: String,
        lines: Vec<KnownHostLine>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if lines.is_empty() {
            return;
        }
        let typed = cx.new(|cx| {
            TextInput::new("type the characters shown", "", cx)
                .mono()
                .max_len(16)
        });
        window.focus(&typed.focus_handle(cx), cx);
        self.card = Some(RemoveCard {
            title,
            expected: confirm_text(&lines),
            lines,
            typed,
            opened: Instant::now(),
            error: None,
        });
        self.notice = None;
        cx.notify();
    }

    fn close_card(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.card = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn confirm_card(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.kh_path.clone() else {
            return;
        };
        let Some(card) = self.card.as_mut() else {
            return;
        };
        if card.opened.elapsed() < MIN_CONFIRM {
            card.error =
                Some("Read the card first: removal is possible 5 seconds after it opens.".into());
            cx.notify();
            return;
        }
        if card.typed.read(cx).text().trim() != card.expected {
            card.error = Some(format!("Type {} to confirm.", card.expected));
            cx.notify();
            return;
        }
        let refs: Vec<_> = card.lines.iter().map(|l| l.removal()).collect();
        let work = cx.background_spawn(async move { myxterm_ssh::remove_lines(&path, &refs) });
        self.card = None;
        window.focus(&self.focus, cx);
        self._remove_task = Some(cx.spawn(async move |this, cx| {
            let res = work.await;
            let _ = this.update(cx, |this, cx| {
                this.notice = Some(match res {
                    Ok(n) => (
                        true,
                        format!(
                            "Removed {n} line{}; the previous file is kept next to it with .old added to its name. A host with no other entry left is offered as a first use on its next connection.",
                            if n == 1 { "" } else { "s" }
                        ),
                    ),
                    Err(e) => (false, format!("Removal failed: {e}")),
                });
                this.reload_hosts(cx);
            });
        }));
        cx.notify();
    }

    fn on_card_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev.keystroke.key.as_str() {
            "escape" => self.close_card(window, cx),
            // UI_SPEC §5: a plain Enter never confirms a removal; the button does.
            "enter" => {}
            _ => return,
        }
        cx.stop_propagation();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.form.is_some() || self.card.is_some() || self.deploy.is_some() {
            return;
        }
        // Page shortcuts when the page itself has focus (not a field): G = generate, A = query agent, F = filter.
        if !self.focus.is_focused(window) || ev.keystroke.modifiers.modified() {
            return;
        }
        match ev.keystroke.key.as_str() {
            "g" => self.open_form(window, cx),
            "a" => self.query_agent(cx),
            "f" => window.focus(&self.filter.focus_handle(cx), cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    // ---- deploy ----------------------------------------------------------------------------------------------------

    fn open_deploy(
        &mut self,
        key_name: String,
        info: keys::KeyInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let targets = (self.targets)(cx);
        let line = myxterm_ssh::deploy::deploy_line(&info);
        let mut card = DeployCard {
            key_name,
            info,
            line,
            targets,
            chosen: None,
            account: None,
            armed: None,
            busy: false,
            error: None,
            _task: None,
        };
        // One open SSH pane: preselected (its account is still shown and confirmed before sending).
        if card.targets.len() == 1 {
            card.chosen = Some(0);
            card.account = Some(card.targets[0].link.deploy_target());
        }
        self.deploy = Some(card);
        self.notice = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn choose_target(&mut self, i: usize, cx: &mut Context<Self>) {
        let Some(d) = self.deploy.as_mut() else {
            return;
        };
        if d.busy {
            return;
        }
        let Some(t) = d.targets.get(i) else { return };
        d.account = Some(t.link.deploy_target());
        d.chosen = Some(i);
        d.armed = None;
        d.error = None;
        cx.notify();
    }

    fn close_deploy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.deploy.as_ref().is_some_and(|d| d.busy) {
            return;
        }
        self.deploy = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn confirm_deploy(&mut self, cx: &mut Context<Self>) {
        let Some(d) = self.deploy.as_mut() else {
            return;
        };
        if d.busy {
            return;
        }
        let Some(t) = d.chosen.and_then(|i| d.targets.get(i)).cloned() else {
            d.error = Some("Choose the SSH tab whose host gets the key.".into());
            cx.notify();
            return;
        };
        let account = match &d.account {
            Some(Ok(a)) => a.clone(),
            Some(Err(e)) => {
                d.error = Some(format!("That tab's connection can't be used: {e}"));
                cx.notify();
                return;
            }
            None => return,
        };
        // PROD: a second, separate press at least a second later (a double-click is not two decisions, R3 S4).
        if t.prod
            && d.armed
                .is_none_or(|at| at.elapsed() < Duration::from_secs(1))
        {
            d.armed.get_or_insert_with(Instant::now);
            d.error = Some(format!(
                "{account} is PROD. Press \u{201c}Add key to PROD\u{201d} once more to add the key there."
            ));
            cx.notify();
            return;
        }
        d.busy = true;
        d.error = None;
        let fp = d.info.sha256.clone();
        let work = t.link.deploy_key(d.info.clone(), account, DEPLOY_TIMEOUT);
        d._task = Some(cx.spawn(async move |this, cx| {
            let res = work.await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok((outcome, target)) => {
                        this.notice = Some((
                            true,
                            match outcome {
                                myxterm_ssh::deploy::DeployOutcome::Added => format!(
                                    "Added {fp} to ~/.ssh/authorized_keys of {target}. Test it by opening a new connection with this key (the server may read keys from another file)."
                                ),
                                myxterm_ssh::deploy::DeployOutcome::AlreadyPresent => {
                                    format!("{target} already has an active line with {fp} in ~/.ssh/authorized_keys; nothing was changed.")
                                }
                            },
                        ));
                        this.deploy = None;
                    }
                    Err(e) => {
                        if let Some(d) = this.deploy.as_mut() {
                            d.busy = false;
                            d.armed = None;
                            d.error = Some(format!("Not deployed: {e}"));
                        }
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn on_deploy_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev.keystroke.key.as_str() {
            "escape" => self.close_deploy(window, cx),
            // Sending a key to a host is a button press, never a stray Enter.
            "enter" => {}
            _ => return,
        }
        cx.stop_propagation();
    }

    fn deploy_view(&self, d: &DeployCard, cx: &mut Context<Self>) -> gpui::AnyElement {
        let mut targets = div().flex().flex_col().gap_1();
        for (i, t) in d.targets.iter().enumerate() {
            let on = d.chosen == Some(i);
            targets = targets.child(
                crate::workspace::focusable(div().id(("deploy-target", i)))
                    .min_h(px(28.0))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(px(size::R_MD))
                    .cursor_pointer()
                    .border_1()
                    .border_color(c(if on {
                        color::ACCENT
                    } else {
                        color::SEPARATOR_STRONG
                    }))
                    .when(on, |d| d.bg(c(color::SELECTED)))
                    .hover(|s| s.bg(c(color::HOVER)))
                    .when(t.prod, |d| {
                        d.child(plate("PROD".into(), color::PROD, false))
                    })
                    .child(div().min_w_0().truncate().child(t.label.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| this.choose_target(i, cx))),
            );
        }
        let account = match &d.account {
            None => None,
            Some(Ok(a)) => Some((
                format!("The key will be added for {a} (read from that tab's connection)."),
                color::TEXT,
            )),
            Some(Err(e)) => Some((
                format!("That tab's connection can't be used: {e}"),
                color::WARN,
            )),
        };
        div()
            .on_key_down(cx.listener(Self::on_deploy_key))
            .p_4()
            .rounded(px(8.0))
            .bg(c(color::RAISED))
            .border_1()
            .border_color(c(color::BORDER))
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_size(px(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c(color::TEXT))
                    .child(format!("Deploy the public key \u{201c}{}\u{201d}", d.key_name)),
            )
            .child(div().text_color(c(color::TEXT_SECONDARY)).child(format!(
                "{} · {}",
                d.info.kind, d.info.sha256
            )))
            .child(div().text_color(c(color::TEXT_SECONDARY)).child("This exact line is appended to ~/.ssh/authorized_keys on the host (nothing else in the file changes; a key that is already there is left alone):"))
            .child(
                div()
                    .font_family(crate::theme::MONO_FONT)
                    .text_size(px(size::CAPTION))
                    .text_color(c(color::TEXT_TERTIARY))
                    .child(d.line.clone()),
            )
            .map(|el| {
                if d.targets.is_empty() {
                    el.child(Self::message(
                        "Open an SSH tab to the host first (built-in SSH engine): the key is sent over that tab's connection, with no second sign-in. Tabs that use the system ssh are not supported yet.".into(),
                        color::TEXT_SECONDARY,
                    ))
                } else {
                    el.child(div().text_color(c(color::TEXT_SECONDARY)).child("Send it over the connection of:"))
                        .child(targets)
                }
            })
            .when_some(account, |el, (t, col)| el.child(div().text_color(c(col)).child(t)))
            .child(
                div()
                    .text_size(px(size::CAPTION))
                    .text_color(c(color::TEXT_TERTIARY))
                    .child("Needs a POSIX sh on the host: network devices and Windows servers are not supported."),
            )
            .when_some(d.error.clone(), |el, e| el.child(div().text_color(c(color::ERROR)).child(e)))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .when(!d.busy, |el| {
                        el.child(
                            Workspace::button("deploy-cancel", "", "取消", false)
                                .on_click(cx.listener(|this, _, window, cx| this.close_deploy(window, cx))),
                        )
                    })
                    .child(if d.busy {
                        Workspace::button("deploy-busy", "clock", "正在添加…", true).into_any_element()
                    } else {
                        Workspace::button(
                            "deploy-go",
                            "upload",
                            if d.armed.is_some() { "向 PROD 添加密钥" } else { "添加密钥" },
                            true,
                        )
                            .on_click(cx.listener(|this, _, _, cx| this.confirm_deploy(cx)))
                            .into_any_element()
                    }),
            )
            .into_any_element()
    }

    // ---- rendering -----------------------------------------------------------------------------------------------

    fn section_title(text: &'static str, sub: String) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .text_size(px(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c(color::TEXT))
                    .child(text),
            )
            .child(
                div()
                    .text_size(px(size::UI_SECONDARY))
                    .text_color(c(color::TEXT_TERTIARY))
                    .child(sub),
            )
    }

    fn panel() -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .rounded(px(8.0))
            .border_1()
            .border_color(c(color::SEPARATOR))
            .overflow_hidden()
    }

    fn message(text: String, col: u32) -> gpui::Div {
        div()
            .px_3()
            .py_2()
            .rounded(px(6.0))
            .bg(c(color::SURFACE))
            .text_color(c(col))
            .child(text)
    }

    fn key_row(&self, i: usize, e: &KeyFileEntry, cx: &mut Context<Self>) -> gpui::AnyElement {
        let mut tags: Vec<gpui::AnyElement> = Vec::new();
        match e.encrypted {
            Some(true) => {
                tags.push(plate("PASSPHRASE".into(), color::OK, false).into_any_element())
            }
            Some(false) if e.private_path.is_some() => {
                tags.push(plate("无口令".into(), color::WARN, false).into_any_element())
            }
            _ => {}
        }
        if e.private_path.is_none() {
            tags.push(plate("仅公钥".into(), color::TEXT_SECONDARY, false).into_any_element());
        }
        if let Some(fmt) = e.format.filter(|f| *f != keys::KeyFormat::OpenSsh) {
            tags.push(
                plate(fmt.label().to_uppercase(), color::TEXT_SECONDARY, false).into_any_element(),
            );
        }
        if e.certificate.is_some() {
            tags.push(plate("CERT".into(), color::ACCENT, false).into_any_element());
        }
        if e.key.as_ref().is_some_and(|k| self.in_agent(&k.sha256)) {
            tags.push(plate("在代理中".into(), color::ACCENT, false).into_any_element());
        }
        let (line1, line2) = match &e.key {
            Some(k) => (
                format!(
                    "{}{}{}",
                    k.kind,
                    k.bits.map(|b| format!(" · {b} bits")).unwrap_or_default(),
                    if k.comment.is_empty() {
                        String::new()
                    } else {
                        format!(" · {}", k.comment)
                    }
                ),
                format!("{}   {}", k.sha256, k.md5),
            ),
            None => (
                "public key unknown (no .pub file, and the key file does not carry it)".into(),
                String::new(),
            ),
        };
        let cert_line = e.certificate.as_ref().map(|ct| {
            let until = if ct.valid_before == u64::MAX {
                "no expiry".to_string()
            } else {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let when =
                    jiff::Timestamp::from_second(ct.valid_before.min(i64::MAX as u64) as i64)
                        .map(|t| t.strftime("%Y-%m-%d %H:%M UTC").to_string())
                        .unwrap_or_else(|_| ct.valid_before.to_string());
                if ct.valid_before <= now {
                    format!("EXPIRED {when}")
                } else {
                    format!("valid until {when}")
                }
            };
            format!(
                "certificate \u{201c}{}\u{201d} for {} · {until}",
                ct.key_id,
                if ct.principals.is_empty() {
                    "any principal".to_string()
                } else {
                    ct.principals.join(", ")
                }
            )
        });
        // Deploy only a key whose private file is here and agrees with its .pub (KEY_MANAGER_R1 B4, R2 M3).
        let deployable = e
            .key
            .as_ref()
            .filter(|_| e.private_path.is_some() && e.key_from_private && !e.public_conflict)
            .map(|k| (e.name.clone(), k.clone()));
        let public = e.key.as_ref().filter(|_| !e.public_conflict).map(|k| {
            if k.comment.is_empty() {
                k.openssh_public()
            } else {
                format!("{} {}", k.openssh_public(), k.comment)
            }
        });
        div()
            .id(("key", i))
            .px_3()
            .py_2()
            .flex()
            .items_start()
            .gap_3()
            .bg(c(color::SURFACE))
            .when(i > 0, |d| d.border_t_1().border_color(c(color::SEPARATOR)))
            .child(div().pt_1().child(icon("key", 16.0, color::TEXT_SECONDARY)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(div().text_color(c(color::TEXT)).child(e.name.clone()))
                            .children(tags),
                    )
                    .child(
                        div()
                            .text_size(px(size::CAPTION))
                            .text_color(c(color::TEXT_SECONDARY))
                            .child(line1),
                    )
                    .when(!line2.is_empty(), |d| {
                        d.child(
                            div()
                                .font_family(crate::theme::MONO_FONT)
                                .text_size(px(size::CAPTION))
                                .text_color(c(color::TEXT_TERTIARY))
                                .child(line2),
                        )
                    })
                    .when_some(cert_line, |d, t| {
                        d.child(
                            div()
                                .text_size(px(size::CAPTION))
                                .text_color(c(if t.contains("EXPIRED") {
                                    color::WARN
                                } else {
                                    color::TEXT_TERTIARY
                                }))
                                .child(t),
                        )
                    })
                    .children(e.problems.iter().map(|p| {
                        div()
                            .text_size(px(size::CAPTION))
                            .text_color(c(color::WARN))
                            .child(p.clone())
                    })),
            )
            .when_some(deployable, |d, (name, info)| {
                d.child(
                    Workspace::button("key-deploy", "upload", "部署…", false)
                        .id(("deploy", i))
                        .h(px(28.0))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_deploy(name.clone(), info.clone(), window, cx)
                        })),
                )
            })
            .when_some(public, |d, text| {
                d.child(
                    Workspace::button("key-copy", "copy", "复制公钥", false)
                        .id(("copy", i))
                        .h(px(28.0))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                            this.notice = Some((true, "已复制公钥。".into()));
                            cx.notify();
                        })),
                )
            })
            .into_any_element()
    }

    fn keys_section(&self, cx: &mut Context<Self>) -> gpui::Div {
        let dir = self
            .key_dir
            .as_ref()
            .map(|d| d.display().to_string())
            .unwrap_or_else(|| "~/.ssh".into());
        let mut s = div().flex().flex_col().gap_2().child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(div().flex_1().min_w_0().child(Self::section_title(
                    "密钥",
                    format!("Key files in {dir}. Private keys are never shown or copied."),
                )))
                .child(
                    Workspace::button("keys-reload", "refresh", "重新加载", false)
                        .on_click(cx.listener(|this, _, _, cx| this.reload_keys(cx))),
                ),
        );
        s = match &self.keys {
            Load::Loading => s.child(Self::message(
                "正在读取密钥文件…".into(),
                color::TEXT_SECONDARY,
            )),
            Load::Failed(e) => s.child(Self::message(
                format!("Couldn't read {dir}: {e}"),
                color::WARN,
            )),
            Load::Ready(scan) if scan.entries.is_empty() => s.child(Self::message(
                "尚无 SSH 密钥。按 G 生成，将以常用文件名写入 ~/.ssh。".into(),
                color::TEXT_SECONDARY,
            )),
            Load::Ready(scan) => {
                let mut list = Self::panel();
                for (i, e) in scan.entries.iter().enumerate() {
                    list = list.child(self.key_row(i, e, cx));
                }
                s.child(list).when(scan.truncated, |d| {
                    d.child(Self::message(
                        format!(
                            "Only the first {} files of {dir} were looked at.",
                            keys::MAX_SCAN_ENTRIES
                        ),
                        color::WARN,
                    ))
                })
            }
        };
        s
    }

    fn agent_section(&self, cx: &mut Context<Self>) -> gpui::Div {
        let label = match self.agent {
            AgentState::NotAsked => "查询代理",
            _ => "重新查询",
        };
        let mut s = div().flex().flex_col().gap_2().child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(div().flex_1().min_w_0().child(Self::section_title(
                    "代理",
                    "Keys held by your SSH agent (SSH_AUTH_SOCK; on Windows the OpenSSH agent or Pageant). Asked only when you click: some agents show an unlock window.".into(),
                )))
                .child(
                    Workspace::button("agent-ask", "plug", label, false)
                        .on_click(cx.listener(|this, _, _, cx| this.query_agent(cx))),
                ),
        );
        s = match &self.agent {
            AgentState::NotAsked => s,
            AgentState::Asking => s.child(Self::message(
                "Asking the agent…".into(),
                color::TEXT_SECONDARY,
            )),
            AgentState::Done(Err(e)) => s.child(Self::message(
                format!("The agent didn't answer: {e}"),
                color::WARN,
            )),
            AgentState::Done(Ok(None)) => s.child(Self::message(
                "No agent is running (SSH_AUTH_SOCK is not set or nothing answers).".into(),
                color::TEXT_SECONDARY,
            )),
            AgentState::Done(Ok(Some(l))) if l.identities.is_empty() => s.child(Self::message(
                format!("The agent ({}) holds no keys.", l.agent),
                color::TEXT_SECONDARY,
            )),
            AgentState::Done(Ok(Some(l))) => {
                let mut list = Self::panel();
                for (i, k) in l.identities.iter().enumerate() {
                    list = list.child(
                        div()
                            .id(("agent", i))
                            .px_3()
                            .py_2()
                            .flex()
                            .flex_col()
                            .bg(c(color::SURFACE))
                            .when(i > 0, |d| d.border_t_1().border_color(c(color::SEPARATOR)))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().text_color(c(color::TEXT)).child(format!(
                                            "{}{}",
                                            k.info.kind,
                                            k.info
                                                .bits
                                                .map(|b| format!(" · {b} bits"))
                                                .unwrap_or_default()
                                        )))
                                    .when(k.certificate, |d| {
                                        d.child(plate("CERT".into(), color::ACCENT, false))
                                    })
                                    .child(
                                        div()
                                            .text_size(px(size::CAPTION))
                                            .text_color(c(color::TEXT_SECONDARY))
                                            .child(k.info.comment.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .font_family(crate::theme::MONO_FONT)
                                    .text_size(px(size::CAPTION))
                                    .text_color(c(color::TEXT_TERTIARY))
                                    .child(k.info.sha256.clone()),
                            ),
                    );
                }
                s.child(Self::message(
                    format!("{} answered.", l.agent),
                    color::TEXT_SECONDARY,
                ))
                .child(list)
                .when(l.truncated, |d| {
                    d.child(Self::message(
                        format!(
                            "Only the first {} keys are listed.",
                            keys::MAX_AGENT_IDENTITIES
                        ),
                        color::WARN,
                    ))
                })
            }
        };
        s
    }

    fn host_rows(
        &mut self,
        range: std::ops::Range<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        let Load::Ready(file) = &self.hosts else {
            return Vec::new();
        };
        let file = file.clone();
        range
            .filter_map(|r| {
                let idx = *self.shown.get(r)?;
                let l = file.lines.get(idx)?.clone();
                let (alg, fp) = match &l.key {
                    Ok((a, f)) => (a.clone(), f.clone()),
                    Err(e) => ("unreadable key".into(), e.clone()),
                };
                let removable = l.removable.is_ok();
                let reason = l.removable.err().unwrap_or("");
                let title = format!("Remove line {} of known_hosts", l.line);
                Some(
                    div()
                        .id(("kh", r))
                        .h(px(ROW_H))
                        .w_full()
                        .px_3()
                        .flex()
                        .items_center()
                        .gap_3()
                        .bg(c(color::SURFACE))
                        .border_b_1()
                        .border_color(c(color::SEPARATOR))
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
                                        .min_w_0()
                                        .when_some(l.marker, |d, m| {
                                            d.child(plate(m.to_uppercase(), color::WARN, false))
                                        })
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_color(c(
                                                    if matches!(l.hosts, HostsView::Hashed) {
                                                        color::TEXT_SECONDARY
                                                    } else {
                                                        color::TEXT
                                                    },
                                                ))
                                                .child(hosts_label(&l.hosts)),
                                        ),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .font_family(crate::theme::MONO_FONT)
                                        .text_size(px(size::CAPTION))
                                        .text_color(c(color::TEXT_TERTIARY))
                                        .child(format!("line {} · {alg} · {fp}", l.line)),
                                ),
                        )
                        .map(|d| {
                            if removable {
                                d.child(
                                    Workspace::button("kh-remove", "trash", "Remove…", false)
                                        .id(("kh-rm", r))
                                        .h(px(28.0))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_card(
                                                title.clone(),
                                                vec![l.clone()],
                                                window,
                                                cx,
                                            )
                                        })),
                                )
                            } else {
                                d.child(
                                    div()
                                        .flex_none()
                                        .text_size(px(size::CAPTION))
                                        .text_color(c(color::TEXT_TERTIARY))
                                        .child(reason),
                                )
                            }
                        })
                        .into_any_element(),
                )
            })
            .collect()
    }

    fn hosts_section(&self, window: &mut Window, cx: &mut Context<Self>) -> gpui::Div {
        let path = self
            .kh_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "known_hosts".into());
        let mut s = div().flex().flex_col().gap_2().child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(div().flex_1().min_w_0().child(Self::section_title(
                    "已知主机",
                    format!("Host keys MyXterm checks against, from {path}. A changed key is always refused when connecting; nothing here replaces a key."),
                )))
                .child(
                    Workspace::button("kh-reload", "refresh", "重新加载", false)
                        .on_click(cx.listener(|this, _, _, cx| this.reload_hosts(cx))),
                ),
        );
        let focused = self.filter.focus_handle(cx).is_focused(window);
        s = s.child(crate::text_input::field_box(
            div()
                .h(px(30.0))
                .px_2()
                .flex()
                .items_center()
                .child(self.filter.clone()),
            focused,
            true,
        ));
        s = match &self.hosts {
            Load::Loading => s.child(Self::message(
                "正在读取 known_hosts…".into(),
                color::TEXT_SECONDARY,
            )),
            Load::Failed(e) => s.child(Self::message(
                format!("Couldn't read {path}: {e}"),
                color::WARN,
            )),
            Load::Ready(f) if f.lines.is_empty() => s.child(Self::message(
                "尚无已知主机。首次连接时选择“信任并保存”即可添加。".into(),
                color::TEXT_SECONDARY,
            )),
            Load::Ready(f) => {
                let host_action = self.host_lines.clone();
                let count = format!(
                    "{} of {} entries{}",
                    self.shown.len(),
                    f.lines.len(),
                    if f.skipped.is_empty() {
                        String::new()
                    } else {
                        format!(" · {} unreadable lines skipped", f.skipped.len())
                    }
                );
                s = s.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(size::CAPTION))
                                .text_color(c(color::TEXT_TERTIARY))
                                .child(count),
                        )
                        .when_some(host_action, |d, (h, p, lines)| {
                            let name = myxterm_ssh::lookup_name(&h, p);
                            let label = format!(
                                "Remove host {name} ({} line{})…",
                                lines.len(),
                                if lines.len() == 1 { "" } else { "s" }
                            );
                            d.child(
                                Workspace::button_kind(
                                    "kh-remove-host",
                                    "trash",
                                    label,
                                    crate::workspace::ButtonKind::Danger,
                                )
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.open_card(
                                            format!("Remove every entry for {name}"),
                                            lines.clone(),
                                            window,
                                            cx,
                                        )
                                    },
                                )),
                            )
                        }),
                );
                if self.shown.is_empty() {
                    s.child(Self::message("没有匹配项。".into(), color::TEXT_SECONDARY))
                } else {
                    let rows = self.shown.len();
                    s.child(
                        Self::panel()
                            .h(px(LIST_H.min(rows as f32 * ROW_H + 2.0)))
                            .child(
                                uniform_list(
                                    "known-hosts",
                                    rows,
                                    cx.processor(|this: &mut Self, range, _window, cx| {
                                        this.host_rows(range, cx)
                                    }),
                                )
                                .track_scroll(&self.kh_scroll)
                                .size_full(),
                            ),
                    )
                }
            }
        };
        s
    }

    fn form_view(
        &self,
        f: &GenForm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let row = |label: &'static str, control: gpui::AnyElement| {
            div()
                .flex()
                .items_center()
                .gap_3()
                .min_h(px(32.0))
                .child(
                    div()
                        .w(px(150.0))
                        .flex_none()
                        .text_color(c(color::TEXT_SECONDARY))
                        .child(label),
                )
                .child(div().flex_1().min_w_0().child(control))
        };
        let input = |e: &Entity<TextInput>, window: &mut Window, cx: &mut Context<Self>| {
            let focused = e.focus_handle(cx).is_focused(window);
            crate::text_input::field_box(
                div()
                    .h(px(30.0))
                    .px_2()
                    .flex()
                    .items_center()
                    .child(e.clone()),
                focused,
                true,
            )
            .into_any_element()
        };
        // Every chip and button has the form's own stop handle, so Tab follows `gen_tab_order` (BUG-077).
        let chip = |id: &'static str, text: &'static str, on: bool, stop: GenStop| {
            crate::workspace::focusable(div().id(id))
                .track_focus(&f.stop_handle(stop, cx))
                .h(px(26.0))
                .px_2()
                .flex()
                .items_center()
                .rounded(px(size::R_MD))
                .cursor_pointer()
                .border_1()
                .border_color(c(if on {
                    color::ACCENT
                } else {
                    color::SEPARATOR_STRONG
                }))
                .when(on, |d| d.bg(c(color::SELECTED)))
                .hover(|s| s.bg(c(color::HOVER)))
                .child(text)
        };
        let mut types = div().flex().flex_wrap().gap_2();
        for kt in KeyType::ALL {
            types = types.child(
                chip(kt.label(), kt.label(), f.key_type == kt, GenStop::Type(kt))
                    .on_click(cx.listener(move |this, _, _, cx| this.set_type(kt, cx))),
            );
        }
        let no_pass = f.no_passphrase;
        let pass_mode = div()
            .flex()
            .gap_2()
            .child(
                chip("pp-yes", "口令（推荐）", !no_pass, GenStop::WithPassphrase).on_click(
                    cx.listener(|this, _, _, cx| {
                        if let Some(f) = this.form.as_mut() {
                            f.no_passphrase = false;
                        }
                        cx.notify();
                    }),
                ),
            )
            .child(
                chip("pp-no", "无私钥口令", no_pass, GenStop::NoPassphrase).on_click(cx.listener(
                    |this, _, _, cx| {
                        if let Some(f) = this.form.as_mut() {
                            f.no_passphrase = true;
                            f.pass.update(cx, |t, cx| t.clear(cx));
                            f.again.update(cx, |t, cx| t.clear(cx));
                        }
                        cx.notify();
                    },
                )),
            );
        let mut d = div()
            .on_key_down(cx.listener(Self::on_form_key))
            // Tab / Shift+Tab on a chip or button arrive as the workspace's FocusNextControl / FocusPrevControl,
            // which would walk the whole window: the form takes them and keeps its own order.
            .on_action(
                cx.listener(|this, _: &crate::FocusNextControl, window, cx| {
                    this.move_form_focus(true, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::FocusPrevControl, window, cx| {
                    this.move_form_focus(false, window, cx)
                }),
            )
            .p_4()
            .rounded(px(8.0))
            .bg(c(color::RAISED))
            .border_1()
            .border_color(c(color::BORDER))
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_size(px(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c(color::TEXT))
                    .child("生成 SSH 密钥"),
            )
            .child(row("类型", types.into_any_element()))
            .child(row("文件名", input(&f.name, window, cx)))
            .child(row("备注", input(&f.comment, window, cx)))
            .child(row("保护方式", pass_mode.into_any_element()));
        if !no_pass {
            d = d
                // Secret fields draw their own box (and their keyboard-layout / Caps Lock hint under it).
                .child(row("密钥口令", f.pass.clone().into_any_element()))
                .child(row("再次输入", f.again.clone().into_any_element()));
        } else {
            d = d.child(Self::message(
                "Anyone who gets a copy of the key file can use it. Prefer a passphrase, or keep the key in your agent.".into(),
                color::WARN,
            ));
        }
        d = d.child(
            div()
                .text_size(px(size::CAPTION))
                .text_color(c(color::TEXT_TERTIARY))
                .child("OpenSSH format, encrypted with aes256-ctr and bcrypt-pbkdf (24 rounds) like ssh-keygen. Existing files are never overwritten. PuTTY (.ppk) export is not available yet."),
        );
        if let Some(e) = &f.error {
            d = d.child(div().text_color(c(color::ERROR)).child(e.clone()));
        }
        d.child(
            div()
                .flex()
                .justify_end()
                .gap_2()
                .when(!f.busy, |d| {
                    d.child(
                        Workspace::button("gen-cancel", "", "取消", false)
                            .track_focus(&f.stop_handle(GenStop::Cancel, cx))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.close_form(window, cx)),
                            ),
                    )
                })
                .child(if f.busy {
                    Workspace::button("gen-busy", "clock", "正在生成…", true).into_any_element()
                } else {
                    Workspace::button("gen-go", "key", "生成", true)
                        .track_focus(&f.stop_handle(GenStop::Generate, cx))
                        .on_click(cx.listener(|this, _, window, cx| this.submit_form(window, cx)))
                        .into_any_element()
                }),
        )
        .into_any_element()
    }

    fn card_view(
        &self,
        card: &RemoveCard,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let focused = card.typed.focus_handle(cx).is_focused(window);
        let mut lines = div().flex().flex_col().gap_1();
        for l in &card.lines {
            let (alg, fp) = match &l.key {
                Ok((a, f)) => (a.clone(), f.clone()),
                Err(e) => ("unreadable key".into(), e.clone()),
            };
            lines = lines.child(
                div()
                    .font_family(crate::theme::MONO_FONT)
                    .text_size(px(size::CAPTION))
                    .text_color(c(color::TEXT_SECONDARY))
                    .child(format!(
                        "line {}: {} · {alg} {fp}",
                        l.line,
                        hosts_label(&l.hosts)
                    )),
            );
        }
        div()
            .on_key_down(cx.listener(Self::on_card_key))
            .p_4()
            .rounded(px(8.0))
            .bg(c(color::RAISED))
            .border_1()
            .border_color(c(color::PROD))
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_size(px(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c(color::TEXT))
                    .child(card.title.clone()),
            )
            .child(div().text_color(c(color::TEXT)).child(
                "After removal, a host on these lines that has no other entry left is offered as a first use on its next connection, and whatever key the server then presents can be trusted. Remove a host key only when you know why it changed (reinstalled server, new hardware).",
            ))
            .child(lines)
            .child(
                div()
                    .text_color(c(color::TEXT_SECONDARY))
                    .child(format!("Type {} (the end of the fingerprint) to confirm:", card.expected)),
            )
            .child(crate::text_input::field_box(
                div().h(px(30.0)).px_2().flex().items_center().child(card.typed.clone()),
                focused,
                true,
            ))
            .when_some(card.error.clone(), |d, e| d.child(div().text_color(c(color::ERROR)).child(e)))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Workspace::button("kh-cancel", "", "保留", false)
                            .on_click(cx.listener(|this, _, window, cx| this.close_card(window, cx))),
                    )
                    .child(
                        Workspace::button_kind("kh-confirm", "trash", "移除", crate::workspace::ButtonKind::Danger)
                            .on_click(cx.listener(|this, _, window, cx| this.confirm_card(window, cx))),
                    ),
            )
            .into_any_element()
    }
}

impl Render for KeysView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = div()
            .flex()
            .items_center()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_size(px(20.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c(color::TEXT))
                            .child("SSH 密钥"),
                    )
                    .child(
                        div()
                            .text_size(px(size::UI_SECONDARY))
                            .text_color(c(color::TEXT_TERTIARY))
                            .child("Your key files, your agent's keys and the hosts you trust. Shortcuts on this page: G generate, A ask the agent, F filter hosts."),
                    ),
            )
            .when(self.form.is_none(), |d| {
                d.child(
                    Workspace::button("keys-gen", "plus", "生成密钥", true)
                        .on_click(cx.listener(|this, _, window, cx| this.open_form(window, cx))),
                )
            });
        let mut body = div().flex().flex_col().gap_5();
        if let Some((ok, n)) = &self.notice {
            body = body.child(Self::message(
                n.clone(),
                if *ok { color::OK } else { color::ERROR },
            ));
        }
        if let Some(f) = &self.form {
            body = body.child(self.form_view(f, window, cx));
        }
        if let Some(card) = &self.card {
            body = body.child(self.card_view(card, window, cx));
        }
        if let Some(d) = &self.deploy {
            body = body.child(self.deploy_view(d, cx));
        }
        body = body
            .child(self.keys_section(cx))
            .child(self.agent_section(cx))
            .child(self.hosts_section(window, cx));

        div()
            .id("ssh-keys")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .size_full()
            .overflow_y_scroll()
            .bg(c(color::TERMINAL))
            .text_size(px(size::UI_TEXT))
            .flex()
            .justify_center()
            .child(
                div()
                    .w_full()
                    .max_w(px(size::TOOL_PAGE))
                    .px_6()
                    .py_6()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(header)
                    .child(body),
            )
    }
}

/// What Keys > New key says when the passphrase pair is refused ([`crate::secure_input::check_again`]).
fn passphrase_refused(why: Again) -> &'static str {
    match why {
        Again::Empty => "请输入口令，或选择“无私钥口令”。",
        Again::Mismatch => "两次口令不一致，请重新输入。",
        Again::Composing => crate::secure_input::COMPOSING_TEXT,
        Again::Dropped => crate::secure_input::DROPPED_TEXT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BUG-088 / PR #174 review F3: the new-key passphrase uses the shared "type it again" rule, refused before the
    /// generator starts, with the keyboard back in the first field.
    #[test]
    fn the_passphrase_pair_uses_the_shared_rule() {
        assert!(passphrase_refused(Again::Mismatch).contains("不一致"));
        assert!(passphrase_refused(Again::Empty).contains("无私钥口令"));
        assert_eq!(
            passphrase_refused(Again::Composing),
            crate::secure_input::COMPOSING_TEXT
        );
        let src = include_str!("keys_view.rs");
        let code = src.split("#[cfg(test)]\nmod tests").next().unwrap_or(src);
        let submit = &code[code.find("fn submit_form(").unwrap()..];
        let submit = &submit[..submit.find("\n    }\n").unwrap()];
        assert!(!submit.contains("same_as("), "no second copy of the rule");
        let check = submit
            .find(".check_again(f.again.read(cx))")
            .expect("the shared rule");
        let refused = submit.find("if let Err(why) = verdict").expect("refused");
        let generate = submit.find("keys::generate_key(").expect("generation");
        assert!(check < refused && refused < generate);
    }

    #[test]
    fn literal_hosts() {
        assert_eq!(literal_host("web1"), Some(("web1".into(), 22)));
        assert_eq!(literal_host("web1:2222"), Some(("web1".into(), 2222)));
        assert_eq!(literal_host("[web1]:2200"), Some(("web1".into(), 2200)));
        assert_eq!(
            literal_host("2001:db8::1"),
            Some(("2001:db8::1".into(), 22))
        );
        assert_eq!(literal_host("*.lab"), None);
        assert_eq!(literal_host("a b"), None);
        assert_eq!(literal_host(""), None);
        assert_eq!(literal_host("web:notaport"), None);
    }

    /// The stop Tab (`forward`) or Shift+Tab reaches from `from`, as `move_form_focus` picks it.
    fn tab_from(order: &[GenStop], from: GenStop, forward: bool) -> GenStop {
        let at = order.iter().position(|s| *s == from);
        order[crate::session_editor::step(order.len(), at, forward).unwrap()]
    }

    /// REG-131 / BUG-077 (Windows QA): in Generate key, Tab in Passphrase did nothing, so Again could only be reached
    /// with the mouse. Tab and Shift+Tab now walk the form's fields, chips and buttons in visual order and wrap.
    #[test]
    fn tab_walks_the_generate_key_form() {
        let order = gen_tab_order(false, false);
        assert_eq!(tab_from(&order, GenStop::Passphrase, true), GenStop::Again);
        assert_eq!(tab_from(&order, GenStop::Again, false), GenStop::Passphrase);
        assert_eq!(tab_from(&order, GenStop::Name, true), GenStop::Comment);
        assert_eq!(
            tab_from(&order, GenStop::NoPassphrase, true),
            GenStop::Passphrase
        );
        assert_eq!(tab_from(&order, GenStop::Again, true), GenStop::Cancel);
        assert_eq!(tab_from(&order, GenStop::Cancel, true), GenStop::Generate);
        // Wraps both ways.
        assert_eq!(
            tab_from(&order, GenStop::Generate, true),
            GenStop::Type(KeyType::ALL[0])
        );
        assert_eq!(
            tab_from(&order, GenStop::Type(KeyType::ALL[0]), false),
            GenStop::Generate
        );
        // Every type chip is a stop, in order, before the file name.
        assert_eq!(
            order[..KeyType::ALL.len()],
            KeyType::ALL.map(GenStop::Type)[..]
        );
        // No passphrase: the hidden fields are no stops.
        let bare = gen_tab_order(true, false);
        assert!(!bare.contains(&GenStop::Passphrase) && !bare.contains(&GenStop::Again));
        assert_eq!(
            tab_from(&bare, GenStop::NoPassphrase, true),
            GenStop::Cancel
        );
        // While generating there are no buttons to reach.
        let busy = gen_tab_order(false, true);
        assert_eq!(busy.last(), Some(&GenStop::Again));
    }

    /// The wiring: Tab in a field reaches `on_form_key` (the app binding is off there) and Tab on a chip or button
    /// arrives as FocusNextControl / FocusPrevControl; both go through `move_form_focus`, and every chip and button
    /// of the form tracks its own stop handle.
    #[test]
    fn generate_key_tab_goes_through_the_explicit_order() {
        let src = include_str!("keys_view.rs");
        let code = src.split("#[cfg(test)]\nmod tests").next().unwrap_or(src);
        let flat: String = code.split_whitespace().collect();
        let key = &code[code.find("fn on_form_key(").unwrap()..];
        let key = &key[..key.find("\n    }\n").unwrap()];
        assert!(key.contains("self.move_form_focus(!m.shift, window, cx)"));
        assert!(flat.contains(
            "_:&crate::FocusNextControl,window,cx|{this.move_form_focus(true,window,cx)"
        ));
        assert!(flat.contains(
            "_:&crate::FocusPrevControl,window,cx|{this.move_form_focus(false,window,cx)"
        ));
        let mv = &code[code.find("fn move_form_focus(").unwrap()..];
        let mv = &mv[..mv.find("\n    }\n").unwrap()];
        assert!(mv.contains("gen_tab_order(f.no_passphrase, f.busy)"));
        assert!(!code.contains("window.focus_next("));
        assert!(!code.contains("window.focus_prev("));
        let form = &code[code.find("fn form_view(").unwrap()..];
        let form = &form[..form.find("\n    }\n").unwrap()];
        for stop in ["GenStop::Cancel", "GenStop::Generate"] {
            assert!(form.contains(&format!(".track_focus(&f.stop_handle({stop}, cx))")));
        }
        assert!(form.contains(".track_focus(&f.stop_handle(stop, cx))"));
    }
}
