//! Session editor (New / Edit session). Structure follows MobaXterm's editor, as the owner asked: a session-type
//! row, "Basic settings", then settings pages (Advanced SSH, Network, Bookmark). The look follows MyXterm's tokens
//! (DES-004). It adds a live, copyable preview of the equivalent OpenSSH command and field-level validation.
//! Nothing here stores a secret: credentials come from the vault (VAULT-001), never from this form.

use crate::assets::icon;
use crate::connect;
use crate::secure_input::SecureInput;
use crate::text_input::{InputEvent, TextInput};
use crate::theme::{self, c, color, size};
use crate::workspace::{Workspace, band, env_plate, keycap};
use gpui::{
    App, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    KeyDownEvent, SharedString, Subscription, Task, Window, div, prelude::*, px,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use myxterm_sessions::{
    Engine, Entry, Flow, Kind, LogFormat, LogIfExists, LogMode, LogOptions, LogStamps, Parity,
    Proxy, ProxyKind, SerialOptions,
};

pub enum EditorEvent {
    /// The validated entry (id empty for a new session) and whether to connect right away.
    Save {
        entry: Box<Entry>,
        connect: bool,
    },
    Cancel,
    /// A stored password was changed or forgotten here: the Credentials tab and the pickers re-read the index.
    CredentialsChanged,
}

/// "Change password" for the chosen credential (GitHub Discussion #87): two secret fields (wiped fixed buffers, never
/// a `String`; BUG-074), shared with the quick "Change saved password…" sheet.
type PasswordChange = crate::password_change::PasswordFields;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Page {
    Advanced,
    Network,
    /// Serial sessions: BREAK length and vendor presets.
    Serial,
    /// Terminal sessions: this session's log (TERM-014).
    Logging,
    Bookmark,
}

/// Session types with a terminal, which can log.
fn logs(k: Kind) -> bool {
    matches!(
        k,
        Kind::Ssh | Kind::Mosh | Kind::Telnet | Kind::Serial | Kind::Local
    )
}

/// The editor's text fields, as Tab stops.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Field {
    Host,
    User,
    Port,
    TelnetPort,
    RdpPort,
    VncPort,
    Workdir,
    SerialPort,
    Baud,
    ViaQuery,
    PwSecret,
    PwAgain,
    Name,
    /// The custom environment's name (shown after "Custom…" is picked).
    EnvCustom,
    Key,
    RemoteCmd,
    Keepalive,
    Jump,
    Timeout,
    ProxyCmd,
    ProxyHost,
    ProxyPort,
    ProxyUser,
    BreakMs,
    LogFolder,
    LogTemplate,
    Folder,
    Notes,
}

/// Segmented controls and chip groups: each is ONE Tab stop; the arrow keys pick inside it (S14.01).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Group {
    Kind,
    Shell,
    SerialPorts,
    Baud,
    DataBits,
    Parity,
    StopBits,
    Flow,
    Via,
    OpenIn,
    SignIn,
    Env,
    Pages,
    Presets,
    ProxyMode,
    ProxyCred,
    LogMode,
    LogExists,
    LogFormat,
    LogStamps,
    Folders,
}

impl Group {
    fn id(self) -> &'static str {
        match self {
            Group::Kind => "g-kind",
            Group::Shell => "g-shell",
            Group::SerialPorts => "g-ports",
            Group::Baud => "g-baud",
            Group::DataBits => "g-db",
            Group::Parity => "g-par",
            Group::StopBits => "g-sb",
            Group::Flow => "g-flow",
            Group::Via => "g-via",
            Group::OpenIn => "g-open-in",
            Group::SignIn => "g-sign-in",
            Group::Env => "g-env",
            Group::Pages => "g-pages",
            Group::Presets => "g-presets",
            Group::ProxyMode => "g-proxy-mode",
            Group::ProxyCred => "g-proxy-cred",
            Group::LogMode => "g-log-mode",
            Group::LogExists => "g-log-exists",
            Group::LogFormat => "g-log-format",
            Group::LogStamps => "g-log-stamps",
            Group::Folders => "g-folders",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Check {
    Fullscreen,
    Tofu,
    RequireNla,
    LegacyGraphics,
    Compress,
    X11,
    Agent,
    X11Trusted,
    Engine,
    Favorite,
}

impl Check {
    fn id(self) -> &'static str {
        match self {
            Check::Fullscreen => "o-fullscreen",
            Check::Tofu => "o-tofu",
            Check::RequireNla => "o-require-nla",
            Check::LegacyGraphics => "o-legacy-graphics",
            Check::Compress => "o-compress",
            Check::X11 => "o-x11",
            Check::Agent => "o-agent",
            Check::X11Trusted => "o-x11-trusted",
            Check::Engine => "o-engine",
            Check::Favorite => "o-fav",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Button {
    Close,
    PortsRefresh,
    PwChange,
    PwForget,
    PwSave,
    PwCancel,
    EngineHint,
    PickKey,
    PickLogFolder,
    LogPutty,
    CopyCmd,
    Cancel,
    Save,
    Connect,
}

/// One Tab stop of the editor (RC2 S14.01: Tab skipped Username and Port and walked the Environment chips one by
/// one, because text fields weren't Tab stops and every chip was). The order is explicit: [`tab_order`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Stop {
    Field(Field),
    Group(Group),
    Check(Check),
    Button(Button),
}

impl From<Field> for Stop {
    fn from(f: Field) -> Stop {
        Stop::Field(f)
    }
}
impl From<Group> for Stop {
    fn from(g: Group) -> Stop {
        Stop::Group(g)
    }
}
impl From<Check> for Stop {
    fn from(c: Check) -> Stop {
        Stop::Check(c)
    }
}
impl From<Button> for Stop {
    fn from(b: Button) -> Stop {
        Stop::Button(b)
    }
}

/// What the visible form holds beyond its type and page: everything [`tab_order`] needs, nothing else.
#[derive(Clone, Copy, Debug)]
struct Shape {
    kind: Kind,
    page: Page,
    /// Serial: the last scan found ports (one chip each).
    ports_listed: bool,
    /// RDP/VNC: no tunnel host chosen, so the search field shows.
    via_search: bool,
    /// The chosen credential is in the index: Change / Forget password show.
    pw_listed: bool,
    /// The Change password fields are open.
    pw_fields: bool,
    /// Windows: the "stored passwords need the built-in engine" link shows.
    engine_hint: bool,
    x11: bool,
    builtin: bool,
    proxy: ProxyMode,
    folders: bool,
    putty: bool,
    raw_log: bool,
    /// The footer shows the command preview with its Copy button.
    copy_cmd: bool,
    /// "Custom…" is the environment: its name field shows after the chips.
    env_custom: bool,
}

/// The editor's Tab order: every control of the visible form in visual order (header, type row, basic settings,
/// sign-in, name and environment, page tabs, the page, footer). Tab wraps from the last to the first.
fn tab_order(s: &Shape) -> Vec<Stop> {
    use Button as B;
    use Check as C;
    use Field as F;
    use Group as G;
    let mut o: Vec<Stop> = vec![B::Close.into(), G::Kind.into()];
    match s.kind {
        Kind::Ssh | Kind::Mosh => o.extend([Stop::from(F::Host), F::User.into(), F::Port.into()]),
        Kind::Telnet => o.extend([Stop::from(F::Host), F::TelnetPort.into()]),
        Kind::Rdp | Kind::Vnc => {
            let rdp = s.kind == Kind::Rdp;
            o.push(F::Host.into());
            if rdp {
                o.push(F::User.into());
            }
            o.push(if rdp { F::RdpPort } else { F::VncPort }.into());
            if s.via_search {
                o.push(F::ViaQuery.into());
            }
            o.push(G::Via.into());
            if rdp {
                o.extend([
                    Stop::from(C::Fullscreen),
                    C::Tofu.into(),
                    G::OpenIn.into(),
                    C::RequireNla.into(),
                    C::LegacyGraphics.into(),
                ]);
            }
        }
        Kind::Local => o.extend([Stop::from(F::Workdir), G::Shell.into()]),
        Kind::Serial => {
            o.extend([Stop::from(F::SerialPort), B::PortsRefresh.into()]);
            if s.ports_listed {
                o.push(G::SerialPorts.into());
            }
            o.extend([
                Stop::from(G::Baud),
                F::Baud.into(),
                G::DataBits.into(),
                G::Parity.into(),
                G::StopBits.into(),
                G::Flow.into(),
            ]);
        }
    }
    if matches!(s.kind, Kind::Ssh | Kind::Rdp | Kind::Telnet | Kind::Serial) {
        o.push(G::SignIn.into());
        if s.pw_listed {
            if !s.pw_fields {
                o.push(B::PwChange.into());
            }
            o.push(B::PwForget.into());
        }
        if s.pw_fields {
            o.extend([
                Stop::from(F::PwSecret),
                F::PwAgain.into(),
                B::PwSave.into(),
                B::PwCancel.into(),
            ]);
        }
        if s.engine_hint {
            o.push(B::EngineHint.into());
        }
    }
    o.extend([Stop::from(F::Name), G::Env.into()]);
    if s.env_custom {
        o.push(F::EnvCustom.into());
    }
    o.push(G::Pages.into());
    match s.page {
        Page::Advanced => {
            o.extend([Stop::from(F::Key), B::PickKey.into()]);
            if s.kind == Kind::Ssh {
                o.extend([
                    Stop::from(F::RemoteCmd),
                    F::Keepalive.into(),
                    C::Compress.into(),
                    C::X11.into(),
                    C::Agent.into(),
                ]);
                if s.x11 {
                    o.push(C::X11Trusted.into());
                }
                o.push(C::Engine.into());
            }
        }
        Page::Network => {
            o.extend([Stop::from(F::Jump), F::Timeout.into(), G::ProxyMode.into()]);
            match s.proxy {
                ProxyMode::None => {}
                ProxyMode::Command => o.push(F::ProxyCmd.into()),
                ProxyMode::Socks5 | ProxyMode::Http => {
                    o.extend([
                        Stop::from(F::ProxyHost),
                        F::ProxyPort.into(),
                        F::ProxyUser.into(),
                    ]);
                    if s.builtin {
                        o.push(G::ProxyCred.into());
                    }
                }
            }
        }
        Page::Serial => o.extend([Stop::from(G::Presets), F::BreakMs.into()]),
        Page::Logging => {
            o.extend([
                Stop::from(G::LogMode),
                F::LogFolder.into(),
                B::PickLogFolder.into(),
                F::LogTemplate.into(),
            ]);
            if s.putty {
                o.push(B::LogPutty.into());
            }
            o.extend([Stop::from(G::LogExists), G::LogFormat.into()]);
            if !s.raw_log {
                o.push(G::LogStamps.into());
            }
        }
        Page::Bookmark => {
            o.push(F::Folder.into());
            if s.folders {
                o.push(G::Folders.into());
            }
            o.extend([Stop::from(F::Notes), C::Favorite.into()]);
        }
    }
    if s.copy_cmd {
        o.push(B::CopyCmd.into());
    }
    o.extend([Stop::from(B::Cancel), B::Save.into(), B::Connect.into()]);
    o
}

/// The settings pages of a session type, in tab order.
fn pages_for(kind: Kind) -> Vec<(Page, &'static str)> {
    let mut v = Vec::new();
    match kind {
        Kind::Ssh => v.extend([(Page::Advanced, "高级 SSH"), (Page::Network, "网络")]),
        Kind::Mosh => v.push((Page::Advanced, "SSH 登录")),
        Kind::Serial => v.push((Page::Serial, "串口设置")),
        Kind::Telnet | Kind::Rdp | Kind::Vnc | Kind::Local => {}
    }
    if logs(kind) {
        v.push((Page::Logging, "日志"));
    }
    v.push((Page::Bookmark, "书签"));
    v
}

/// Tab (`forward`) or Shift+Tab from position `at` of `len` stops, wrapping within the sheet. From nowhere (the sheet
/// itself focused), Tab goes to the first stop and Shift+Tab to the last.
pub(crate) fn step(len: usize, at: Option<usize>, forward: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match (at, forward) {
        (Some(i), true) => (i + 1) % len,
        (Some(i), false) => (i + len - 1) % len,
        (None, true) => 0,
        (None, false) => len - 1,
    })
}

/// The choice an arrow key picks in a group of `len` choices whose current one is `at` (wrapping, like radio
/// buttons): ←/↑ previous, →/↓ next, Home first, End last. `None` for any other key.
fn arrow_target(key: &str, at: Option<usize>, len: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    match key {
        "left" | "up" => Some(at.map_or(len - 1, |i| (i + len - 1) % len)),
        "right" | "down" => Some(at.map_or(0, |i| (i + 1) % len)),
        "home" => Some(0),
        "end" => Some(len - 1),
        _ => None,
    }
}

/// What a chip does when picked, by click or by arrow key.
type Pick = Rc<dyn Fn(&mut SessionEditor, &mut Window, &mut Context<SessionEditor>)>;

fn pick(
    f: impl Fn(&mut SessionEditor, &mut Window, &mut Context<SessionEditor>) + 'static,
) -> Pick {
    Rc::new(f)
}

/// The editor's proxy choice (SSH-010): none, a SOCKS5 / HTTP proxy, or a ProxyCommand argv.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ProxyMode {
    None,
    Socks5,
    Http,
    Command,
}

/// Serial ports found by the last scan: `None` while scanning.
type PortScan = Option<Result<Vec<myxterm_serial::PortInfo>, String>>;

/// One line under the type control describing the selected type.
/// The sheet: 680 px wide (DES-007 §5.9), at most 94 % of the window either way.
const SHEET_W: f32 = 680.0;
const SHEET_MAX: f32 = 0.94;
/// The sheet's side padding (`px_5`, both sides).
const SHEET_PAD: f32 = 40.0;
/// The type row with every name shown: seven equal tiles wide enough for the longest name ("Telnet": 6 + icon 14 + 6
/// + ~44 + 6 px), 2 px apart, in a 2 px frame.
const TYPE_ROW_NAMED_W: f32 = 7.0 * 76.0 + 6.0 * 2.0 + 4.0;
/// The type row with only the selected type named: six icon tiles (6 + 14 + 6 px) and the named one (checked by the
/// tests against the smallest window).
#[cfg(test)]
const TYPE_ROW_COMPACT_W: f32 = 6.0 * 26.0 + 76.0 + 6.0 * 2.0 + 4.0;
/// Cancel, Save and Save & connect with their gaps: they never shrink.
const FOOTER_BUTTONS_W: f32 = 300.0;
/// The three keyboard hints (⌘↩ save · ⇧⌘↩ connect · tab next) with their gaps.
const FOOTER_HINTS_W: f32 = 280.0;

/// What the editor shows in a window `window_w` px wide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EditorFit {
    /// Every type tile shows its name (else only the selected one; the others are icons with a tooltip).
    type_labels: bool,
    /// The footer shows the keyboard hints beside the buttons.
    key_hints: bool,
}

/// RC1 S13.05: at the smallest window (480 px) the type row clipped its last name and the footer cut off most of
/// Save & connect. What doesn't fit gives way (names, then hints) so every control stays on screen.
fn editor_fit(window_w: f32) -> EditorFit {
    let inner = SHEET_W.min(window_w * SHEET_MAX) - SHEET_PAD;
    EditorFit {
        type_labels: inner >= TYPE_ROW_NAMED_W,
        key_hints: inner >= FOOTER_BUTTONS_W + FOOTER_HINTS_W,
    }
}

fn kind_blurb(k: Kind) -> &'static str {
    match k {
        Kind::Ssh => "通过 SSH 使用终端和传输文件。",
        Kind::Mosh => "支持网络切换与休眠恢复的 SSH 连接，两端都需安装 mosh。",
        Kind::Telnet => "用于旧设备的明文终端，连接未加密。",
        Kind::Serial => "连接本机的 USB 或内置控制台串口。",
        Kind::Rdp => {
            "远程桌面（Windows、xrdp、GNOME）：按下方“打开方式”的设置，在 MyXterm 标签页或系统 RDP 客户端中打开。"
        }
        Kind::Vnc => "远程屏幕，在系统 VNC 查看器中打开。",
        Kind::Local => "打开本机 Shell。",
    }
}

fn kind_name(k: Kind) -> &'static str {
    k.name()
}

/// The type tiles, in display order.
const KINDS: [Kind; 7] = [
    Kind::Ssh,
    Kind::Mosh,
    Kind::Telnet,
    Kind::Serial,
    Kind::Rdp,
    Kind::Vnc,
    Kind::Local,
];

const ENVIRONMENTS: [Option<&str>; 4] = [None, Some("prod"), Some("staging"), Some("lab")];

/// Two environment tags are the same chip: case and surrounding spaces ignored, and a built-in's other spellings
/// (`production`, `prd`, `live`, `stage`, `stg`) are that built-in.
fn same_env(a: &str, b: &str) -> bool {
    fn canon(e: &str) -> String {
        if myxterm_sessions::is_prod_alias(e) {
            return "prod".into();
        }
        match e.trim().to_lowercase().as_str() {
            "stage" | "stg" => "staging".into(),
            other => other.to_string(),
        }
    }
    canon(a) == canon(b)
}

/// The longest custom environment name, in characters: it is a tag on the identity strip and in the tree.
pub(crate) const ENV_CUSTOM_MAX: usize = 12;

/// Whether `env` has a chip of its own: a built-in environment (any of its spellings) or an installed custom label.
fn env_has_chip(env: &str) -> bool {
    ENVIRONMENTS.iter().flatten().any(|b| same_env(b, env))
        || myxterm_sessions::env_labels::installed().get(env).is_some()
}

/// A session's environment opens as "Custom…" when it is set and has no chip (typed in the editor before, imported
/// as "dev" or "qa", or a label since removed from Settings): kept as it is, never dropped.
fn opens_as_custom(env: Option<&str>) -> bool {
    env.is_some_and(|e| !e.trim().is_empty() && !env_has_chip(e))
}

/// The custom environment the name field holds: trimmed, `None` when empty. The editor checks it at Save
/// ([`check_custom_env`]); a name that is one of the production words is PROD everywhere (`is_prod_env`).
fn custom_env(text: &str) -> Option<String> {
    let t = text.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// A custom environment name: at most [`ENV_CUSTOM_MAX`] characters, letters, digits, spaces, `-`, `_` and `.`.
fn check_custom_env(name: &str) -> Result<(), String> {
    if name.chars().count() > ENV_CUSTOM_MAX {
        return Err(format!("环境名称：最多 {ENV_CUSTOM_MAX} 个字符"));
    }
    if !name
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'))
    {
        return Err("环境名称：仅允许字母、数字、空格及 - _ .".into());
    }
    Ok(())
}

pub struct SessionEditor {
    base: Entry,
    is_new: bool,
    kind: Kind,
    page: Page,
    host: Entity<TextInput>,
    user: Entity<TextInput>,
    port: Entity<TextInput>,
    key: Entity<TextInput>,
    remote_cmd: Entity<TextInput>,
    keepalive: Entity<TextInput>,
    jump: Entity<TextInput>,
    timeout: Entity<TextInput>,
    /// Proxy (SSH-010): mode, server fields, the ProxyCommand line and the proxy password's credential.
    proxy_mode: ProxyMode,
    proxy_host: Entity<TextInput>,
    proxy_port: Entity<TextInput>,
    proxy_user: Entity<TextInput>,
    proxy_cmd: Entity<TextInput>,
    proxy_credential: Option<String>,
    name: Entity<TextInput>,
    folder: Entity<TextInput>,
    notes: Entity<TextInput>,
    workdir: Entity<TextInput>,
    serial_port: Entity<TextInput>,
    baud: Entity<TextInput>,
    break_ms: Entity<TextInput>,
    telnet_port: Entity<TextInput>,
    rdp_port: Entity<TextInput>,
    vnc_port: Entity<TextInput>,
    /// RDP/VNC: full screen, FreeRDP trust-on-first-use, and the saved SSH session carrying a tunnel.
    fullscreen: bool,
    cert_tofu: bool,
    /// RDP: open in a MyXterm tab (Some(true)), the system client (Some(false)) or as Settings says (None).
    embed: Option<bool>,
    /// RDP in a tab: NLA required (otherwise NLA and TLS are offered, TLS only with the user's consent per host).
    require_nla: bool,
    /// RDP in a tab: no graphics pipeline (bitmap updates only).
    legacy_graphics: bool,
    tunnel_via: Option<String>,
    /// Saved SSH sessions (id, name) offered as tunnel carriers.
    tunnel_hosts: Vec<(String, String)>,
    /// Search over saved SSH sessions for the RDP/VNC tunnel (no chip wall, no preselection: UI review R2).
    via_query: Entity<TextInput>,
    /// Local shell: detected shells (`None` while detecting), and the chosen shell path or WSL distribution.
    shells: Option<Vec<crate::shells::Profile>>,
    shell: Option<String>,
    wsl_distro: Option<String>,
    _shell_scan: Option<Task<()>>,
    data_bits: u8,
    parity: Parity,
    stop_bits: u8,
    flow: Flow,
    ports: PortScan,
    _scan: Option<Task<()>>,
    compression: bool,
    x11: bool,
    /// Trusted X11 forwarding (only with `x11`).
    x11_trusted: bool,
    agent: bool,
    /// Which SSH implementation opens the terminal (ADR-0004).
    engine: Engine,
    favorite: bool,
    env: Option<String>,
    /// "Custom…" is picked: `env` is what `env_text` holds.
    env_custom: bool,
    env_text: Entity<TextInput>,
    folders: Vec<String>,
    /// Named credentials (id, label) for the picker; `credential` is the chosen id.
    credentials: Vec<(String, String)>,
    credential: Option<String>,
    /// "Change password" fields for the chosen credential, while open.
    pw_change: Option<PasswordChange>,
    /// "Forget password" pressed once: the next press deletes it.
    pw_forget_armed: bool,
    /// A Change / Forget running on the vault thread (BUG-019): what it is doing.
    pw_busy: Option<String>,
    /// The outcome of the last Change / Forget: text and whether it failed.
    pw_notice: Option<(String, bool)>,
    _pw_task: Option<gpui::Task<()>>,
    error: Option<String>,
    /// Risky PROD changes awaiting a second, explicit Save (DES-005 M9 / UI_SPEC §5).
    confirm: Option<Vec<String>>,
    /// Logging page (TERM-014): `None` = the app setting.
    log_mode: LogMode,
    log_folder: Entity<TextInput>,
    log_template: Entity<TextInput>,
    log_if_exists: Option<LogIfExists>,
    log_format: Option<LogFormat>,
    log_stamps: Option<LogStamps>,
    /// Settings → Logging, for the "App setting" values and the preview.
    app_log: crate::app_settings::LogSettings,
    copied: bool,
    focus: FocusHandle,
    /// The scrolling body between the header and the footer (Tab keeps the focused field in view).
    body_scroll: gpui::ScrollHandle,
    /// Focus handles of the stops that aren't text fields (made on first use).
    handles: RefCell<HashMap<Stop, FocusHandle>>,
    /// The stops the last render drew, in paint order: Tab never moves to one that isn't on screen.
    rendered: RefCell<Vec<Stop>>,
    /// Where the last frame painted each non-field stop (Tab scrolls the body to it).
    stop_bounds: Rc<RefCell<HashMap<Stop, gpui::Bounds<gpui::Pixels>>>>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<EditorEvent> for SessionEditor {}

impl Focusable for SessionEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// One line under the engine checkbox: what the choice means.
/// Under the X11 options (SSH-018).
const X11_HINT: &str = "Untrusted (the default) limits what remote X programs can see and needs the xauth program; some programs only work trusted. Needs a local X server: XQuartz on macOS, VcXsrv or X410 on Windows.";

fn engine_hint(e: Engine) -> &'static str {
    match e {
        Engine::Builtin => {
            "在标签页内登录，支持已存密码，文件面板共用连接。不读取 ~/.ssh/config；暂不支持代理转发或远程命令。"
        }
        Engine::System if cfg!(windows) => {
            "关闭时使用终端中的系统 ssh。Windows OpenSSH 无法共享连接，文件面板需要重新登录。"
        }
        Engine::System => "关闭时使用系统 ssh（读取 ~/.ssh/config，在终端中输入密码）。",
    }
}

fn opt(s: &Option<String>) -> &str {
    s.as_deref().unwrap_or("")
}

fn num<T: ToString>(v: Option<T>) -> String {
    v.map(|v| v.to_string()).unwrap_or_default()
}

fn none_if_empty(s: String) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn parse_num<T: std::str::FromStr>(what: &str, s: &str) -> Result<Option<T>, String> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    s.parse()
        .map(Some)
        .map_err(|_| format!("{what}：“{s}”不是数字"))
}

/// The Save and Save & connect labels. While risky PROD changes wait for their second Save, the buttons say that
/// the next press confirms them (S13.02: the first Save of a PROD removal looked like it did nothing).
pub(crate) fn save_labels(confirm_pending: bool) -> (&'static str, &'static str) {
    if confirm_pending {
        ("确认保存", "确认并连接")
    } else {
        ("保存", "保存并连接")
    }
}

/// Whether this Save only asks: there are risky PROD changes and they are not exactly the ones already shown (a
/// second Save of the same changes applies them; any edit in between asks again).
pub(crate) fn needs_confirm(risky: &[String], shown: Option<&[String]>) -> bool {
    !risky.is_empty() && shown != Some(risky)
}

/// The footer line shown after the first Save of risky PROD changes: what changes, and that one more Save applies it.
pub(crate) fn confirm_text(risky: &[String]) -> String {
    let removes_prod = risky.iter().any(|r| r.starts_with("environment: "));
    let what = if removes_prod {
        "移除生产环境标记"
    } else {
        "修改生产会话"
    };
    format!(
        "{what}：{}。尚未保存，请点击“确认保存”或“确认并连接”以应用。",
        risky.join("; ")
    )
}

/// Changes to an existing PROD session that change *where* or *how* it connects, or lower its environment.
pub(crate) fn risky_changes(old: &Entry, new: &Entry, is_new: bool) -> Vec<String> {
    let is_prod = |e: &Entry| {
        e.environment
            .as_deref()
            .is_some_and(myxterm_sessions::is_prod_env)
    };
    if is_new || !is_prod(old) {
        return Vec::new();
    }
    let show = |v: Option<&str>| v.filter(|s| !s.is_empty()).unwrap_or("(none)").to_string();
    let mut out = Vec::new();
    let mut diff = |what: &str, a: Option<&str>, b: Option<&str>| {
        if a.unwrap_or("") != b.unwrap_or("") {
            out.push(format!("{what}: {} → {}", show(a), show(b)));
        }
    };
    diff("host", Some(&old.host), Some(&new.host));
    diff("user", old.user.as_deref(), new.user.as_deref());
    let (op, np) = (
        old.port.map(|p| p.to_string()),
        new.port.map(|p| p.to_string()),
    );
    diff("port", op.as_deref(), np.as_deref());
    diff("跳板机", old.jump.as_deref(), new.jump.as_deref());
    diff(
        "密钥文件",
        old.identity_file.as_deref(),
        new.identity_file.as_deref(),
    );
    diff(
        "远程命令",
        old.ssh.remote_command.as_deref(),
        new.ssh.remote_command.as_deref(),
    );
    diff(
        "credential",
        old.credential.as_deref(),
        new.credential.as_deref(),
    );
    let proxy = |e: &Entry| match (&e.ssh.proxy, e.ssh.proxy_command.is_empty()) {
        (Some(p), _) => Some(format!(
            "{} {}:{}",
            match p.kind {
                ProxyKind::Socks5 => "socks5",
                ProxyKind::Http => "http",
            },
            p.host,
            p.port
        )),
        (None, false) => Some(connect::join_args(&e.ssh.proxy_command)),
        (None, true) => None,
    };
    diff("proxy", proxy(old).as_deref(), proxy(new).as_deref());
    if !is_prod(new) {
        diff(
            "environment",
            old.environment.as_deref(),
            new.environment.as_deref(),
        );
    }
    diff("串口", Some(&old.serial.port), Some(&new.serial.port));
    diff(
        "隧道经过",
        old.desktop.tunnel_via.as_deref(),
        new.desktop.tunnel_via.as_deref(),
    );
    if old.kind != new.kind {
        out.push(format!(
            "type: {} → {}",
            kind_name(old.kind),
            kind_name(new.kind)
        ));
    }
    if new.ssh.agent_forwarding && !old.ssh.agent_forwarding {
        out.push("agent forwarding: off → on".into());
    }
    // Trusted X11 gives the host full access to this display (UI_SPEC §5: widening access on PROD is confirmed).
    let x11 = |e: &Entry| match e.ssh.x11_mode() {
        myxterm_sessions::X11Forward::Off => "off",
        myxterm_sessions::X11Forward::Untrusted => "untrusted",
        myxterm_sessions::X11Forward::Trusted => "trusted",
    };
    if new.ssh.x11_mode() == myxterm_sessions::X11Forward::Trusted
        && old.ssh.x11_mode() != new.ssh.x11_mode()
    {
        out.push(format!("X11 forwarding: {} → trusted", x11(old)));
    }
    // Whether and where a production record exists (SESSION_LOGGING_R1 M8).
    if new.log.mode == LogMode::Never && old.log.mode != LogMode::Never {
        out.push(format!(
            "log automatically: {} → never",
            log_mode_name(old.log.mode)
        ));
    }
    let mut diff = |what: &str, a: Option<&str>, b: Option<&str>| {
        if a.unwrap_or("") != b.unwrap_or("") {
            out.push(format!(
                "{what}: {} → {}",
                a.filter(|s| !s.is_empty()).unwrap_or("（应用设置）"),
                b.filter(|s| !s.is_empty()).unwrap_or("（应用设置）")
            ));
        }
    };
    diff(
        "日志目录",
        old.log.folder.as_deref(),
        new.log.folder.as_deref(),
    );
    diff(
        "日志文件名",
        old.log.template.as_deref(),
        new.log.template.as_deref(),
    );
    let ie = |o: Option<LogIfExists>| o.map(if_exists_name);
    diff("日志已存在时", ie(old.log.if_exists), ie(new.log.if_exists));
    out
}

fn log_mode_name(m: LogMode) -> &'static str {
    match m {
        LogMode::Follow => "应用设置",
        LogMode::Always => "always",
        LogMode::Never => "never",
    }
}

fn if_exists_name(m: LogIfExists) -> &'static str {
    match m {
        LogIfExists::New => "新建文件",
        LogIfExists::Append => "append",
    }
}

impl SessionEditor {
    /// `entry`: `None` for a new session; `folder` preselects a folder for new sessions.
    pub fn new(
        entry: Option<&Entry>,
        folder: Vec<String>,
        folders: Vec<Vec<String>>,
        credentials: Vec<(String, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SessionEditor {
        let is_new = entry.is_none();
        let base = entry.cloned().unwrap_or_else(|| Entry {
            folder,
            ..Entry::default()
        });
        let mut subs = Vec::new();
        let mut field = |ph: &str, v: &str, mono: bool, max: usize, cx: &mut Context<Self>| {
            let input = cx.new(|cx| {
                let t = TextInput::new(ph, v, cx).max_len(max);
                if mono { t.mono() } else { t }
            });
            subs.push(
                cx.subscribe(&input, |this: &mut Self, _, _: &InputEvent, cx| {
                    this.error = None;
                    this.confirm = None;
                    this.copied = false;
                    cx.notify();
                }),
            );
            input
        };
        let e = &base;
        let host = field("server.example 或 192.0.2.10", &e.host, true, 253, cx);
        // Bytes, not characters: an RDP name may be 256 characters of any script (SSH still checks its own 64).
        let user = field("登录用户名（可选）", opt(&e.user), true, 1024, cx);
        let port = field("22", &num(e.port), true, 5, cx);
        let key = field(
            "默认使用代理中的密钥，或 ~/.ssh/id_ed25519",
            opt(&e.identity_file),
            true,
            1024,
            cx,
        );
        let remote_cmd = field(
            "例如 sudo -i（替代登录 shell 执行）",
            opt(&e.ssh.remote_command),
            true,
            1024,
            cx,
        );
        let keepalive = field("off", &num(e.ssh.keepalive_secs), true, 4, cx);
        let jump = field(
            "user@bastion:22, user@inner（按顺序连接）",
            opt(&e.jump),
            true,
            1024,
            cx,
        );
        let timeout = field("系统默认值", &num(e.ssh.connect_timeout_secs), true, 4, cx);
        let px = e.ssh.proxy.as_ref();
        let proxy_host = field(
            "proxy.example or 192.0.2.1",
            px.map(|p| p.host.as_str()).unwrap_or(""),
            true,
            253,
            cx,
        );
        let proxy_port = field("1080 / 3128", &num(px.map(|p| p.port)), true, 5, cx);
        let proxy_user = field(
            "不使用，或使用凭据中的登录名",
            px.and_then(|p| p.username.as_deref()).unwrap_or(""),
            true,
            255,
            cx,
        );
        let proxy_cmd = field(
            "e.g. aws ssm start-session --target %h --document-name AWS-StartSSHSession",
            &connect::join_args(&e.ssh.proxy_command),
            true,
            4096,
            cx,
        );
        let name = field("默认使用 user@host", &e.name, false, 128, cx);
        let env_custom = opens_as_custom(e.environment.as_deref());
        // Bytes: 12 characters of any script fit; the character count is checked at Save.
        let env_text = field(
            "例如 QA",
            if env_custom {
                e.environment.as_deref().unwrap_or("")
            } else {
                ""
            },
            false,
            ENV_CUSTOM_MAX * 4,
            cx,
        );
        let folder = field(
            "例如 DC-East/Firewalls（留空表示顶层）",
            &e.folder.join("/"),
            false,
            256,
            cx,
        );
        let notes = field("可选", opt(&e.notes), false, 1024, cx);
        let workdir = field("用户主目录", opt(&e.working_dir), true, 1024, cx);
        let via_query = field("通过已保存的 SSH 会话建立隧道…", "", false, 128, cx);
        let log_folder = field(
            "应用日志目录（或其子目录，例如 DC-East/Core）",
            opt(&e.log.folder),
            true,
            1024,
            cx,
        );
        let log_template = field(
            "应用设置（例如 {host}_{date}_{time}.log）",
            opt(&e.log.template),
            true,
            512,
            cx,
        );
        let serial_port = field(
            if cfg!(windows) {
                "COM3"
            } else if cfg!(target_os = "macos") {
                "/dev/cu.usbserial-…"
            } else {
                "/dev/ttyUSB0"
            },
            &e.serial.port,
            true,
            256,
            cx,
        );
        let baud = field(
            "custom",
            &if myxterm_serial::BAUD_PRESETS.contains(&e.serial.baud) {
                String::new()
            } else {
                e.serial.baud.to_string()
            },
            true,
            7,
            cx,
        );
        let break_ms = field("250", &num(e.serial.break_ms), true, 4, cx);
        let telnet_port = field(
            "23",
            &if e.kind == Kind::Telnet {
                num(e.port)
            } else {
                String::new()
            },
            true,
            5,
            cx,
        );
        let kind_port = |k: Kind| {
            if e.kind == k {
                num(e.port)
            } else {
                String::new()
            }
        };
        let rdp_port = field("3389", &kind_port(Kind::Rdp), true, 5, cx);
        let vnc_port = field("5900", &kind_port(Kind::Vnc), true, 5, cx);
        // While "Custom…" is the environment, the environment is what its field holds (`None` while empty).
        subs.push(
            cx.subscribe(&env_text, |this: &mut Self, input, _: &InputEvent, cx| {
                if this.env_custom {
                    this.env = custom_env(&input.read(cx).text());
                }
            }),
        );
        let focus = cx.focus_handle();
        let first = match base.kind {
            Kind::Local => &workdir,
            Kind::Serial => &serial_port,
            Kind::Ssh | Kind::Telnet | Kind::Rdp | Kind::Vnc | Kind::Mosh => &host,
        };
        window.focus(&first.focus_handle(cx), cx);
        let proxy_mode = match (&base.ssh.proxy, base.ssh.proxy_command.is_empty()) {
            (Some(p), _) if p.kind == ProxyKind::Socks5 => ProxyMode::Socks5,
            (Some(_), _) => ProxyMode::Http,
            (None, false) => ProxyMode::Command,
            (None, true) => ProxyMode::None,
        };
        let proxy_credential = base.ssh.proxy.as_ref().and_then(|p| p.credential.clone());
        let base_log = base.log.clone();
        let mut editor = SessionEditor {
            is_new,
            kind: base.kind,
            page: match base.kind {
                Kind::Ssh | Kind::Mosh => Page::Advanced,
                Kind::Serial => Page::Serial,
                Kind::Local | Kind::Telnet | Kind::Rdp | Kind::Vnc => Page::Bookmark,
            },
            serial_port,
            baud,
            break_ms,
            telnet_port,
            rdp_port,
            vnc_port,
            fullscreen: base.desktop.fullscreen,
            cert_tofu: base.desktop.cert_tofu,
            embed: base.desktop.embed,
            require_nla: base.desktop.nla == myxterm_sessions::RdpNla::Require,
            legacy_graphics: base.desktop.legacy_graphics,
            tunnel_via: base.desktop.tunnel_via.clone(),
            tunnel_hosts: Vec::new(),
            via_query,
            shells: None,
            shell: base.shell.clone(),
            wsl_distro: base.wsl_distro.clone(),
            _shell_scan: None,
            data_bits: base.serial.data_bits,
            parity: base.serial.parity,
            stop_bits: base.serial.stop_bits,
            flow: base.serial.flow,
            ports: None,
            _scan: None,
            compression: base.ssh.compression,
            x11: base.ssh.x11,
            x11_trusted: base.ssh.x11_trusted,
            agent: base.ssh.agent_forwarding,
            engine: base.ssh.engine,
            favorite: base.favorite,
            env: base.environment.clone(),
            env_custom,
            env_text,
            folders: folders.into_iter().map(|f| f.join("/")).collect(),
            credential: base.credential.clone(),
            pw_change: None,
            pw_forget_armed: false,
            pw_busy: None,
            pw_notice: None,
            _pw_task: None,
            credentials,
            base,
            host,
            user,
            port,
            key,
            remote_cmd,
            keepalive,
            jump,
            timeout,
            proxy_mode,
            proxy_credential,
            proxy_host,
            proxy_port,
            proxy_user,
            proxy_cmd,
            name,
            folder,
            notes,
            workdir,
            error: None,
            confirm: None,
            log_mode: base_log.mode,
            log_folder,
            log_template,
            log_if_exists: base_log.if_exists,
            log_format: base_log.format,
            log_stamps: base_log.timestamps,
            app_log: crate::app_settings::LogSettings::default(),
            copied: false,
            focus,
            body_scroll: gpui::ScrollHandle::new(),
            handles: RefCell::default(),
            rendered: RefCell::default(),
            stop_bounds: Rc::default(),
            _subs: subs,
        };
        if editor.kind == Kind::Serial {
            editor.scan_ports(cx);
        }
        if editor.kind == Kind::Local {
            editor.scan_shells(cx);
        }
        editor
    }

    /// Saved SSH sessions that can carry an RDP/VNC tunnel (id, name).
    pub fn set_tunnel_hosts(&mut self, hosts: Vec<(String, String)>) {
        self.tunnel_hosts = hosts;
    }

    /// Settings → Logging, shown as the "App setting" values and used by the preview.
    pub fn set_app_log(&mut self, settings: crate::app_settings::LogSettings) {
        self.app_log = settings;
    }

    /// The Logging page's settings, validated (the template at Save, not at connect: R1 S4).
    fn build_log(&self, cx: &App) -> Result<LogOptions, String> {
        let folder = none_if_empty(self.text(&self.log_folder, cx).trim().to_string());
        if let Some(f) = &folder
            && f.chars().any(char::is_control)
        {
            return Err("log folder can't contain control characters".into());
        }
        let template = none_if_empty(self.text(&self.log_template, cx).trim().to_string());
        if let Some(t) = &template {
            myxterm_sessionlog::validate(t).map_err(|e| format!("log file name: {e}"))?;
        }
        let o = LogOptions {
            mode: self.log_mode,
            folder,
            template,
            if_exists: self.log_if_exists,
            format: self.log_format,
            timestamps: self.log_stamps,
        };
        if o.folder_is_absolute() {
            let f = o.folder.as_deref().unwrap_or("");
            let full = f.starts_with("~/")
                || f.starts_with("~\\")
                || std::path::Path::new(f).is_absolute();
            if !full {
                return Err(
                    "log folder: use a full path, ~/…, or a folder inside the app log folder"
                        .into(),
                );
            }
        }
        Ok(o)
    }

    /// Where a log of this session would go now, as the real logger would name it (the preview, R1 Q9).
    fn log_preview(&self, cx: &App) -> Result<(std::path::PathBuf, bool), String> {
        let e = self.build(cx)?;
        let eff = crate::session_log::effective(&self.app_log, Some(&e.log), false);
        let identity = match e.kind {
            Kind::Local => crate::terminal_view::Identity::Local {
                shell: "local".into(),
            },
            Kind::Serial => crate::terminal_view::Identity::Serial {
                port: e.serial.port.clone(),
                settings: String::new(),
                break_len: std::time::Duration::ZERO,
            },
            Kind::Telnet => crate::terminal_view::Identity::Telnet {
                host: e.host.clone(),
                port: e.port.unwrap_or(myxterm_sessions::TELNET_PORT),
            },
            _ => crate::terminal_view::Identity::Ssh(connect::from_entry(&e)?),
        };
        let names = crate::session_log::names_for(&identity, Some(&e), &e.name);
        let path = crate::session_log::preview_path(&eff.settings, &names)?;
        let outside = e.log.folder_is_absolute();
        Ok((path, outside))
    }

    /// "Choose…" for the log folder: a folder inside the app log folder is kept relative.
    fn pick_log_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("使用此目录".into()),
        });
        let base = self.app_log.base_root().ok();
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let shown = match base.as_deref().and_then(|b| path.strip_prefix(b).ok()) {
                Some(rel) => rel.to_string_lossy().replace('\\', "/"),
                None => match (crate::platform::home_dir(), path.to_str()) {
                    (Some(h), Some(p)) => match p.strip_prefix(&*h.to_string_lossy()) {
                        Some(rest) if !rest.is_empty() => format!("~{rest}"),
                        _ => p.to_string(),
                    },
                    _ => path.to_string_lossy().into_owned(),
                },
            };
            let _ = this.update(cx, |this, cx| {
                this.log_folder.update(cx, |k, cx| k.set_text(&shown, cx))
            });
        })
        .detach();
    }

    /// Detects local shells off the UI thread (TERM-111: on demand, never at startup).
    fn scan_shells(&mut self, cx: &mut Context<Self>) {
        if self.shells.is_some() || self._shell_scan.is_some() {
            return;
        }
        self._shell_scan = Some(cx.spawn(async move |this, cx| {
            let found = cx.background_spawn(async { crate::shells::detect() }).await;
            let _ = this.update(cx, |this, cx| {
                this.shells = Some(found);
                cx.notify();
            });
        }));
    }

    /// Lists serial ports off the UI thread (SER-001: on demand, never polled).
    fn scan_ports(&mut self, cx: &mut Context<Self>) {
        self.ports = None;
        self._scan = Some(cx.spawn(async move |this, cx| {
            let found = cx
                .background_spawn(async { myxterm_serial::list_ports() })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.ports = Some(found);
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// The baud rate: the custom field if filled, else the selected chip (kept in `base`).
    fn baud_value(&self, cx: &App) -> Result<u32, String> {
        Ok(
            parse_num::<u32>("波特率", &self.text(&self.baud, cx))?
                .unwrap_or(self.base.serial.baud),
        )
    }

    /// Treat the loaded entry as a template for a new session (e.g. copying a read-only `~/.ssh/config` host).
    pub fn mark_new(&mut self) {
        self.is_new = true;
        self.base.id = String::new();
    }

    fn text(&self, f: &Entity<TextInput>, cx: &App) -> String {
        f.read(cx).text()
    }

    /// The entry the form describes, validated. The error names the field.
    fn build(&self, cx: &App) -> Result<Entry, String> {
        let mut e = self.base.clone();
        e.kind = self.kind;
        if self.env_custom
            && let Some(env) = &self.env
        {
            check_custom_env(env)?;
        }
        e.environment = self.env.clone();
        e.credential = self.credential.clone();
        e.favorite = self.favorite;
        e.notes = none_if_empty(self.text(&self.notes, cx));
        e.folder = self
            .text(&self.folder, cx)
            .split('/')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        e.log = if logs(self.kind) {
            self.build_log(cx)?
        } else {
            LogOptions::default()
        };
        match self.kind {
            Kind::Local => {
                e.host = String::new();
                e.working_dir = none_if_empty(self.text(&self.workdir, cx));
                if let Some(d) = &e.working_dir
                    && d.chars().any(char::is_control)
                {
                    return Err("start directory can't contain control characters".into());
                }
                e.shell = self.shell.clone();
                e.wsl_distro = self.wsl_distro.clone();
                if let Some(d) = &e.wsl_distro
                    && !crate::shells::valid_wsl_distro(d)
                {
                    return Err(format!("invalid WSL distribution name `{d}`"));
                }
                if let Some(s) = &e.shell
                    && !std::path::Path::new(s).is_absolute()
                {
                    return Err(format!("shell `{s}` isn't an absolute path"));
                }
                let default_name = match (&e.wsl_distro, &e.shell) {
                    (Some(d), _) => format!("WSL {d}"),
                    (None, Some(s)) => crate::shells::display_name(s),
                    (None, None) => "本地 Shell".into(),
                };
                e.name = none_if_empty(self.text(&self.name, cx)).unwrap_or(default_name);
            }
            Kind::Rdp | Kind::Vnc => {
                let rdp = self.kind == Kind::Rdp;
                e.host = self.text(&self.host, cx).trim().to_string();
                e.user = if rdp {
                    none_if_empty(self.text(&self.user, cx))
                } else {
                    None
                };
                let (field, default) = if rdp {
                    (&self.rdp_port, myxterm_sessions::RDP_PORT)
                } else {
                    (&self.vnc_port, myxterm_sessions::VNC_PORT)
                };
                e.port = parse_num::<u16>("port", &self.text(field, cx))?.filter(|p| *p != default);
                e.jump = None;
                e.identity_file = None;
                // RDP in a tab can sign in with a named credential (its password goes to NLA only).
                e.credential = if rdp { self.credential.clone() } else { None };
                e.ssh = Default::default();
                e.desktop = myxterm_sessions::DesktopOptions {
                    tunnel_via: self.tunnel_via.clone(),
                    fullscreen: rdp && self.fullscreen,
                    cert_tofu: rdp && self.cert_tofu,
                    embed: if rdp { self.embed } else { None },
                    nla: if rdp && self.require_nla {
                        myxterm_sessions::RdpNla::Require
                    } else {
                        myxterm_sessions::RdpNla::Prefer
                    },
                    legacy_graphics: rdp && self.legacy_graphics,
                };
                let t = crate::remote_desktop::target(&e)?;
                e.name = none_if_empty(self.text(&self.name, cx))
                    .unwrap_or_else(|| format!("{} {}", kind_name(self.kind), t.host));
            }
            Kind::Mosh => {
                e.host = self.text(&self.host, cx).trim().to_string();
                e.user = none_if_empty(self.text(&self.user, cx));
                e.port = parse_num("port", &self.text(&self.port, cx))?.filter(|p| *p != 22);
                e.identity_file = none_if_empty(self.text(&self.key, cx));
                e.jump = None;
                e.credential = None;
                e.ssh = Default::default();
                // The same checks mosh will apply when the tab opens (host, user, port, key path characters).
                connect::mosh_command(
                    &e,
                    std::path::Path::new("mosh"),
                    "ssh",
                    None,
                    &[("LANG", Some("C.UTF-8"))],
                )?;
                let t = connect::from_entry(&e)?;
                e.name = none_if_empty(self.text(&self.name, cx))
                    .unwrap_or_else(|| format!("mosh {}", t.label()));
            }
            Kind::Serial => {
                e.host = String::new();
                e.user = None;
                e.port = None;
                let port = self.text(&self.serial_port, cx).trim().to_string();
                if port.is_empty() {
                    return Err("serial port: pick a port or type its path".into());
                }
                if port.chars().any(char::is_control) {
                    return Err("serial port can't contain control characters".into());
                }
                let break_ms = parse_num::<u32>("BREAK 持续时间", &self.text(&self.break_ms, cx))?;
                if let Some(ms) = break_ms
                    && !(1..=5000).contains(&ms)
                {
                    return Err("BREAK 持续时间必须为 1–5000 毫秒".into());
                }
                e.serial = SerialOptions {
                    port,
                    baud: self.baud_value(cx)?,
                    data_bits: self.data_bits,
                    parity: self.parity,
                    stop_bits: self.stop_bits,
                    flow: self.flow,
                    break_ms,
                };
                crate::backends::line_settings(&e.serial).validate()?;
                let short = e
                    .serial
                    .port
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or("serial")
                    .to_string();
                e.name = none_if_empty(self.text(&self.name, cx))
                    .unwrap_or_else(|| format!("{short} 控制台"));
            }
            Kind::Telnet => {
                let host = self.text(&self.host, cx).trim().to_string();
                if host.is_empty() {
                    return Err("请输入 Telnet 主机".into());
                }
                if host.chars().any(|c| c.is_whitespace() || c.is_control()) {
                    return Err("主机名不能包含空格或控制字符".into());
                }
                e.host = host;
                e.user = None;
                e.port = parse_num::<u16>("port", &self.text(&self.telnet_port, cx))?
                    .filter(|p| *p != myxterm_sessions::TELNET_PORT);
                if e.port == Some(0) {
                    return Err("端口必须为 1–65535".into());
                }
                e.name = none_if_empty(self.text(&self.name, cx))
                    .unwrap_or_else(|| format!("telnet {}", e.host));
            }
            Kind::Ssh => {
                e.host = self.text(&self.host, cx).trim().to_string();
                e.user = none_if_empty(self.text(&self.user, cx));
                e.port = parse_num("port", &self.text(&self.port, cx))?.filter(|p| *p != 22);
                e.identity_file = none_if_empty(self.text(&self.key, cx));
                e.jump = none_if_empty(self.text(&self.jump, cx));
                e.ssh.compression = self.compression;
                e.ssh.x11 = self.x11;
                e.ssh.x11_trusted = self.x11 && self.x11_trusted;
                e.ssh.agent_forwarding = self.agent;
                e.ssh.engine = self.engine;
                e.ssh.remote_command = none_if_empty(self.text(&self.remote_cmd, cx));
                e.ssh.keepalive_secs = parse_num("keepalive", &self.text(&self.keepalive, cx))?;
                e.ssh.connect_timeout_secs = parse_num("连接超时", &self.text(&self.timeout, cx))?;
                self.build_proxy(&mut e, cx)?;
                let t = connect::from_entry(&e)?;
                if t.is_builtin()
                    && let Some(m) = connect::builtin_unsupported(&e.ssh)
                {
                    return Err(m);
                }
                e.name = none_if_empty(self.text(&self.name, cx)).unwrap_or_else(|| t.label());
            }
        }
        Ok(e)
    }

    /// The proxy fields into `e.ssh` (validated again by `connect::from_entry`).
    fn build_proxy(&self, e: &mut Entry, cx: &App) -> Result<(), String> {
        e.ssh.proxy = None;
        e.ssh.proxy_command = Vec::new();
        let kind = match self.proxy_mode {
            ProxyMode::None => return Ok(()),
            ProxyMode::Command => {
                let argv = connect::split_args(&self.text(&self.proxy_cmd, cx))?;
                if argv.is_empty() {
                    return Err("代理命令：输入程序及参数".into());
                }
                e.ssh.proxy_command = argv;
                return Ok(());
            }
            ProxyMode::Socks5 => ProxyKind::Socks5,
            ProxyMode::Http => ProxyKind::Http,
        };
        let host = self.text(&self.proxy_host, cx).trim().to_string();
        if host.is_empty() {
            return Err("请输入代理主机".into());
        }
        let port =
            parse_num::<u16>("代理端口", &self.text(&self.proxy_port, cx))?.unwrap_or(match kind {
                ProxyKind::Socks5 => 1080,
                ProxyKind::Http => 3128,
            });
        e.ssh.proxy = Some(Proxy {
            kind,
            host,
            port,
            username: none_if_empty(self.text(&self.proxy_user, cx).trim().to_string()),
            credential: self.proxy_credential.clone(),
        });
        Ok(())
    }

    fn risky_changes(&self, new: &Entry) -> Vec<String> {
        risky_changes(&self.base, new, self.is_new)
    }

    fn save(&mut self, connect: bool, cx: &mut Context<Self>) {
        match self.build(cx) {
            Ok(entry) => {
                let risky = self.risky_changes(&entry);
                if needs_confirm(&risky, self.confirm.as_deref()) {
                    // The first Save shows exactly what changes; only a second Save of the same changes goes through
                    // (UI_SPEC §5). The buttons then read "Confirm …" so the second step is visible (S13.02).
                    self.error = None;
                    self.confirm = Some(risky);
                    cx.notify();
                    return;
                }
                cx.emit(EditorEvent::Save {
                    entry: Box::new(entry),
                    connect,
                })
            }
            Err(e) => {
                self.error = Some(e);
                cx.notify();
            }
        }
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        match k.key.as_str() {
            // The Change password fields take Enter and Escape while they are open.
            "escape" if self.pw_change.is_some() => self.close_password_change(window, cx),
            "enter" if self.pw_change.is_some() && !k.modifiers.secondary(cx) => {
                self.save_password(window, cx)
            }
            "escape" => cx.emit(EditorEvent::Cancel),
            "enter" if k.modifiers.secondary(cx) => self.save(k.modifiers.shift, cx),
            "tab" => self.move_focus(!k.modifiers.shift, window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    /// What [`tab_order`] needs to know about the form as it is now.
    fn shape(&self, cx: &App) -> Shape {
        let pw_listed = self
            .credential
            .as_ref()
            .is_some_and(|id| self.credentials.iter().any(|(i, _)| i == id));
        // `password_actions`: shown for a listed credential, or with a notice after Forget.
        let pw_shown = self.credential.is_some() && (pw_listed || self.pw_notice.is_some());
        let raw_log = match self.log_format {
            Some(f) => f == LogFormat::Raw,
            None => self.app_log.format == crate::app_settings::LogFormat::Raw,
        };
        Shape {
            kind: self.kind,
            page: self.page,
            ports_listed: matches!(&self.ports, Some(Ok(p)) if !p.is_empty()),
            via_search: !self
                .tunnel_via
                .as_deref()
                .is_some_and(|id| self.tunnel_hosts.iter().any(|(i, _)| i == id)),
            pw_listed,
            pw_fields: pw_shown && self.pw_change.is_some(),
            engine_hint: cfg!(windows)
                && self.kind == Kind::Ssh
                && pw_listed
                && self.engine == Engine::System,
            x11: self.x11,
            builtin: self.engine == Engine::Builtin,
            proxy: self.proxy_mode,
            folders: !self.folders.is_empty(),
            putty: myxterm_sessionlog::has_putty_codes(&self.text(&self.log_template, cx)),
            raw_log,
            copy_cmd: self.error.is_none() && self.confirm.is_none() && self.preview(cx).is_some(),
            env_custom: self.env_custom,
        }
    }

    fn entity(&self, f: Field) -> Option<&Entity<TextInput>> {
        Some(match f {
            Field::Host => &self.host,
            Field::User => &self.user,
            Field::Port => &self.port,
            Field::TelnetPort => &self.telnet_port,
            Field::RdpPort => &self.rdp_port,
            Field::VncPort => &self.vnc_port,
            Field::Workdir => &self.workdir,
            Field::SerialPort => &self.serial_port,
            Field::Baud => &self.baud,
            Field::ViaQuery => &self.via_query,
            // Secret fields are not text inputs: see `secret_entity`.
            Field::PwSecret | Field::PwAgain => return None,
            Field::Name => &self.name,
            Field::EnvCustom => &self.env_text,
            Field::Key => &self.key,
            Field::RemoteCmd => &self.remote_cmd,
            Field::Keepalive => &self.keepalive,
            Field::Jump => &self.jump,
            Field::Timeout => &self.timeout,
            Field::ProxyCmd => &self.proxy_cmd,
            Field::ProxyHost => &self.proxy_host,
            Field::ProxyPort => &self.proxy_port,
            Field::ProxyUser => &self.proxy_user,
            Field::BreakMs => &self.break_ms,
            Field::LogFolder => &self.log_folder,
            Field::LogTemplate => &self.log_template,
            Field::Folder => &self.folder,
            Field::Notes => &self.notes,
        })
    }

    /// The two Change password fields.
    fn secret_entity(&self, f: Field) -> Option<&Entity<SecureInput>> {
        let p = self.pw_change.as_ref()?;
        match f {
            Field::PwSecret => Some(&p.secret),
            Field::PwAgain => Some(&p.again),
            _ => None,
        }
    }

    /// The focus handle of a stop: a text field's own, or one the editor keeps for the control.
    fn stop_handle(&self, stop: Stop, cx: &App) -> Option<FocusHandle> {
        match stop {
            Stop::Field(f) => self
                .entity(f)
                .map(|e| e.read(cx).focus_handle(cx))
                .or_else(|| self.secret_entity(f).map(|e| e.read(cx).focus_handle(cx))),
            _ => Some(
                self.handles
                    .borrow_mut()
                    .entry(stop)
                    .or_insert_with(|| cx.focus_handle().tab_stop(true))
                    .clone(),
            ),
        }
    }

    /// Makes `e` the control of `stop`: its focus handle, the standard ring (DES-007 §5), and its painted bounds
    /// recorded so Tab can scroll it into view.
    fn stop<E>(&self, stop: Stop, e: E, cx: &App) -> E
    where
        E: InteractiveElement + Styled + ParentElement,
    {
        self.rendered.borrow_mut().push(stop);
        let bounds = self.stop_bounds.clone();
        let e = match self.stop_handle(stop, cx) {
            Some(h) => e.track_focus(&h),
            None => e,
        };
        e.focus_visible(|s| s.shadow(theme::focus_ring()))
            .relative()
            .child(
                gpui::canvas(
                    move |b, _, _| {
                        bounds.borrow_mut().insert(stop, b);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
    }

    /// A text field, recorded as drawn (its stop is reachable with Tab).
    fn input(&self, f: Field) -> gpui::AnyElement {
        let e = match (self.entity(f), self.secret_entity(f)) {
            (Some(e), _) => e.clone().into_any_element(),
            (None, Some(e)) => e.clone().into_any_element(),
            (None, None) => return div().into_any_element(),
        };
        self.rendered.borrow_mut().push(Stop::Field(f));
        e
    }

    /// Tab / Shift+Tab (S14.01): the next stop of [`tab_order`] that the last frame drew, wrapping within the sheet,
    /// then scrolled into view.
    fn move_focus(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let order: Vec<Stop> = {
            let drawn = self.rendered.borrow();
            tab_order(&self.shape(cx))
                .into_iter()
                .filter(|s| drawn.contains(s))
                .collect()
        };
        let at = order.iter().position(|s| {
            self.stop_handle(*s, cx)
                .is_some_and(|h| h.is_focused(window))
        });
        let Some(next) = step(order.len(), at, forward).map(|i| order[i]) else {
            return;
        };
        if let Some(h) = self.stop_handle(next, cx) {
            window.focus(&h, cx);
        }
        self.reveal(next, cx);
    }

    /// Scrolls the body so `stop` is fully visible (Tab into a control below the fold or under the footer). Controls
    /// keep their bounds from the last frame, which is where they still are.
    fn reveal(&mut self, stop: Stop, cx: &mut Context<Self>) {
        // The header's Close and the footer sit outside the scrolling body.
        if matches!(
            stop,
            Stop::Button(
                Button::Close | Button::CopyCmd | Button::Cancel | Button::Save | Button::Connect
            )
        ) {
            return;
        }
        let bounds = match stop {
            Stop::Field(f) => match self.entity(f) {
                Some(e) => e.read(cx).painted_bounds(),
                None => self
                    .secret_entity(f)
                    .and_then(|e| e.read(cx).painted_bounds()),
            },
            _ => self.stop_bounds.borrow().get(&stop).copied(),
        };
        let Some(field) = bounds else {
            return;
        };
        let view = self.body_scroll.bounds();
        let offset = self.body_scroll.offset();
        let max = self.body_scroll.max_offset().y;
        let y = reveal_offset(
            f32::from(offset.y),
            f32::from(max),
            (f32::from(view.top()), f32::from(view.bottom())),
            (f32::from(field.top()), f32::from(field.bottom())),
        );
        if y != f32::from(offset.y) {
            self.body_scroll.set_offset(gpui::point(offset.x, px(y)));
            cx.notify();
        }
    }

    /// Field label (DES-007 §5.6): 12/500 secondary; "required" spelled out instead of an asterisk.
    fn label(text: &'static str) -> gpui::Div {
        let (name, required) = match text.strip_suffix(" *") {
            Some(n) => (n, true),
            None => (text, false),
        };
        div()
            .flex()
            .items_center()
            .gap_2()
            .text_size(px(size::UI_SECONDARY))
            .font_weight(FontWeight::MEDIUM)
            .text_color(c(color::TEXT_SECONDARY))
            .child(name)
            .when(required, |d| {
                d.child(
                    div()
                        .font_weight(FontWeight::NORMAL)
                        .text_color(c(color::TEXT_TERTIARY))
                        .child("必填"),
                )
            })
    }

    fn field(&self, label: &'static str, f: Field) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .min_w_0()
            .child(Self::label(label))
            .child(self.input(f))
    }

    /// A labelled row on a settings page: label column 150 px, control, optional dim hint.
    fn row(
        label: &'static str,
        control: impl IntoElement,
        hint: Option<&'static str>,
    ) -> gpui::Div {
        div()
            .flex()
            .items_center()
            .gap_3()
            .min_h(px(32.0))
            .child(
                div()
                    .w(px(150.0))
                    .flex_none()
                    .text_size(px(size::UI_TEXT))
                    .text_color(c(color::TEXT_SECONDARY))
                    .child(label),
            )
            // DES-007 §5.9: the hint sits under its control, not in a far-right third column.
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .py_1()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(control)
                    .when_some(hint, |d, h| {
                        d.child(
                            div()
                                .text_size(px(size::UI_SECONDARY))
                                .text_color(c(color::TEXT_TERTIARY))
                                .child(h),
                        )
                    }),
            )
    }

    fn checkbox(
        &self,
        check: Check,
        on: bool,
        text: &'static str,
        warn: Option<&'static str>,
        toggle: impl Fn(&mut Self) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        // DES-007 §5.7: a Tab stop with the standard ring; on = accent fill + white check, off = inset + 3:1 border.
        self.stop(check.into(), div().id(check.id()), cx)
            .flex()
            .items_center()
            .gap_2()
            .h(px(28.0))
            .px_1()
            .rounded(px(size::R_SM))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                toggle(this);
                this.copied = false;
                cx.notify();
            }))
            .child(
                div()
                    .size(px(16.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(size::R_SM))
                    .when(!on, |d| {
                        d.bg(c(color::APP))
                            .border_1()
                            .border_color(c(color::CONTROL_BORDER))
                    })
                    .when(on, |d| {
                        d.bg(c(color::ACCENT_FILL))
                            .child(icon("check", 12.0, color::ON_ACCENT))
                    }),
            )
            .child(
                div()
                    .text_size(px(size::UI_TEXT))
                    .text_color(c(color::TEXT))
                    .child(text),
            )
            .when_some(warn.filter(|_| on), |d, w| {
                d.child(
                    div()
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::WARN))
                        .child(w),
                )
            })
            .into_any_element()
    }

    /// `compact` (a small window, [`editor_fit`]): only the selected type keeps its name; the others are icons with
    /// the name as a tooltip, so all seven stay on screen.
    fn type_tile(
        &self,
        kind: Kind,
        compact: bool,
        _cx: &mut Context<Self>,
    ) -> (gpui::Stateful<gpui::Div>, bool, Pick) {
        let (id, text, sub) = match kind {
            Kind::Ssh => ("kind-ssh", "SSH", "终端与文件"),
            Kind::Local => ("kind-local", "本地", crate::platform::local_label()),
            Kind::Serial => ("kind-serial", "串口", "控制台串口"),
            Kind::Telnet => ("kind-telnet", "Telnet", "unencrypted"),
            Kind::Mosh => ("kind-mosh", "Mosh", "支持网络切换的 SSH"),
            Kind::Rdp => ("kind-rdp", "RDP", "系统客户端"),
            Kind::Vnc => ("kind-vnc", "VNC", "系统查看器"),
        };
        let icon_name = crate::workspace::kind_icon(kind);
        let on = self.kind == kind;
        let _ = sub; // shown once, under the control, for the selected type
        let named = on || !compact;
        // DES-007 §5.9: one segmented control (icon + name) instead of seven outlined two-line tiles.
        let tile = div()
            .id(id)
            .when(named, |d| d.flex_1().min_w_0())
            .when(!named, |d| {
                d.flex_none().tooltip(crate::files_panel::tip(text, &[]))
            })
            .h(px(28.0))
            .px(px(6.0))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(6.0))
            .rounded(px(size::R_MD))
            .cursor_pointer()
            .text_size(px(size::UI_SECONDARY))
            .font_weight(FontWeight::MEDIUM)
            .text_color(c(if on {
                color::TEXT
            } else {
                color::TEXT_SECONDARY
            }))
            .when(on, |d| {
                d.bg(c(color::RAISED))
                    .border_1()
                    .border_color(c(color::BORDER))
                    .shadow(theme::elevation(1))
            })
            .when(!on, |d| d.hover(|s| s.text_color(c(color::TEXT))))
            .child(icon(
                icon_name,
                14.0,
                if on {
                    color::ACCENT
                } else {
                    color::TEXT_TERTIARY
                },
            ))
            .when(named, |d| {
                d.child(
                    div()
                        .min_w_0()
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(text),
                )
            });
        (tile, on, pick(move |this, _, cx| this.set_kind(kind, cx)))
    }

    /// Switches the session type and the settings page that goes with it.
    fn set_kind(&mut self, kind: Kind, cx: &mut Context<Self>) {
        if self.kind == kind {
            return;
        }
        self.kind = kind;
        self.error = None;
        // Switching type while on the Logging page stays there when the new type logs too.
        let keep = self.page == Page::Logging && logs(kind);
        match kind {
            Kind::Local => {
                if !keep {
                    self.page = Page::Bookmark;
                }
                self.scan_shells(cx);
            }
            Kind::Serial => {
                if !keep {
                    self.page = Page::Serial;
                }
                self.scan_ports(cx);
            }
            Kind::Telnet | Kind::Rdp | Kind::Vnc => {
                if !keep {
                    self.page = Page::Bookmark;
                }
            }
            Kind::Ssh => {
                if matches!(self.page, Page::Serial | Page::Bookmark) {
                    self.page = Page::Advanced;
                }
            }
            Kind::Mosh => {
                if matches!(self.page, Page::Serial | Page::Network) {
                    self.page = Page::Advanced;
                }
            }
        }
    }

    /// A click on a type tile goes on to that type's first field (the arrow keys stay on the type row).
    fn focus_first_field(&self, window: &mut Window, cx: &mut Context<Self>) {
        let f = match self.kind {
            Kind::Local => &self.workdir,
            Kind::Serial => &self.serial_port,
            Kind::Ssh | Kind::Telnet | Kind::Rdp | Kind::Vnc | Kind::Mosh => &self.host,
        };
        window.focus(&f.focus_handle(cx), cx);
    }

    fn page_tab(
        &self,
        page: Page,
        text: &'static str,
        _cx: &mut Context<Self>,
    ) -> (gpui::Stateful<gpui::Div>, bool, Pick) {
        let on = self.page == page;
        let tab = div()
            .id(text)
            .h(px(32.0))
            .px_3()
            .flex()
            .items_center()
            .cursor_pointer()
            .text_size(px(size::UI_TEXT))
            .text_color(c(if on {
                color::TEXT
            } else {
                color::TEXT_SECONDARY
            }))
            .when(on, |d| d.font_weight(FontWeight::SEMIBOLD))
            .border_b_2()
            .border_color(c(if on { color::ACCENT } else { color::SURFACE }))
            .hover(|s| s.text_color(c(color::TEXT)))
            .child(text);
        (tab, on, pick(move |this, _, _| this.page = page))
    }

    fn pick_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("使用此密钥".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let shown = match (crate::platform::home_dir(), path.to_str()) {
                (Some(h), Some(p)) => match p.strip_prefix(&*h.to_string_lossy()) {
                    Some(rest) => format!("~{rest}"),
                    None => p.to_string(),
                },
                _ => path.to_string_lossy().into_owned(),
            };
            let _ = this.update(cx, |this, cx| {
                this.key.update(cx, |k, cx| k.set_text(&shown, cx))
            });
        })
        .detach();
    }

    fn page_body(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let body = div().flex().flex_col().gap_1().pt_3();
        match self.page {
            Page::Advanced => body
                .child(Self::row(
                    "私钥",
                    div()
                        .flex()
                        .gap_2()
                        .child(div().flex_1().min_w_0().child(self.input(Field::Key)))
                        .child(
                            self.stop(Button::PickKey.into(), Workspace::button("pick-key", "key", "选择…", false), cx)
                                .h(px(28.0))
                                .on_click(cx.listener(|this, _, window, cx| this.pick_key(window, cx))),
                        ),
                    None,
                ))
                .when(self.kind == Kind::Mosh, |d| {
                    d.child(
                        div()
                            .pl(px(162.0))
                            .pt_1()
                            .text_size(px(size::UI_SECONDARY))
                            .text_color(c(color::TEXT_TERTIARY))
                            .child("Mosh signs in with ssh (keys, agent, or a password typed in the tab), then switches to UDP 60000–61000. The host needs mosh-server; jump hosts aren't supported."),
                    )
                })
                .when(self.kind == Kind::Ssh, |d| d
                .child(Self::row("远程命令", self.input(Field::RemoteCmd), None))
                .child(Self::row("保活间隔（秒）", div().w(px(96.0)).child(self.input(Field::Keepalive)), Some("空闲时发送探测包")))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_x_6()
                        .pl(px(162.0))
                        .child(self.checkbox(Check::Compress, self.compression, "压缩", None, |t| t.compression = !t.compression, cx))
                        .child(self.checkbox(Check::X11, self.x11, "X11 转发", None, |t| t.x11 = !t.x11, cx))
                        .child(self.checkbox(
                            Check::Agent,
                            self.agent,
                            "代理转发",
                            Some("连接期间远程主机可以使用您的密钥"),
                            |t| t.agent = !t.agent,
                            cx,
                        )),
                )
                .when(self.x11, |d| {
                    d.child(
                        div()
                            .pl(px(162.0))
                            .flex()
                            .flex_col()
                            .child(self.checkbox(
                                Check::X11Trusted,
                                self.x11_trusted,
                                "可信 X11 转发",
                                Some("远程 X 程序将获得对显示器、其他窗口、键盘输入和屏幕的完整访问权限"),
                                |t| t.x11_trusted = !t.x11_trusted,
                                cx,
                            ))
                            .child(
                                div()
                                    .text_size(px(size::UI_SECONDARY))
                                    .text_color(c(color::TEXT_TERTIARY))
                                    .child(X11_HINT),
                            ),
                    )
                })
                .child(
                    div()
                        .pl(px(162.0))
                        .pt_2()
                        .flex()
                        .flex_col()
                        .child(self.checkbox(
                            Check::Engine,
                            self.engine == Engine::Builtin,
                            "使用 MyXterm 内置 SSH 引擎",
                            None,
                            |t| {
                                t.engine = match t.engine {
                                    Engine::Builtin => Engine::System,
                                    Engine::System => Engine::Builtin,
                                }
                            },
                            cx,
                        ))
                        .child(
                            div()
                                .text_size(px(size::UI_SECONDARY))
                                .text_color(c(color::TEXT_TERTIARY))
                                .child(engine_hint(self.engine)),
                        ),
                ))
                .into_any_element(),
            Page::Network => body
                .child(Self::row("跳板主机", self.input(Field::Jump), Some("按连接顺序填写 ProxyJump")))
                .child(Self::row("连接超时（秒）", div().w(px(96.0)).child(self.input(Field::Timeout)), None))
                .child(self.proxy_group(cx))
                .into_any_element(),
            Page::Serial => {
                let mut presets = Vec::new();
                for (i, p) in myxterm_serial::PRESETS.iter().enumerate() {
                    let settings = p.settings;
                    let on = crate::backends::line_settings(&SerialOptions {
                        baud: self.base.serial.baud,
                        data_bits: self.data_bits,
                        parity: self.parity,
                        stop_bits: self.stop_bits,
                        flow: self.flow,
                        ..SerialOptions::default()
                    }) == settings
                        && self.text(&self.baud, cx).trim().is_empty();
                    presets.push((
                        Self::chip(
                            SharedString::from(format!("preset-{i}")),
                            format!("{} · {}", p.name, settings.summary()),
                            on,
                            cx,
                        ),
                        on,
                        pick(move |this, _, cx| {
                            let o = crate::backends::from_line_settings(String::new(), &settings);
                            this.base.serial.baud = o.baud;
                            this.data_bits = o.data_bits;
                            this.parity = o.parity;
                            this.stop_bits = o.stop_bits;
                            this.flow = o.flow;
                            this.baud.update(cx, |b, cx| b.set_text("", cx));
                            this.error = None;
                        }),
                    ));
                }
                let presets =
                    self.choices(Group::Presets, div().flex().flex_wrap().gap_2(), presets, cx);
                body.child(Self::row("预设", presets, None))
                    .child(Self::row(
                        "BREAK 持续时间（毫秒）",
                        div().w(px(96.0)).child(self.input(Field::BreakMs)),
                        Some("在标签页中发送 BREAK，默认 250 毫秒"),
                    ))
                    .child(
                        div()
                            .pl(px(162.0))
                            .pt_1()
                            .text_size(px(size::UI_SECONDARY))
                            .text_color(c(color::TEXT_TERTIARY))
                            .child(if cfg!(target_os = "linux") {
                                "厂商预设值参照各厂商的控制台文档。Linux 上需加入 dialout 组（Arch 上为 uucp）才能使用串口。"
                            } else {
                                "厂商预设值参照各厂商的控制台文档。"
                            }),
                    )
                    .into_any_element()
            }
            Page::Logging => self.logging_page(cx),
            Page::Bookmark => {
                let folder = self.text(&self.folder, cx);
                let mut chips = Vec::new();
                for f in self.folders.iter().take(12) {
                    let f2 = f.clone();
                    chips.push((
                        div()
                            .id(gpui::SharedString::from(format!("fold-{f}")))
                            .h(px(22.0))
                            .px_2()
                            .flex()
                            .items_center()
                            .gap_1()
                            .rounded(px(size::R_SM))
                            .bg(c(color::RAISED))
                            .cursor_pointer()
                            .hover(|s| s.bg(c(color::HOVER)))
                            .text_size(px(size::UI_SECONDARY))
                            .text_color(c(color::TEXT_SECONDARY))
                            .child(icon("folder", 12.0, color::TEXT_TERTIARY))
                            .child(f.clone()),
                        folder.trim() == f,
                        pick(move |this, _, cx| {
                            this.folder.update(cx, |i, cx| i.set_text(&f2, cx));
                        }),
                    ));
                }
                let chips = (!chips.is_empty()).then(|| {
                    self.choices(Group::Folders, div().flex().flex_wrap().gap_1(), chips, cx)
                });
                body.child(Self::row("文件夹", self.input(Field::Folder), None))
                    .children(chips.map(|g| div().pl(px(162.0)).pt_1().child(g)))
                    .child(Self::row("备注", self.input(Field::Notes), None))
                    .child(div().pl(px(162.0)).child(self.checkbox(
                        Check::Favorite,
                        self.favorite,
                        "收藏（置顶显示在主机列表中）",
                        None,
                        |t| t.favorite = !t.favorite,
                        cx,
                    )))
                    .into_any_element()
            }
        }
    }

    /// Environment chips. They live in Basic settings (DES-005): the environment is part of what the host is.
    /// Environment as a segmented control (DES-007 §5.7): the chosen environment takes its own tint, so picking
    /// PROD visibly turns the control red.
    fn env_chips(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        // Built-ins first, then the custom labels (Settings > Hosts > Environment labels), then "Custom…": any other
        // name, typed in the field it reveals (a tag this session already has that is neither opens there, kept).
        let mut choices: Vec<Option<String>> =
            ENVIRONMENTS.iter().map(|e| e.map(str::to_string)).collect();
        let labels = myxterm_sessions::env_labels::installed();
        choices.extend(labels.labels().iter().map(|l| Some(l.name.clone())));
        let envs = div()
            .flex()
            .flex_wrap()
            .p(px(2.0))
            .gap(px(2.0))
            .rounded(px(size::R_LG))
            .bg(c(if theme::theme() == theme::Theme::Light {
                color::HOVER
            } else {
                color::APP
            }));
        let mut items = Vec::new();
        let custom_at = choices.len();
        // One chip lit: the first that matches (a label named "Live" is also the PROD chip's word).
        let mut lit = self.env_custom;
        for (i, env) in choices.into_iter().enumerate() {
            let on = !lit
                && match (self.env.as_deref(), env.as_deref()) {
                    (None, None) => true,
                    (Some(a), Some(b)) => same_env(a, b),
                    _ => false,
                };
            lit |= on;
            let col = env
                .as_deref()
                .and_then(|e| crate::workspace::env_style(Some(e)))
                .map(|(col, _)| col);
            let text_col = match col {
                Some(color::PROD) => color::PROD_TEXT,
                Some(cl) => cl,
                None => color::TEXT,
            };
            let label = env
                .as_deref()
                .map_or_else(|| "无".to_string(), crate::workspace::env_label);
            let chip = div()
                .id(("env-chip", i))
                .h(px(24.0))
                .px(px(10.0))
                .flex()
                .items_center()
                .rounded(px(size::R_MD))
                .cursor_pointer()
                .text_size(px(size::UI_SECONDARY))
                .font_weight(FontWeight::MEDIUM)
                .map(|d| match (on, col) {
                    (true, Some(cl)) => d.bg(theme::tint(cl)).text_color(c(text_col)),
                    (true, None) => d
                        .bg(c(color::RAISED))
                        .border_1()
                        .border_color(c(color::BORDER))
                        .text_color(c(color::TEXT)),
                    (false, _) => d
                        .text_color(c(color::TEXT_SECONDARY))
                        .hover(|s| s.text_color(c(color::TEXT))),
                })
                .child(label);
            items.push((
                chip,
                on,
                pick(move |this, _, _| {
                    this.env = env.clone();
                    this.env_custom = false;
                    // Like a typed edit: a pending "Save again to confirm" was about the old choice.
                    this.confirm = None;
                }),
            ));
        }
        // "Custom…" takes the tint of what its field holds: PROD red for "live", neutral for "QA".
        let custom_col = self
            .env
            .as_deref()
            .filter(|_| self.env_custom)
            .and_then(|e| crate::workspace::env_style(Some(e)))
            .map(|(col, _)| col);
        let on = self.env_custom;
        let chip = div()
            .id(("env-chip", custom_at))
            .h(px(24.0))
            .px(px(10.0))
            .flex()
            .items_center()
            .rounded(px(size::R_MD))
            .cursor_pointer()
            .text_size(px(size::UI_SECONDARY))
            .font_weight(FontWeight::MEDIUM)
            .map(|d| match (on, custom_col) {
                (true, Some(color::PROD)) => d
                    .bg(theme::tint(color::PROD))
                    .text_color(c(color::PROD_TEXT)),
                (true, _) => d
                    .bg(c(color::RAISED))
                    .border_1()
                    .border_color(c(color::BORDER))
                    .text_color(c(color::TEXT)),
                (false, _) => d
                    .text_color(c(color::TEXT_SECONDARY))
                    .hover(|s| s.text_color(c(color::TEXT))),
            })
            .child("自定义…");
        items.push((
            chip,
            on,
            pick(|this, window, cx| {
                if !this.env_custom {
                    this.env_custom = true;
                    this.env = custom_env(&this.env_text.read(cx).text());
                    this.confirm = None;
                }
                // Straight to the name; arrow keys put focus back on the chips (`choices`).
                window.focus(&this.env_text.focus_handle(cx), cx);
            }),
        ));
        self.choices(Group::Env, envs, items, cx)
    }

    /// Under the environment chips while "Custom…" is picked and its name is one of the production words: that name
    /// is PROD everywhere (red plate, every PROD guard), so the editor says so.
    fn env_custom_note(&self) -> Option<gpui::Div> {
        let env = self.env.as_deref().filter(|_| self.env_custom)?;
        myxterm_sessions::is_prod_env(env).then(|| {
            div()
                .text_size(px(size::UI_SECONDARY))
                .text_color(c(color::PROD_TEXT))
                .child("视为生产环境")
        })
    }

    /// The chosen credential's index row (no keychain access): id, label, a password (not a key passphrase), held by a
    /// password manager.
    fn chosen_credential(&self) -> Option<(String, String, bool, bool)> {
        let id = self.credential.clone()?;
        let store = crate::credentials_view::open_store().ok()?;
        let row = store.get(&id)?;
        Some((
            id,
            row.label.clone(),
            row.kind == myxterm_vault::Kind::Password,
            row.provider.is_some(),
        ))
    }

    fn open_password_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let change = PasswordChange::new(cx);
        window.focus(&change.secret.focus_handle(cx), cx);
        self.pw_change = Some(change);
        self.pw_forget_armed = false;
        self.pw_notice = None;
        cx.notify();
    }

    /// Closes the Change password fields and wipes what was typed.
    fn close_password_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.pw_change.take() {
            p.clear(cx);
            // Back to Change password (it shows again), else the sign-in choice: never to the sheet itself, where
            // the next Tab would start over at the top (S14.01).
            let back: Stop = if self.shape(cx).pw_listed {
                Button::PwChange.into()
            } else {
                Group::SignIn.into()
            };
            if let Some(h) = self.stop_handle(back, cx) {
                window.focus(&h, cx);
            }
        }
        cx.notify();
    }

    /// Saves the typed password as the chosen credential's new secret, on the vault thread (BUG-019). The fields are
    /// wiped at once, whatever happens. A secret marked rejected may be sent again afterwards.
    fn save_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pw_busy.is_some() {
            return;
        }
        let Some(p) = &self.pw_change else { return };
        // "Type it again" is compared inside the fields; the value leaves only as the vault's zeroizing secret.
        let secret = match p.take(cx) {
            Ok(s) => s,
            Err(why) => {
                self.pw_notice = Some((why.into(), true));
                window.focus(&p.secret.focus_handle(cx), cx);
                cx.notify();
                return;
            }
        };
        let Some((id, label, _, external)) = self.chosen_credential() else {
            self.pw_notice = Some(("此凭据已不存在。".into(), true));
            cx.notify();
            return;
        };
        if external {
            self.pw_notice = Some((
                "此密码由密码管理器保存，请在密码管理器中修改。".into(),
                true,
            ));
            cx.notify();
            return;
        }
        let store = crate::credentials_view::store_name();
        self.run_password_job(
            format!("Saving the new password of \u{201c}{label}\u{201d} in the {store}\u{2026}"),
            move || crate::password_change::rotate_blocking(&id, &secret),
            move |this, r, window, cx| match r {
                Ok(()) => {
                    this.close_password_change(window, cx);
                    this.pw_notice =
                        Some((crate::password_change::saved_text(&label, store), false));
                }
                Err(e) => this.pw_notice = Some((crate::password_change::not_saved_text(&e), true)),
            },
            window,
            cx,
        );
    }

    /// "Forget password": the first press arms it, the second deletes the credential from the OS store (on the vault
    /// thread) and clears it from this session (Save the session to keep that).
    fn forget_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pw_busy.is_some() {
            return;
        }
        if !self.pw_forget_armed {
            self.pw_forget_armed = true;
            self.pw_notice = None;
            cx.notify();
            return;
        }
        self.pw_forget_armed = false;
        let Some((id, label, _, _)) = self.chosen_credential() else {
            self.pw_notice = Some(("此凭据已不存在。".into(), true));
            cx.notify();
            return;
        };
        let store = crate::credentials_view::store_name();
        let job_id = id.clone();
        self.run_password_job(
            format!("Removing \u{201c}{label}\u{201d} from the {store}\u{2026}"),
            move || {
                let _one_at_a_time = crate::vault_io::write_lock();
                let mut s = crate::credentials_view::open_store()?;
                let gone = s.delete(&job_id).map_err(|e| e.to_string());
                crate::vault_io::forget_details(&job_id);
                gone.map(|_| ())
            },
            move |this, r, window, cx| match r {
                Ok(()) => {
                    this.close_password_change(window, cx);
                    this.credentials.retain(|(i, _)| *i != id);
                    if this.credential.as_deref() == Some(id.as_str()) {
                        this.credential = None;
                    }
                    this.pw_notice = Some((
                        format!(
                            "Forgot \u{201c}{label}\u{201d}: it was removed from the {store}, for every session that used it. Save this session to keep it without a stored password."
                        ),
                        false,
                    ));
                }
                Err(e) => {
                    this.pw_notice = Some((format!("Not forgotten: {e}."), true))
                }
            },
            window,
            cx,
        );
    }

    /// Runs a Change / Forget job on the vault thread; says after [`crate::vault_io::STORE_TIMEOUT`] that the store
    /// hasn't answered and keeps waiting; `done` runs on the UI thread.
    fn run_password_job(
        &mut self,
        busy: String,
        job: impl FnOnce() -> Result<(), String> + Send + 'static,
        done: impl FnOnce(&mut Self, Result<(), String>, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pw_busy = Some(busy);
        self.pw_notice = None;
        self._pw_task = Some(crate::password_change::run_job(
            window,
            cx,
            job,
            |v: &mut Self, cx| {
                v.pw_busy = Some(crate::vault_io::slow_text(
                    crate::credentials_view::store_name(),
                ));
                cx.notify();
            },
            move |v, result, window, cx| {
                v.pw_busy = None;
                v._pw_task = None;
                done(v, result, window, cx);
                cx.emit(EditorEvent::CredentialsChanged);
                cx.notify();
            },
        ));
        cx.notify();
    }

    /// Change password / Forget password for the chosen stored credential (GitHub Discussion #87), and their state.
    fn password_actions(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let id = self.credential.as_ref()?;
        if !self.credentials.iter().any(|(i, _)| i == id) && self.pw_notice.is_none() {
            return None;
        }
        let what = "password";
        let busy = self.pw_busy.is_some();
        let mut col = div().flex().flex_col().gap(px(6.0));
        if self.credentials.iter().any(|(i, _)| i == id) {
            let mut row = div().flex().flex_wrap().items_center().gap_2();
            if self.pw_change.is_none() {
                row = row.child(
                    self.stop(
                        Button::PwChange.into(),
                        Workspace::button("pw-change", "refresh", "修改密码…", false),
                        cx,
                    )
                    .h(px(26.0))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.open_password_change(window, cx)),
                    ),
                );
            }
            row = row.child(
                self.stop(
                    Button::PwForget.into(),
                    Workspace::button(
                        "pw-forget",
                        "close",
                        if self.pw_forget_armed {
                            "再次点击，确认从所有会话中移除此密码"
                        } else {
                            "忘记密码"
                        },
                        false,
                    ),
                    cx,
                )
                .h(px(26.0))
                .when(self.pw_forget_armed, |d| d.text_color(c(color::ERROR)))
                .on_click(cx.listener(|this, _, window, cx| this.forget_password(window, cx))),
            );
            col = col.child(row);
            if self.pw_forget_armed {
                col = col.child(
                    div()
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::WARN))
                        .child(format!(
                            "This removes the stored {what} from the {} for every session that uses it; they ask for it again.",
                            crate::credentials_view::store_name()
                        )),
                );
            }
        }
        if self.pw_change.is_some() {
            col =
                col.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(div().w(px(200.0)).child(self.input(Field::PwSecret)))
                        .child(div().w(px(200.0)).child(self.input(Field::PwAgain)))
                        .child(
                            self.stop(
                                Button::PwSave.into(),
                                Workspace::button(
                                    "pw-save",
                                    "lock",
                                    if busy {
                                        "正在保存…"
                                    } else {
                                        "保存新密码"
                                    },
                                    true,
                                ),
                                cx,
                            )
                            .h(px(26.0))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.save_password(window, cx)),
                            ),
                        )
                        .child(
                            self.stop(
                                Button::PwCancel.into(),
                                Workspace::button("pw-cancel", "close", "取消", false),
                                cx,
                            )
                            .h(px(26.0))
                            .on_click(cx.listener(
                                |this, _, window, cx| this.close_password_change(window, cx),
                            )),
                        ),
                );
        }
        if let Some(b) = &self.pw_busy {
            col = col.child(
                div()
                    .id("pw-busy")
                    .role(gpui::Role::Status)
                    .aria_label(b.clone())
                    .text_size(px(size::UI_SECONDARY))
                    .text_color(c(color::TEXT_SECONDARY))
                    .child(b.clone()),
            );
        } else if let Some((n, failed)) = &self.pw_notice {
            col = col.child(
                div()
                    .id("pw-notice")
                    .role(if *failed {
                        gpui::Role::Alert
                    } else {
                        gpui::Role::Status
                    })
                    .aria_label(n.clone())
                    .text_size(px(size::UI_SECONDARY))
                    .text_color(c(if *failed { color::WARN } else { color::OK }))
                    .child(n.clone()),
            );
        }
        Some(col.into_any_element())
    }

    /// "Sign in with": SSH keys/agent (default) or a named credential from the Credentials tab.
    fn credential_picker(&self, cx: &mut Context<Self>) -> gpui::Div {
        let chip = |id: Option<String>, label: String, on: bool| {
            let key = gpui::SharedString::from(format!("cred-{}", id.as_deref().unwrap_or("-")));
            let chip = div()
                .id(key)
                .h(px(26.0))
                .px_2()
                .flex()
                .items_center()
                .gap_1()
                .rounded(px(size::R_MD))
                .cursor_pointer()
                .bg(c(if on { color::SELECTED } else { color::HOVER }))
                .hover(|s| s.bg(c(color::HOVER)))
                .text_size(px(size::UI_SECONDARY))
                .text_color(c(color::TEXT))
                .child(icon(
                    if on { "check" } else { "key" },
                    12.0,
                    color::TEXT_SECONDARY,
                ))
                .child(label);
            let pick = pick(move |this, window, cx| {
                if this.credential != id {
                    this.close_password_change(window, cx);
                    this.pw_forget_armed = false;
                    this.pw_notice = None;
                }
                this.credential = id.clone();
                this.confirm = None;
            });
            (chip, on, pick)
        };
        let ssh = self.kind == Kind::Ssh;
        let rdp = self.kind == Kind::Rdp;
        let mut items = vec![chip(
            None,
            if ssh {
                "SSH 密钥 / 代理".into()
            } else if rdp {
                "输入密码".into()
            } else {
                "无（手动输入）".into()
            },
            self.credential.is_none(),
        )];
        for (id, label) in self.credentials.iter().take(12) {
            let on = self.credential.as_deref() == Some(id.as_str());
            items.push(chip(Some(id.clone()), label.clone(), on));
        }
        let row = self.choices(Group::SignIn, div().flex().flex_wrap().gap_2(), items, cx);
        let missing = self
            .credential
            .as_ref()
            .is_some_and(|id| !self.credentials.iter().any(|(i, _)| i == id));
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(Self::label("登录方式"))
            .child(row)
            .child(
                div()
                    .text_size(px(size::UI_SECONDARY))
                    .text_color(c(if missing { color::WARN } else { color::TEXT_TERTIARY }))
                    .child(if missing {
                        "此会话的凭据已不存在，请选择其他凭据或使用密钥。"
                    } else if rdp {
                        "RDP in a tab only: the credential's password is sent for you inside Network Level Authentication, after the server's certificate is verified. The system client always asks itself."
                    } else if !ssh {
                        TELNET_SAVED_HINT
                    } else if self.credentials.is_empty() {
                        "可在“工具 → 凭据”中添加登录信息，密码等机密信息保存在系统凭据存储中。"
                    } else if self.engine == Engine::Builtin {
                        "Built-in SSH engine: the credential's login name is used when Username is empty, and its password is sent for you once, at this host's own password prompt (a jump host uses its own saved session's credential, never this one). Without a credential, the sign-in card offers \u{201c}Remember this password\u{201d}."
                    } else if cfg!(unix) {
                        "System OpenSSH: the credential's login name is used when Username is empty. With OpenSSH 8.4 or newer its password is sent for you once, at ssh's own password prompt for this host, when the host key was already in known_hosts, and that prompt's card offers \u{201c}Remember this password\u{201d}. Jump hosts and keyboard-interactive questions are asked in the terminal, never stored."
                    } else {
                        "System OpenSSH on Windows: the credential's login name is used when Username is empty; ssh asks for the password in the terminal, and stored or remembered passwords aren't used. The built-in SSH engine (Advanced) uses them."
                    }),
            )
            .children(self.password_actions(cx))
            .when(cfg!(windows) && ssh && self.credential.is_some() && !missing && self.engine == Engine::System, |d| {
                d.child(
                    self.stop(Button::EngineHint.into(), div().id("engine-hint"), cx)
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::WARN))
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.page = Page::Advanced;
                            cx.notify();
                        }))
                        .child("在 Windows 上使用已存密码需启用内置 SSH 引擎，可在“高级 SSH”中开启。"),
                )
            })
    }

    /// "Proxy" (SSH-010): None / SOCKS5 / HTTP / Command, then the fields that apply. In front of the first hop.
    fn proxy_group(&self, cx: &mut Context<Self>) -> gpui::Div {
        let hint = |text: &'static str, warn: bool| {
            div()
                .pl(px(162.0))
                .text_size(px(size::UI_SECONDARY))
                .text_color(c(if warn {
                    color::WARN
                } else {
                    color::TEXT_TERTIARY
                }))
                .child(text)
        };
        let mode = div().pl(px(162.0)).pt_2().child(self.chip_group(
            Group::ProxyMode,
            "代理",
            &[
                (ProxyMode::None, "无"),
                (ProxyMode::Socks5, "SOCKS5"),
                (ProxyMode::Http, "HTTP CONNECT"),
                (ProxyMode::Command, "命令"),
            ],
            self.proxy_mode,
            |t, m| t.proxy_mode = m,
            cx,
        ));
        let mut g = div().flex().flex_col().gap_1().child(mode);
        match self.proxy_mode {
            ProxyMode::None => {}
            ProxyMode::Command => {
                g = g
                    .child(Self::row("代理命令", self.input(Field::ProxyCmd), Some("程序及参数；包含空格的参数请加引号；%h %p %r 分别表示主机、端口和用户")))
                    .child(hint(
                        if self.engine == Engine::Builtin {
                            "直接运行程序，各参数按原样传入。会话关闭时停止程序。"
                        } else {
                            "System ssh hands it to MyXterm's helper, which starts it directly: your shell never sees the words. Jump hosts need the built-in engine."
                        },
                        false,
                    ));
            }
            ProxyMode::Socks5 | ProxyMode::Http => {
                g = g
                    .child(Self::row("代理主机", self.input(Field::ProxyHost), None))
                    .child(Self::row(
                        "代理端口",
                        div().w(px(96.0)).child(self.input(Field::ProxyPort)),
                        Some(if self.proxy_mode == ProxyMode::Socks5 {
                            "留空时使用 1080"
                        } else {
                            "留空时使用 3128"
                        }),
                    ))
                    .child(Self::row("代理用户名", self.input(Field::ProxyUser), None));
                if self.engine == Engine::Builtin {
                    g = g.child(
                        div()
                            .pl(px(162.0))
                            .pt_1()
                            .child(self.proxy_credential_picker(cx)),
                    );
                    g = g.child(hint(
                        "Proxy sign-in isn't encrypted: the credential must list the proxy host exactly and be marked \"May be sent unencrypted\" in Credentials. Never used for PROD sessions.",
                        false,
                    ));
                } else {
                    g = g.child(hint(
                        "代理的用户名和密码认证需要内置 SSH 引擎，可在“高级 SSH”中开启。",
                        !self.text(&self.proxy_user, cx).trim().is_empty()
                            || self.proxy_credential.is_some(),
                    ));
                }
                g = g.child(hint(
                    if self.proxy_mode == ProxyMode::Socks5 {
                        "由代理解析主机名。使用跳板机时（仅限内置引擎），代理连接第一台跳板机。"
                    } else {
                        "使用跳板机时（仅限内置引擎），代理连接第一台跳板机。"
                    },
                    false,
                ));
            }
        }
        g
    }

    /// The proxy password: none, or a named credential (its secret is read only while connecting).
    fn proxy_credential_picker(&self, cx: &mut Context<Self>) -> gpui::Div {
        let choices = std::iter::once((None, "无密码".to_string())).chain(
            self.credentials
                .iter()
                .take(12)
                .map(|(id, label)| (Some(id.clone()), label.clone())),
        );
        let mut items = Vec::new();
        for (i, (id, label)) in choices.enumerate() {
            let on = self.proxy_credential == id;
            items.push((
                Self::chip(SharedString::from(format!("proxy-cred-{i}")), label, on, cx),
                on,
                pick(move |this, _, _| {
                    this.proxy_credential = id.clone();
                    this.error = None;
                    this.confirm = None;
                }),
            ));
        }
        let row = self.choices(
            Group::ProxyCred,
            div().flex().flex_wrap().gap_2(),
            items,
            cx,
        );
        let missing = self
            .proxy_credential
            .as_ref()
            .is_some_and(|id| !self.credentials.iter().any(|(i, _)| i == id));
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(Self::label("代理密码"))
            .child(row)
            .child(
                div()
                    .text_size(px(size::UI_SECONDARY))
                    .text_color(c(if missing { color::WARN } else { color::TEXT_TERTIARY }))
                    .child(if missing {
                        "此代理凭据已不存在，请重新选择。"
                    } else {
                        "Sent only to the proxy, never to an SSH server, and not encrypted. The credential's host list must include the proxy host; its login is used when Proxy user is empty."
                    }),
            )
    }

    /// A small toggle chip (serial line settings, ports, presets).
    fn chip(
        id: SharedString,
        label: String,
        on: bool,
        _cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .h(px(24.0))
            .px_2()
            .flex()
            .items_center()
            .flex_none()
            .rounded(px(size::R_MD))
            .cursor_pointer()
            .bg(c(if on { color::SELECTED } else { color::HOVER }))
            .hover(|s| s.bg(c(color::HOVER)))
            .text_size(px(size::UI_SECONDARY))
            .text_color(c(color::TEXT))
            .child(label)
    }

    /// Chips without a label (for a settings-page row), one per value, setting a field when picked. One Tab stop.
    fn chip_row<T: Copy + PartialEq + 'static>(
        &self,
        group: Group,
        values: &[(T, &'static str)],
        current: T,
        set: fn(&mut Self, T),
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let items = self.value_chips(group, values, current, set, cx);
        self.choices(group, div().flex().flex_wrap().gap_1(), items, cx)
    }

    /// One chip per value; picking it sets the field.
    fn value_chips<T: Copy + PartialEq + 'static>(
        &self,
        group: Group,
        values: &[(T, &'static str)],
        current: T,
        set: fn(&mut Self, T),
        cx: &mut Context<Self>,
    ) -> Vec<(gpui::Stateful<gpui::Div>, bool, Pick)> {
        values
            .iter()
            .enumerate()
            .map(|(i, &(v, text))| {
                (
                    Self::chip(
                        SharedString::from(format!("{}-{i}", group.id())),
                        text.to_string(),
                        v == current,
                        cx,
                    ),
                    v == current,
                    pick(move |this, _, _| {
                        set(this, v);
                        this.error = None;
                        this.confirm = None;
                    }),
                )
            })
            .collect()
    }

    /// A segmented control or chip group as ONE Tab stop (S14.01, the WAI-ARIA radio-group pattern): Tab enters and
    /// leaves it, the arrow keys (and Home / End) pick inside it, a click picks the chip under the pointer. The chips
    /// themselves are not Tab stops, so Tab never walks through a group chip by chip.
    fn choices(
        &self,
        group: Group,
        row: gpui::Div,
        items: Vec<(gpui::Stateful<gpui::Div>, bool, Pick)>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let at = items.iter().position(|(_, on, _)| *on);
        let picks: Rc<[Pick]> = items.iter().map(|(_, _, p)| p.clone()).collect();
        let mut row = self
            .stop(group.into(), row.id(group.id()), cx)
            .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, window, cx| {
                let k = &ev.keystroke;
                let Some(own) = this.stop_handle(group.into(), cx) else {
                    return;
                };
                // Only the group itself: a field inside it (the tunnel search) keeps its own keys.
                if !own.is_focused(window) || k.modifiers.modified() {
                    return;
                }
                let Some(i) = arrow_target(k.key.as_str(), at, picks.len()) else {
                    return;
                };
                picks[i](this, window, cx);
                window.focus(&own, cx);
                cx.notify();
                cx.stop_propagation();
            }));
        for (chip, _, pick) in items {
            row = row.child(chip.on_click(cx.listener(move |this, _, window, cx| {
                pick(this, window, cx);
                if group == Group::Kind {
                    this.focus_first_field(window, cx);
                }
                cx.notify();
            })));
        }
        row
    }

    fn hint_line(text: impl Into<SharedString>) -> gpui::Div {
        div()
            .pl(px(162.0))
            .pt_1()
            .text_size(px(size::UI_SECONDARY))
            .text_color(c(color::TEXT_TERTIARY))
            .child(text.into())
    }

    /// The Logging page (TERM-014): PuTTY's Session › Logging and SecureCRT's Log File page, per session. Every
    /// control has an "App setting" state; the preview is the real file name the next connection would get.
    fn logging_page(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let app = &self.app_log;
        let app_fmt_raw = app.format == crate::app_settings::LogFormat::Raw;
        let raw = match self.log_format {
            Some(f) => f == LogFormat::Raw,
            None => app_fmt_raw,
        };
        let mode = self.chip_row(
            Group::LogMode,
            &[
                (
                    LogMode::Follow,
                    if app.enabled {
                        "应用设置（开启）"
                    } else {
                        "应用设置（关闭）"
                    },
                ),
                (LogMode::Always, "始终"),
                (LogMode::Never, "从不"),
            ],
            self.log_mode,
            |t, v| t.log_mode = v,
            cx,
        );
        let if_exists = self.chip_row(
            Group::LogExists,
            &[
                (
                    None,
                    match app.if_exists {
                        LogIfExists::New => "应用设置（新建文件）",
                        LogIfExists::Append => "应用设置（追加）",
                    },
                ),
                (Some(LogIfExists::New), "新建带编号的文件"),
                (Some(LogIfExists::Append), "追加"),
            ],
            self.log_if_exists,
            |t, v| t.log_if_exists = v,
            cx,
        );
        let format = self.chip_row(
            Group::LogFormat,
            &[
                (
                    None,
                    if app_fmt_raw {
                        "应用设置（原始数据）"
                    } else {
                        "应用设置（纯文本）"
                    },
                ),
                (Some(LogFormat::Plain), "纯文本（可显示的输出）"),
                (Some(LogFormat::Raw), "原始字节（全部接收内容）"),
            ],
            self.log_format,
            |t, v| t.log_format = v,
            cx,
        );
        let stamps = self.chip_row(
            Group::LogStamps,
            &[
                (None, "应用设置"),
                (Some(LogStamps::Off), "无"),
                (Some(LogStamps::Local), "本地时间"),
                (Some(LogStamps::Utc), "UTC"),
            ],
            self.log_stamps,
            |t, v| t.log_stamps = v,
            cx,
        );
        let template_text = self.text(&self.log_template, cx);
        let putty = myxterm_sessionlog::has_putty_codes(&template_text);
        let (preview, preview_bad) = match self.log_preview(cx) {
            Ok((p, outside)) => {
                let exists = match self.log_if_exists.unwrap_or(app.if_exists) {
                    LogIfExists::New => "已存在时添加编号",
                    LogIfExists::Append => "已存在时追加",
                };
                let outside = if outside {
                    " · 位于应用日志目录之外"
                } else {
                    ""
                };
                (format!("→ {} ({exists}){outside}", p.display()), false)
            }
            Err(e) => (format!("→ can't log: {e}"), true),
        };
        let local_note = (self.kind == Kind::Local && cfg!(windows))
            .then_some("Windows 暂不支持记录本地 shell 的输出。");
        div()
            .flex()
            .flex_col()
            .gap_1()
            .pt_3()
            .child(Self::row("自动记录日志", mode, None))
            .child(Self::hint_line(
                "“从不”仅关闭自动记录，仍可通过“窗格 › 开始或停止记录”手动操作，并使用下方设置。",
            ))
            .when_some(local_note, |d, n| d.child(Self::hint_line(n)))
            .child(Self::row(
                "文件夹",
                div()
                    .flex()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(self.input(Field::LogFolder)))
                    .child(
                        self.stop(Button::PickLogFolder.into(), Workspace::button("pick-log-folder", "folder", "选择…", false), cx)
                            .h(px(28.0))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.pick_log_folder(window, cx)),
                            ),
                    ),
                None,
            ))
            .child(Self::row(
                "文件名",
                div()
                    .flex()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(self.input(Field::LogTemplate)))
                    .when(putty, |d| {
                        d.child(
                            self.stop(Button::LogPutty.into(), Workspace::button("log-putty", "refresh", "转换 PuTTY 格式代码", false), cx)
                                .h(px(28.0))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let t = myxterm_sessionlog::from_putty(
                                        &this.log_template.read(cx).text(),
                                    );
                                    this.log_template.update(cx, |i, cx| i.set_text(&t, cx));
                                })),
                        )
                    }),
                None,
            ))
            .child(
                div()
                    .pl(px(162.0))
                    .text_size(px(size::UI_SECONDARY))
                    .font_family(theme::MONO_FONT)
                    .text_color(c(if preview_bad {
                        color::WARN
                    } else {
                        color::TEXT_SECONDARY
                    }))
                    .child(preview),
            )
            .child(Self::hint_line(format!(
                "Placeholders: {{folder}} {{session}} {{host}} {{user}} {{port}} {{date}} {{time}} {{year}} {{month}} {{day}} {{pid}}. PuTTY: {}. Names always end in .log or .txt.",
                myxterm_sessionlog::PUTTY_CODES
                    .iter()
                    .map(|(a, b)| format!("{a} = {b}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )))
            .child(Self::row("文件已存在时", if_exists, None))
            .when(self.log_if_exists.unwrap_or(app.if_exists) == LogIfExists::Append, |d| {
                d.child(Self::hint_line(
                    "追加日志会为每次连接写入标题行，不按大小拆分。仅向您拥有的私有文件追加。",
                ))
            })
            .child(Self::row("格式", format, None))
            .child(Self::row(
                "时间戳",
                if raw {
                    div()
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::TEXT_TERTIARY))
                        .child("原始日志不添加时间戳，接收的字节保持原样。")
                        .into_any_element()
                } else {
                    stamps.into_any_element()
                },
                None,
            ))
            .child(Self::hint_line(
                "仅记录接收的输出，不记录您的键盘输入。日志持续写入磁盘，设置在下次连接生效。",
            ))
            .into_any_element()
    }

    /// A labelled group of chips, one per value, that sets a field when picked. One Tab stop.
    fn chip_group<T: Copy + PartialEq + 'static>(
        &self,
        group: Group,
        label: &'static str,
        values: &[(T, &'static str)],
        current: T,
        set: fn(&mut Self, T),
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let items = self.value_chips(group, values, current, set, cx);
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(Self::label(label))
            .child(self.choices(group, div().flex().gap_1(), items, cx))
    }

    fn serial_basic(&self, cx: &mut Context<Self>) -> gpui::Div {
        let current = self.text(&self.serial_port, cx);
        let mut found = Vec::new();
        let status: Option<(String, u32)> = match &self.ports {
            None => Some(("正在查找串口…".into(), color::TEXT_TERTIARY)),
            Some(Err(e)) => Some((format!("无法列出串口：{e}"), color::WARN)),
            Some(Ok(ports)) if ports.is_empty() => Some((
                "未找到串口，请连接控制台线缆后刷新。".into(),
                color::TEXT_TERTIARY,
            )),
            Some(Ok(ports)) => {
                for (i, p) in ports.iter().take(16).enumerate() {
                    let path = p.path.clone();
                    let short = path.rsplit(['/', '\\']).next().unwrap_or(&path).to_string();
                    let on = current.trim() == path;
                    found.push((
                        Self::chip(
                            SharedString::from(format!("port-{i}")),
                            format!("{short} · {}", p.friendly()),
                            on,
                            cx,
                        ),
                        on,
                        pick(move |this, _, cx| {
                            this.serial_port.update(cx, |t, cx| t.set_text(&path, cx));
                            this.error = None;
                        }),
                    ));
                }
                None
            }
        };
        let found = (!found.is_empty()).then(|| {
            self.choices(
                Group::SerialPorts,
                div().flex().flex_wrap().gap_1(),
                found,
                cx,
            )
        });
        let custom = !self.text(&self.baud, cx).trim().is_empty();
        let mut bauds = Vec::new();
        for b in myxterm_serial::BAUD_PRESETS {
            let on = !custom && self.base.serial.baud == b;
            bauds.push((
                Self::chip(
                    SharedString::from(format!("baud-{b}")),
                    b.to_string(),
                    on,
                    cx,
                ),
                on,
                pick(move |this, _, cx| {
                    this.base.serial.baud = b;
                    this.baud.update(cx, |t, cx| t.set_text("", cx));
                    this.error = None;
                }),
            ));
        }
        // The presets are one stop; the custom speed field after them is the next.
        let bauds = div()
            .flex()
            .gap_1()
            .items_center()
            .child(self.choices(Group::Baud, div().flex().gap_1().items_center(), bauds, cx))
            .child(div().w(px(84.0)).child(self.input(Field::Baud)));
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .gap_3()
                    .items_end()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.field("串口 *", Field::SerialPort)),
                    )
                    .child(
                        self.stop(
                            Button::PortsRefresh.into(),
                            Workspace::button("ports-refresh", "refresh", "刷新", false),
                            cx,
                        )
                        .h(px(28.0))
                        .on_click(cx.listener(|this, _, _, cx| this.scan_ports(cx))),
                    ),
            )
            .children(found)
            .children(status.map(|(t, col)| {
                div()
                    .text_size(px(size::UI_SECONDARY))
                    .text_color(c(col))
                    .child(t)
            }))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(Self::label("速率（波特率）"))
                    .child(bauds),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_x_5()
                    .gap_y_2()
                    .child(self.chip_group(
                        Group::DataBits,
                        "数据位",
                        &[(5u8, "5"), (6, "6"), (7, "7"), (8, "8")],
                        self.data_bits,
                        |t, v| t.data_bits = v,
                        cx,
                    ))
                    .child(self.chip_group(
                        Group::Parity,
                        "校验位",
                        &[
                            (Parity::None, "无"),
                            (Parity::Odd, "奇校验"),
                            (Parity::Even, "偶校验"),
                        ],
                        self.parity,
                        |t, v| t.parity = v,
                        cx,
                    ))
                    .child(self.chip_group(
                        Group::StopBits,
                        "停止位",
                        &[(1u8, "1"), (2, "2")],
                        self.stop_bits,
                        |t, v| t.stop_bits = v,
                        cx,
                    ))
                    .child(self.chip_group(
                        Group::Flow,
                        "流量控制",
                        &[
                            (Flow::None, "无"),
                            (Flow::RtsCts, "RTS/CTS"),
                            (Flow::XonXoff, "XON/XOFF"),
                        ],
                        self.flow,
                        |t, v| t.flow = v,
                        cx,
                    )),
            )
    }

    /// RDP / VNC basic settings: host, user (RDP), port, display options and the optional SSH tunnel (SESS-111).
    fn desktop_basic(&self, cx: &mut Context<Self>) -> gpui::Div {
        let rdp = self.kind == Kind::Rdp;
        let mut fields = div().flex().gap_3().child(
            div()
                .flex_1()
                .min_w_0()
                .child(self.field("远程主机 *", Field::Host)),
        );
        if rdp {
            fields = fields.child(
                div()
                    .w(px(180.0))
                    .flex_none()
                    .child(self.field("用户名", Field::User)),
            );
        }
        fields = fields.child(
            div()
                .w(px(76.0))
                .flex_none()
                .child(self.field("端口", if rdp { Field::RdpPort } else { Field::VncPort })),
        );

        let chip = |id: Option<String>, label: String, on: bool, cx: &mut Context<Self>| {
            (
                Self::chip(
                    SharedString::from(format!("via-{}", id.as_deref().unwrap_or("-"))),
                    label,
                    on,
                    cx,
                ),
                on,
                pick(move |this, _, _| {
                    this.tunnel_via = id.clone();
                    this.error = None;
                    this.confirm = None;
                }),
            )
        };
        let mut items = vec![chip(None, "直接连接".into(), self.tunnel_via.is_none(), cx)];
        let mut search = None;
        match self
            .tunnel_via
            .as_deref()
            .and_then(|id| self.tunnel_hosts.iter().find(|(i, _)| i == id))
        {
            Some((id, name)) => {
                items.push(chip(Some(id.clone()), format!("通过 {name}"), true, cx));
            }
            None => {
                // Search instead of one chip per host: scales to thousands of sessions, never preselects. The field
                // comes first (S14.01): type, then Tab to the matches and pick one with the arrow keys.
                let q = self.via_query.read(cx).text();
                search = Some(div().w(px(260.0)).child(self.input(Field::ViaQuery)));
                if !q.trim().is_empty() {
                    let mut ranked: Vec<(i32, &(String, String))> = self
                        .tunnel_hosts
                        .iter()
                        .filter_map(|h| crate::palette::fuzzy_score(&q, &h.1).map(|s| (s, h)))
                        .collect();
                    ranked.sort_by_key(|(s, _)| std::cmp::Reverse(*s));
                    for (_, (id, name)) in ranked.into_iter().take(5) {
                        items.push(chip(Some(id.clone()), format!("通过 {name}"), false, cx));
                    }
                }
            }
        }
        let vias = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .children(search)
            .child(self.choices(
                Group::Via,
                div().flex().flex_wrap().items_center().gap_1(),
                items,
                cx,
            ));
        let missing = self
            .tunnel_via
            .as_ref()
            .is_some_and(|id| !self.tunnel_hosts.iter().any(|(i, _)| i == id));
        let via_hint = if missing {
            "此会话使用的隧道主机已不存在，请重新选择或使用直接连接。"
        } else if self.tunnel_hosts.is_empty() {
            "请先保存一个 SSH 会话，以便通过它建立隧道。"
        } else {
            "通过 SSH：将此主机的端口转发到本地，客户端连接 127.0.0.1。仅支持密钥或代理认证。"
        };

        let mut checks = div().flex().flex_wrap().gap_x_6();
        if rdp {
            checks = checks
                .child(self.checkbox(
                    Check::Fullscreen,
                    self.fullscreen,
                    "全屏",
                    None,
                    |t| t.fullscreen = !t.fullscreen,
                    cx,
                ))
                .child(self.checkbox(
                    Check::Tofu,
                    self.cert_tofu,
                    "FreeRDP：首次使用时信任证书",
                    Some("仅信任首次接收的证书"),
                    |t| t.cert_tofu = !t.cert_tofu,
                    cx,
                ));
        }
        // PROTO-003: where this RDP session opens. "As in Settings" follows Settings > RDP client.
        let open_in = rdp.then(|| {
            let chip = |key: &'static str,
                        label: &'static str,
                        value: Option<bool>,
                        cx: &mut Context<Self>| {
                let on = self.embed == value;
                (
                    Self::chip(SharedString::from(key), label.to_string(), on, cx),
                    on,
                    pick(move |this, _, _| this.embed = value),
                )
            };
            let items = vec![
                chip("embed-auto", "使用应用设置", None, cx),
                chip("embed-tab", "MyXterm 标签页（内置）", Some(true), cx),
                chip("embed-system", "系统应用", Some(false), cx),
            ];
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(Self::label("打开方式"))
                .child(self.choices(Group::OpenIn, div().flex().flex_wrap().gap_1(), items, cx))
                .child(self.checkbox(
                    Check::RequireNla,
                    self.require_nla,
                    myxterm_rdp::REQUIRE_NLA_SETTING,
                    Some("拒绝不支持 NLA 的服务器（例如 xrdp）；关闭时，首次以不含 NLA 的 TLS 连接每台主机前会询问确认"),
                    |t| t.require_nla = !t.require_nla,
                    cx,
                ))
                .child(self.checkbox(
                    Check::LegacyGraphics,
                    self.legacy_graphics,
                    myxterm_rdp::LEGACY_GRAPHICS_SETTING,
                    Some("uses less memory and CPU in the RDP engine but more network traffic (on xrdp: 4-6x less memory, a third less CPU, 1.5x the bytes for scrolling text); GNOME Remote Desktop has no other graphics and refuses the connection"),
                    |t| t.legacy_graphics = !t.legacy_graphics,
                    cx,
                ))
        });
        let client = match (crate::remote_desktop::Os::current(), rdp) {
            (crate::remote_desktop::Os::Mac, true) => {
                "Opens in a MyXterm tab unless \u{201c}Open in\u{201d} or Settings > RDP client says the system app: Microsoft's Windows App (or FreeRDP from Homebrew), which asks for the password itself. With no such app installed, the tab opens."
            }
            (crate::remote_desktop::Os::Mac, false) => {
                "在“屏幕共享”中打开，由它询问密码。MyXterm 不保存或传递此密码。"
            }
            (crate::remote_desktop::Os::Windows, true) => {
                "Opens in a MyXterm tab unless \u{201c}Open in\u{201d} or Settings > RDP client says the system app: Remote Desktop Connection (mstsc), which asks for the password itself."
            }
            (crate::remote_desktop::Os::Windows, false) => {
                "Opens in TigerVNC, RealVNC, TightVNC or UltraVNC if installed. The viewer asks for the password."
            }
            (crate::remote_desktop::Os::Linux, true) => {
                "Opens in a MyXterm tab unless \u{201c}Open in\u{201d} or Settings > RDP client says the system app: Remmina or FreeRDP, which asks for the password itself. With neither installed, the tab opens."
            }
            (crate::remote_desktop::Os::Linux, false) => {
                "Opens in vncviewer (TigerVNC) or Remmina if installed. The viewer asks for the password."
            }
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(fields)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(Self::label("连接"))
                    .child(vias)
                    .child(
                        div()
                            .text_size(px(size::UI_SECONDARY))
                            .text_color(c(if missing {
                                color::WARN
                            } else {
                                color::TEXT_TERTIARY
                            }))
                            .child(via_hint),
                    ),
            )
            .when(rdp, |d| d.child(checks))
            .children(open_in)
            .child(
                div()
                    .text_size(px(size::UI_SECONDARY))
                    .text_color(c(color::TEXT_TERTIARY))
                    .child(client),
            )
            // VAULT_R1 §5: no embedded VNC yet, and the system viewer takes a password only through its URL or
            // command line (visible to other processes), so no "Remember this password" is offered for VNC.
            .when(!rdp, |d| {
                d.child(
                    div()
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::TEXT_TERTIARY))
                        .child(vnc_remember_note()),
                )
            })
    }

    /// Local shell picker (TERM-111): the platform default, every detected shell, and WSL distributions on Windows.
    fn shell_picker(&self, cx: &mut Context<Self>) -> gpui::Div {
        let chip = |key: String,
                    label: String,
                    on: bool,
                    shell: Option<String>,
                    wsl: Option<String>,
                    cx: &mut Context<Self>| {
            (
                Self::chip(SharedString::from(key), label, on, cx),
                on,
                pick(move |this, _, _| {
                    this.shell = shell.clone();
                    this.wsl_distro = wsl.clone();
                    this.error = None;
                }),
            )
        };
        let default = format!("默认 · {}", crate::platform::local_shell().2);
        let none_chosen = self.shell.is_none() && self.wsl_distro.is_none();
        let mut row = vec![chip(
            "sh-default".into(),
            default,
            none_chosen,
            None,
            None,
            cx,
        )];
        let mut listed = false;
        let status = match &self.shells {
            None => Some("正在查找 Shell…"),
            Some(found) => {
                for (i, p) in found.iter().take(24).enumerate() {
                    let on = match &p.wsl_distro {
                        Some(d) => self.wsl_distro.as_deref() == Some(d.as_str()),
                        None => {
                            self.wsl_distro.is_none()
                                && self.shell.as_deref() == Some(p.path.as_str())
                        }
                    };
                    listed |= on;
                    let (shell, wsl) = match &p.wsl_distro {
                        Some(d) => (None, Some(d.clone())),
                        None => (Some(p.path.clone()), None),
                    };
                    row.push(chip(format!("sh-{i}"), p.name.clone(), on, shell, wsl, cx));
                }
                None
            }
        };
        // A saved choice that detection didn't find stays visible (and selected), marked as missing.
        let saved_missing = !none_chosen && !listed && self.shells.is_some();
        if saved_missing {
            let label = match (&self.wsl_distro, &self.shell) {
                (Some(d), _) => format!("WSL · {d}（未找到）"),
                (None, Some(s)) => format!("{s}（未找到）"),
                (None, None) => String::new(),
            };
            row.push(chip(
                "sh-saved".into(),
                label,
                true,
                self.shell.clone(),
                self.wsl_distro.clone(),
                cx,
            ));
        }
        let row = self.choices(Group::Shell, div().flex().flex_wrap().gap_1(), row, cx);
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(Self::label("Shell"))
            .child(row)
            .child(
                div()
                    .text_size(px(size::UI_SECONDARY))
                    .text_color(c(if saved_missing {
                        color::WARN
                    } else {
                        color::TEXT_TERTIARY
                    }))
                    .child(match status {
                        Some(s) => s.to_string(),
                        None if saved_missing => {
                            "本机不存在保存的 Shell，将使用默认 Shell。".into()
                        }
                        None if cfg!(windows) => {
                            "WSL distributions open with wsl.exe -d <name>; their start directory is ~ or an absolute Linux path.".into()
                        }
                        None => "从 /etc/shells 和 PATH 查找 Shell，并以登录 Shell 方式启动。".into(),
                    }),
            )
    }

    fn preview(&self, cx: &App) -> Option<String> {
        match self.build(cx) {
            Ok(e) if e.kind == Kind::Ssh => connect::from_entry(&e)
                .ok()
                .map(|t| connect::display_command(&t)),
            Ok(e) if e.kind == Kind::Mosh => connect::mosh_command(
                &e,
                std::path::Path::new("mosh"),
                "ssh",
                None,
                &[("LANG", Some("C.UTF-8"))],
            )
            .ok()
            .map(|c| connect::display_mosh(&c)),
            _ => None,
        }
    }
}

/// The body's new scroll offset (≤ 0, at least `-max`) that shows the field `(top, bottom)` inside the viewport
/// `(top, bottom)` with an 12 px margin, moving as little as possible. All in window coordinates of the last frame.
fn reveal_offset(offset: f32, max: f32, view: (f32, f32), field: (f32, f32)) -> f32 {
    const MARGIN: f32 = 12.0;
    let y = if field.1 + MARGIN > view.1 {
        offset - (field.1 + MARGIN - view.1)
    } else if field.0 - MARGIN < view.0 {
        offset + (view.0 - (field.0 - MARGIN))
    } else {
        offset
    };
    y.clamp(-max.max(0.0), 0.0)
}

impl Render for SessionEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.rendered.get_mut().clear();
        let fit = editor_fit(f32::from(window.viewport_size().width));
        let title = if self.is_new {
            "新建会话".to_string()
        } else {
            format!("编辑会话 · {}", self.base.name)
        };
        let preview = self.preview(cx);
        let basic = match self.kind {
            Kind::Rdp | Kind::Vnc => self.desktop_basic(cx),
            Kind::Ssh | Kind::Mosh => div()
                .flex()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(self.field("远程主机 *", Field::Host)),
                )
                .child(
                    div()
                        .w(px(180.0))
                        .flex_none()
                        .child(self.field("用户名", Field::User)),
                )
                .child(
                    div()
                        .w(px(76.0))
                        .flex_none()
                        .child(self.field("端口", Field::Port)),
                ),
            Kind::Local => div()
                .flex()
                .flex_col()
                .gap_2()
                .child(self.field("起始目录", Field::Workdir))
                .child(self.shell_picker(cx)),
            Kind::Serial => self.serial_basic(cx),
            Kind::Telnet => div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(self.field("远程主机 *", Field::Host)),
                        )
                        .child(
                            div()
                                .w(px(76.0))
                                .flex_none()
                                .child(self.field("端口", Field::TelnetPort)),
                        ),
                )
                .child(
                    // The icon stays with the first line; the text takes the rest of the width and wraps.
                    div()
                        .flex()
                        .items_start()
                        .gap_1()
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::WARN))
                        .child(div().flex_none().pt(px(2.0)).child(icon("lock", 12.0, color::WARN)))
                        .child(div().flex_1().min_w_0().child(
                            "Telnet 未加密，输入内容（包括密码）会以明文传输。设备支持时请使用 SSH。",
                        )),
                ),
        };
        let picker = matches!(
            self.kind,
            Kind::Ssh | Kind::Rdp | Kind::Telnet | Kind::Serial
        )
        .then(|| self.credential_picker(cx));
        let basic = div()
            .flex()
            .flex_col()
            .gap_3()
            .child(basic)
            .children(picker)
            .child(
                div()
                    .flex()
                    .gap_3()
                    .items_end()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.field("会话名称", Field::Name)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(Self::label("环境"))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(self.env_chips(cx))
                                    .when(self.env_custom, |d| {
                                        d.child(
                                            div().w(px(112.0)).child(self.input(Field::EnvCustom)),
                                        )
                                    }),
                            )
                            .children(self.env_custom_note()),
                    ),
            );
        let kind_items = KINDS
            .iter()
            .map(|&k| self.type_tile(k, !fit.type_labels, cx))
            .collect();
        let kind_row = self.choices(
            Group::Kind,
            div()
                .flex_none()
                .mx_5()
                .p(px(2.0))
                .rounded(px(size::R_LG))
                .bg(c(if theme::theme() == theme::Theme::Light {
                    color::HOVER
                } else {
                    color::APP
                }))
                .flex()
                .gap(px(2.0)),
            kind_items,
            cx,
        );
        let tab_items = pages_for(self.kind)
            .into_iter()
            .map(|(page, text)| self.page_tab(page, text, cx))
            .collect();
        let tabs = self.choices(
            Group::Pages,
            div().flex().border_b_1().border_color(c(color::SEPARATOR)),
            tab_items,
            cx,
        );

        let footer_left = match (&self.error, preview) {
            (None, _) if self.confirm.is_some() => div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap_2()
                .text_size(px(size::UI_SECONDARY))
                .text_color(c(color::WARN))
                .child(env_plate("prod", true))
                .child(
                    // Wraps rather than cuts: every change listed must be readable before the second Save.
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(confirm_text(self.confirm.as_deref().unwrap_or_default())),
                ),
            (Some(e), _) => div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap_2()
                .text_size(px(size::UI_TEXT))
                .text_color(c(color::ERROR))
                .child(e.clone()),
            (None, Some(p)) => {
                let p2 = p.clone();
                div()
                    .flex_1()
                    .min_w_0()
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
                            .font_family(theme::MONO_FONT)
                            .text_size(px(size::UI_SECONDARY))
                            .text_color(c(color::TEXT_TERTIARY))
                            .child(p),
                    )
                    .child(
                        self.stop(Button::CopyCmd.into(), div().id("copy-cmd"), cx)
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap_1()
                            .px_1()
                            .h(px(22.0))
                            .rounded(px(size::R_SM))
                            .cursor_pointer()
                            .hover(|s| s.bg(c(color::HOVER)))
                            .text_size(px(size::UI_SECONDARY))
                            .text_color(c(color::TEXT_SECONDARY))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(p2.clone()));
                                this.copied = true;
                                cx.notify();
                            }))
                            .child(icon("copy", 12.0, color::TEXT_SECONDARY))
                            .child(if self.copied { "已复制" } else { "复制" }),
                    )
            }
            (None, None) => div().flex_1(),
        };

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
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(Self::on_key))
                    // Tab / Shift+Tab outside a text field arrive as the workspace's FocusNextControl /
                    // FocusPrevControl, which would walk the whole window: the sheet takes them and stays inside.
                    .on_action(
                        cx.listener(|this, _: &crate::FocusNextControl, window, cx| {
                            this.move_focus(true, window, cx)
                        }),
                    )
                    .on_action(
                        cx.listener(|this, _: &crate::FocusPrevControl, window, cx| {
                            this.move_focus(false, window, cx)
                        }),
                    )
                    // DES-007 §5.9 / R2 #4: 680 wide, subtle border; RAISED in dark/HC, SURFACE in light.
                    .w(px(SHEET_W))
                    .max_w(gpui::relative(SHEET_MAX))
                    .max_h(gpui::relative(SHEET_MAX))
                    .bg(c(if theme::theme() == theme::Theme::Light {
                        color::SURFACE
                    } else {
                        color::RAISED
                    }))
                    .border_1()
                    .border_color(c(color::BORDER))
                    .rounded(px(size::R_XL))
                    .shadow(theme::elevation(3))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .font_family(theme::UI_FONT)
                    .children(band(self.env.as_deref(), false))
                    // Header
                    .child(
                        div()
                            .flex_none()
                            .px_5()
                            .pt_4()
                            .pb_3()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(15.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(color::TEXT))
                                    .child(title),
                            )
                            .children(self.env.as_deref().map(|e| env_plate(e, true)))
                            .child(
                                self.stop(Button::Close.into(), div().id("ed-close"), cx)
                                    .size(px(28.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(size::R_MD))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(c(color::HOVER)))
                                    .tooltip(crate::files_panel::tip("关闭", &["esc"]))
                                    .on_click(
                                        cx.listener(|_, _, _, cx| cx.emit(EditorEvent::Cancel)),
                                    )
                                    .child(icon("close", 14.0, color::TEXT_TERTIARY)),
                            ),
                    )
                    // Everything between the header and the footer scrolls, so Save and Cancel stay visible
                    // on a short window (owner finding: the buttons were cut off until the window was resized).
                    .child(
                        div()
                            .id("ed-body")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.body_scroll)
                            .flex()
                            .flex_col()
                            // Owner review 2026-11-30: the wheel didn't move the body and the Advanced page's last
                            // hint hid behind the footer. The settings block had `min_h(200)`, which replaced its
                            // content-based minimum, so the column shrank it to fit and nothing was left to scroll.
                            // Every block of the body keeps its full height (`flex_none`); the body scrolls instead.
                            // Session type row
                            .child(kind_row)
                            .child(
                                div()
                                    .flex_none()
                                    .mx_5()
                                    .mt(px(6.0))
                                    .text_size(px(size::UI_SECONDARY))
                                    .text_color(c(color::TEXT_TERTIARY))
                                    .child(kind_blurb(self.kind)),
                            )
                            // Basic settings: no inner panel (DES-007 §5.9), just the fields.
                            .child(
                                div()
                                    .flex_none()
                                    .mx_5()
                                    .mt_4()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(basic),
                            )
                            // Settings pages
                            .child(
                                div()
                                    .flex_none()
                                    .px_5()
                                    .pt_3()
                                    .pb_3()
                                    .min_h(px(200.0))
                                    .flex()
                                    .flex_col()
                                    .child(tabs)
                                    .child(self.page_body(cx)),
                            ),
                    )
                    // Footer: preview / error, actions
                    .child(
                        div()
                            .flex_none()
                            .mt_3()
                            .px_5()
                            .py_3()
                            .border_t_1()
                            .border_color(c(color::SEPARATOR))
                            .bg(c(color::APP))
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(div().h(px(22.0)).flex().items_center().child(footer_left))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    // RC1 S13.05: the hints give way first (they shrink, then go in a small
                                    // window); the three buttons never shrink, so Save & connect stays whole.
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .flex()
                                            .items_center()
                                            .gap_3()
                                            .text_size(px(size::UI_SECONDARY))
                                            .text_color(c(color::TEXT_TERTIARY))
                                            .when(fit.key_hints, |d| {
                                                d.child(
                                                    div()
                                                        .flex()
                                                        .flex_none()
                                                        .gap(px(2.0))
                                                        .items_center()
                                                        .child(keycap(crate::platform::SECONDARY))
                                                        .child(keycap("↩"))
                                                        .child(" 保存"),
                                                )
                                                .child(
                                                    div()
                                                        .flex()
                                                        .flex_none()
                                                        .gap(px(2.0))
                                                        .items_center()
                                                        .child(keycap("⇧"))
                                                        .child(keycap(crate::platform::SECONDARY))
                                                        .child(keycap("↩"))
                                                        .child(" 连接"),
                                                )
                                                .child(
                                                    div()
                                                        .flex()
                                                        .flex_none()
                                                        .gap(px(2.0))
                                                        .items_center()
                                                        .child(keycap("tab"))
                                                        .child(" 下一项"),
                                                )
                                            }),
                                    )
                                    .child(
                                        self.stop(
                                            Button::Cancel.into(),
                                            Workspace::button_kind(
                                                "ed-cancel",
                                                "",
                                                "取消",
                                                crate::workspace::ButtonKind::Ghost,
                                            ),
                                            cx,
                                        )
                                        .flex_none()
                                        .on_click(
                                            cx.listener(|_, _, _, cx| cx.emit(EditorEvent::Cancel)),
                                        ),
                                    )
                                    .child(
                                        self.stop(
                                            Button::Save.into(),
                                            Workspace::button(
                                                "ed-save",
                                                "",
                                                save_labels(self.confirm.is_some()).0,
                                                false,
                                            ),
                                            cx,
                                        )
                                        .flex_none()
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.save(false, cx)),
                                        ),
                                    )
                                    .child(
                                        self.stop(
                                            Button::Connect.into(),
                                            Workspace::button(
                                                "ed-connect",
                                                "plug",
                                                save_labels(self.confirm.is_some()).1,
                                                true,
                                            ),
                                            cx,
                                        )
                                        .flex_none()
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.save(true, cx)),
                                        ),
                                    ),
                            ),
                    ),
            )
    }
}

/// Telnet / serial credential hint (VAULT_R1 §5).
const TELNET_SAVED_HINT: &str = "Never sent by itself. The tab shows Send saved password (one key press, one send) when the credential is marked \u{201c}May be sent unencrypted\u{201d} in Credentials and lists this host (for serial: serial: plus the port name, e.g. serial:ttyUSB0 or serial:COM3). Never on PROD sessions.";

/// Why VNC sessions have no "Remember this password" (the session editor's note).
fn vnc_remember_note() -> &'static str {
    match myxterm_vault::remember::offer(myxterm_vault::remember::Channel::NoSafePath, true, false)
    {
        myxterm_vault::remember::Offer::NotOffered(why) => why,
        myxterm_vault::remember::Offer::Offered { .. } => "",
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_tags_other_spellings_are_the_same_chip() {
        assert!(super::same_env("prod", " PRODUCTION "));
        assert!(super::same_env("Staging", "stg"));
        assert!(super::same_env("Acme DR", " acme dr"));
        assert!(!super::same_env("prod", "Acme DR"));
        assert!(!super::same_env("lab", "staging"));
        // Production's other names are the PROD chip, never a chip or a custom label of their own.
        assert!(super::same_env("prod", " Live "));
        assert!(super::same_env("PRD", "production"));
        assert!(!super::same_env("prod", "preprod"));
    }

    /// SESS-002: a custom environment is the trimmed text (empty = none), at most 12 characters of letters, digits,
    /// spaces, `-`, `_` and `.`; a set tag with no chip (typed before, imported "qa") opens as "Custom…".
    #[test]
    fn a_custom_environment_is_short_plain_text_and_opens_as_custom() {
        use super::{check_custom_env, custom_env, opens_as_custom};
        assert_eq!(custom_env("  QA-2 "), Some("QA-2".to_string()));
        assert_eq!(custom_env("   "), None);
        assert!(check_custom_env("QA-2").is_ok());
        assert!(check_custom_env("dr site_1.b").is_ok());
        assert!(check_custom_env("Тест").is_ok());
        assert!(check_custom_env("abcdefghijkl").is_ok());
        let long = check_custom_env("abcdefghijklm").unwrap_err();
        assert!(long.contains("环境名称") && long.contains("12"), "{long}");
        assert!(check_custom_env("qa/1").is_err());
        assert!(check_custom_env("a\u{1b}b").is_err());
        for env in ["qa", "dev", "QA-2", "Preprod"] {
            assert!(opens_as_custom(Some(env)), "{env}");
        }
        for env in [
            None,
            Some(""),
            Some("prod"),
            Some("PRODUCTION"),
            Some("live"),
            Some("prd"),
            Some("staging"),
            Some("stg"),
            Some("lab"),
        ] {
            assert!(!opens_as_custom(env), "{env:?}");
        }
    }

    /// SESS-002 safety: a custom environment named like production is PROD on every plate and in every guard, and a
    /// custom name can't quietly take the PROD mark away.
    #[test]
    fn a_custom_production_name_is_prod_and_a_custom_name_never_drops_prod_silently() {
        for env in ["live", "LIVE", " prd ", "Production"] {
            assert!(myxterm_sessions::is_prod_env(env), "{env}");
            assert_eq!(crate::workspace::env_label(env), "PROD", "{env}");
            assert_eq!(
                crate::workspace::env_style(Some(env)).map(|(c, _)| c),
                Some(color::PROD),
                "{env}"
            );
        }
        let mut old = myxterm_sessions::entry("fw", "192.0.2.1", Some("admin"), None);
        old.environment = Some("prod".into());
        let mut new = old.clone();
        // PROD → a custom production word: still PROD, nothing to confirm.
        new.environment = Some("live".into());
        assert!(risky_changes(&old, &new, false).is_empty());
        // PROD → any other custom name: the second Save, naming the change.
        new.environment = Some("qa".into());
        assert_eq!(
            risky_changes(&old, &new, false),
            vec!["environment: prod → qa".to_string()]
        );
        // A session saved as "live" is PROD too: changing it to a custom name asks the same way.
        let mut live = old.clone();
        live.environment = Some("live".into());
        assert_eq!(
            risky_changes(&live, &new, false),
            vec!["environment: live → qa".to_string()]
        );
    }

    /// SESS-002: a custom (or imported) environment shows in capitals, in the neutral colour that is none of
    /// PROD / STG / LAB.
    #[test]
    fn a_custom_environment_shows_in_capitals_and_neutral() {
        for (env, label) in [("qa", "QA"), ("QA-2", "QA-2"), (" dr site ", "DR SITE")] {
            assert_eq!(crate::workspace::env_label(env), label);
            let (col, _) = crate::workspace::env_style(Some(env)).expect("a tag is styled");
            assert_eq!(col, color::TEXT_TERTIARY, "{env}");
            for builtin in ["prod", "staging", "lab"] {
                assert_ne!(
                    Some(col),
                    crate::workspace::env_style(Some(builtin)).map(|(c, _)| c),
                    "{env} vs {builtin}"
                );
            }
        }
    }

    use super::*;

    /// RC1 S13.05: from the smallest window (480 × 300, `window_min_size` in main.rs) up, every type tile and all
    /// three footer buttons fit inside the sheet; names and hints give way in that order and come back as the window
    /// widens. Fails while the row needs its seven names and the footer its hints at any width.
    #[test]
    fn the_editor_fits_every_window_from_the_smallest_up() {
        let inner = |w: f32| SHEET_W.min(w * SHEET_MAX) - SHEET_PAD;
        let mut last = editor_fit(480.0);
        assert_eq!(
            last,
            EditorFit {
                type_labels: false,
                key_hints: false
            },
            "480 px: compact type row, no hints"
        );
        for w in (480..3000).step_by(5) {
            let w = w as f32;
            let f = editor_fit(w);
            let row = if f.type_labels {
                TYPE_ROW_NAMED_W
            } else {
                TYPE_ROW_COMPACT_W
            };
            assert!(row <= inner(w), "{w}: type row {row} > {}", inner(w));
            let footer = FOOTER_BUTTONS_W + if f.key_hints { FOOTER_HINTS_W } else { 0.0 };
            assert!(footer <= inner(w), "{w}: footer {footer} > {}", inner(w));
            // Wider never shows less.
            assert!(f.type_labels >= last.type_labels && f.key_hints >= last.key_hints);
            last = f;
        }
        assert_eq!(
            editor_fit(1280.0),
            EditorFit {
                type_labels: true,
                key_hints: true
            },
            "a normal window shows everything"
        );
    }

    /// The render uses the fit: the sheet's width comes from the same constants, the hints are conditional and the
    /// buttons never shrink.
    #[test]
    fn the_editor_render_follows_the_fit() {
        let src = include_str!("session_editor.rs");
        let render = &src[src
            .find("fn render(&mut self, window: &mut Window")
            .unwrap()..];
        assert!(render.contains("let fit = editor_fit(f32::from(window.viewport_size().width));"));
        assert!(render.contains(".w(px(SHEET_W))"));
        assert!(render.contains("self.type_tile(k, !fit.type_labels, cx)"));
        assert!(render.contains(".when(fit.key_hints, |d| {"));
        for id in ["\"ed-cancel\"", "\"ed-save\"", "\"ed-connect\""] {
            let at = render.find(id).expect(id);
            let next = &render[at..at + 400];
            assert!(next.contains(".flex_none()"), "{id}");
        }
    }

    /// A new session of `kind` as the editor opens it: the type's first page, nothing chosen yet.
    fn new_shape(kind: Kind) -> Shape {
        Shape {
            kind,
            page: match kind {
                Kind::Ssh | Kind::Mosh => Page::Advanced,
                Kind::Serial => Page::Serial,
                Kind::Local | Kind::Telnet | Kind::Rdp | Kind::Vnc => Page::Bookmark,
            },
            ports_listed: false,
            via_search: true,
            pw_listed: false,
            pw_fields: false,
            engine_hint: false,
            x11: false,
            builtin: true,
            proxy: ProxyMode::None,
            folders: false,
            putty: false,
            raw_log: false,
            copy_cmd: false,
            env_custom: false,
        }
    }

    const FOOTER: [Stop; 3] = [
        Stop::Button(Button::Cancel),
        Stop::Button(Button::Save),
        Stop::Button(Button::Connect),
    ];

    fn stops(v: &[Stop]) -> Vec<Stop> {
        let mut o = vec![Stop::Button(Button::Close), Stop::Group(Group::Kind)];
        o.extend_from_slice(v);
        o.extend(FOOTER);
        o
    }

    /// RC2 S14.01: from Remote host, Tab skipped Username and Port and then walked the Environment chips one by one,
    /// so a session couldn't be made without the mouse. Every type's form, as it first opens, in visual order.
    #[test]
    fn tab_visits_every_control_of_each_type_in_visual_order() {
        use Button as B;
        use Check as C;
        use Field as F;
        use Group as G;
        let f = Stop::Field;
        let g = Stop::Group;
        let c = Stop::Check;
        let b = Stop::Button;
        let cases: [(Kind, Vec<Stop>); 7] = [
            (
                Kind::Ssh,
                stops(&[
                    f(F::Host),
                    f(F::User),
                    f(F::Port),
                    g(G::SignIn),
                    f(F::Name),
                    g(G::Env),
                    g(G::Pages),
                    f(F::Key),
                    b(B::PickKey),
                    f(F::RemoteCmd),
                    f(F::Keepalive),
                    c(C::Compress),
                    c(C::X11),
                    c(C::Agent),
                    c(C::Engine),
                ]),
            ),
            (
                Kind::Mosh,
                stops(&[
                    f(F::Host),
                    f(F::User),
                    f(F::Port),
                    f(F::Name),
                    g(G::Env),
                    g(G::Pages),
                    f(F::Key),
                    b(B::PickKey),
                ]),
            ),
            (
                Kind::Telnet,
                stops(&[
                    f(F::Host),
                    f(F::TelnetPort),
                    g(G::SignIn),
                    f(F::Name),
                    g(G::Env),
                    g(G::Pages),
                    f(F::Folder),
                    f(F::Notes),
                    c(C::Favorite),
                ]),
            ),
            (
                Kind::Serial,
                stops(&[
                    f(F::SerialPort),
                    b(B::PortsRefresh),
                    g(G::Baud),
                    f(F::Baud),
                    g(G::DataBits),
                    g(G::Parity),
                    g(G::StopBits),
                    g(G::Flow),
                    g(G::SignIn),
                    f(F::Name),
                    g(G::Env),
                    g(G::Pages),
                    g(G::Presets),
                    f(F::BreakMs),
                ]),
            ),
            (
                Kind::Rdp,
                stops(&[
                    f(F::Host),
                    f(F::User),
                    f(F::RdpPort),
                    f(F::ViaQuery),
                    g(G::Via),
                    c(C::Fullscreen),
                    c(C::Tofu),
                    g(G::OpenIn),
                    c(C::RequireNla),
                    c(C::LegacyGraphics),
                    g(G::SignIn),
                    f(F::Name),
                    g(G::Env),
                    g(G::Pages),
                    f(F::Folder),
                    f(F::Notes),
                    c(C::Favorite),
                ]),
            ),
            (
                Kind::Vnc,
                stops(&[
                    f(F::Host),
                    f(F::VncPort),
                    f(F::ViaQuery),
                    g(G::Via),
                    f(F::Name),
                    g(G::Env),
                    g(G::Pages),
                    f(F::Folder),
                    f(F::Notes),
                    c(C::Favorite),
                ]),
            ),
            (
                Kind::Local,
                stops(&[
                    f(F::Workdir),
                    g(G::Shell),
                    f(F::Name),
                    g(G::Env),
                    g(G::Pages),
                    f(F::Folder),
                    f(F::Notes),
                    c(C::Favorite),
                ]),
            ),
        ];
        for (kind, want) in cases {
            assert_eq!(tab_order(&new_shape(kind)), want, "{kind:?}");
        }
    }

    /// The pages and the optional controls slot in where they are drawn.
    #[test]
    fn pages_and_optional_controls_take_their_drawn_place() {
        use Button as B;
        use Check as C;
        use Field as F;
        use Group as G;
        let after = |s: &Shape, from: Stop| -> Vec<Stop> {
            let o = tab_order(s);
            let i = o.iter().position(|x| *x == from).expect("from");
            o[i + 1..o.len() - FOOTER.len()].to_vec()
        };
        let pages = Stop::Group(G::Pages);

        let mut s = new_shape(Kind::Ssh);
        s.x11 = true;
        assert_eq!(
            after(&s, Stop::Check(C::Agent)),
            vec![Stop::Check(C::X11Trusted), Stop::Check(C::Engine)]
        );

        s.page = Page::Network;
        s.proxy = ProxyMode::Socks5;
        assert_eq!(
            after(&s, pages),
            vec![
                Stop::Field(F::Jump),
                Stop::Field(F::Timeout),
                Stop::Group(G::ProxyMode),
                Stop::Field(F::ProxyHost),
                Stop::Field(F::ProxyPort),
                Stop::Field(F::ProxyUser),
                Stop::Group(G::ProxyCred),
            ]
        );
        s.builtin = false;
        assert!(!tab_order(&s).contains(&Stop::Group(G::ProxyCred)));
        s.proxy = ProxyMode::Command;
        assert_eq!(
            after(&s, Stop::Group(G::ProxyMode)),
            vec![Stop::Field(F::ProxyCmd)]
        );

        s.page = Page::Logging;
        s.putty = true;
        assert_eq!(
            after(&s, pages),
            vec![
                Stop::Group(G::LogMode),
                Stop::Field(F::LogFolder),
                Stop::Button(B::PickLogFolder),
                Stop::Field(F::LogTemplate),
                Stop::Button(B::LogPutty),
                Stop::Group(G::LogExists),
                Stop::Group(G::LogFormat),
                Stop::Group(G::LogStamps),
            ]
        );
        s.raw_log = true;
        assert!(!tab_order(&s).contains(&Stop::Group(G::LogStamps)));

        // Sign-in: a stored credential's buttons, then the Change password fields in place of Change.
        let mut s = new_shape(Kind::Ssh);
        s.pw_listed = true;
        assert_eq!(
            after(&s, Stop::Group(G::SignIn))[..2],
            [Stop::Button(B::PwChange), Stop::Button(B::PwForget)]
        );
        s.pw_fields = true;
        assert_eq!(
            after(&s, Stop::Group(G::SignIn))[..5],
            [
                Stop::Button(B::PwForget),
                Stop::Field(F::PwSecret),
                Stop::Field(F::PwAgain),
                Stop::Button(B::PwSave),
                Stop::Button(B::PwCancel),
            ]
        );

        // A chosen tunnel host hides the search; found serial ports are one stop after Refresh.
        let mut s = new_shape(Kind::Vnc);
        s.via_search = false;
        assert_eq!(after(&s, Stop::Field(F::VncPort))[0], Stop::Group(G::Via));
        let mut s = new_shape(Kind::Serial);
        s.ports_listed = true;
        assert_eq!(
            after(&s, Stop::Button(B::PortsRefresh))[0],
            Stop::Group(G::SerialPorts)
        );
        // "Custom…" environment: its name field is the stop after the chips (SESS-002).
        let mut s = new_shape(Kind::Ssh);
        assert!(!tab_order(&s).contains(&Stop::Field(F::EnvCustom)));
        s.env_custom = true;
        assert_eq!(
            after(&s, Stop::Group(G::Env))[..2],
            [Stop::Field(F::EnvCustom), Stop::Group(G::Pages)]
        );
        // Folder suggestions and the copyable command preview.
        let mut s = new_shape(Kind::Local);
        s.folders = true;
        s.copy_cmd = true;
        let o = tab_order(&s);
        let at = |x: Stop| o.iter().position(|y| *y == x).unwrap();
        assert_eq!(at(Stop::Group(G::Folders)), at(Stop::Field(F::Folder)) + 1);
        assert_eq!(
            at(Stop::Button(B::CopyCmd)) + 1,
            at(Stop::Button(B::Cancel))
        );
    }

    /// Every combination of type, page and optional control: each stop once, the header first and the footer last,
    /// one stop per group (Environment included), and every control of the editor reachable somewhere.
    #[test]
    fn every_form_has_each_stop_once_and_every_control_is_reachable() {
        let mut seen = std::collections::HashSet::new();
        for kind in KINDS {
            for (page, _) in pages_for(kind) {
                for proxy in [
                    ProxyMode::None,
                    ProxyMode::Socks5,
                    ProxyMode::Http,
                    ProxyMode::Command,
                ] {
                    for bits in 0u32..(1 << 12) {
                        let bit = |i: u32| bits & (1 << i) != 0;
                        let s = Shape {
                            kind,
                            page,
                            ports_listed: bit(0),
                            via_search: bit(1),
                            pw_listed: bit(2),
                            pw_fields: bit(3),
                            engine_hint: bit(4),
                            x11: bit(5),
                            builtin: bit(6),
                            proxy,
                            folders: bit(7),
                            putty: bit(8),
                            raw_log: bit(9),
                            copy_cmd: bit(10),
                            env_custom: bit(11),
                        };
                        let o = tab_order(&s);
                        let unique: std::collections::HashSet<_> = o.iter().collect();
                        assert_eq!(unique.len(), o.len(), "{s:?}: {o:?}");
                        assert_eq!(
                            o[..2],
                            [Stop::Button(Button::Close), Stop::Group(Group::Kind)]
                        );
                        assert_eq!(o[o.len() - 3..], FOOTER, "{s:?}");
                        for must in [
                            Stop::Field(Field::Name),
                            Stop::Group(Group::Env),
                            Stop::Group(Group::Pages),
                        ] {
                            assert!(o.contains(&must), "{s:?}: {must:?}");
                        }
                        seen.extend(o);
                    }
                }
            }
        }
        use Button as B;
        use Check as C;
        use Field as F;
        use Group as G;
        let all: Vec<Stop> = [
            F::Host,
            F::User,
            F::Port,
            F::TelnetPort,
            F::RdpPort,
            F::VncPort,
            F::Workdir,
            F::SerialPort,
            F::Baud,
            F::ViaQuery,
            F::PwSecret,
            F::PwAgain,
            F::Name,
            F::EnvCustom,
            F::Key,
            F::RemoteCmd,
            F::Keepalive,
            F::Jump,
            F::Timeout,
            F::ProxyCmd,
            F::ProxyHost,
            F::ProxyPort,
            F::ProxyUser,
            F::BreakMs,
            F::LogFolder,
            F::LogTemplate,
            F::Folder,
            F::Notes,
        ]
        .map(Stop::Field)
        .into_iter()
        .chain(
            [
                G::Kind,
                G::Shell,
                G::SerialPorts,
                G::Baud,
                G::DataBits,
                G::Parity,
                G::StopBits,
                G::Flow,
                G::Via,
                G::OpenIn,
                G::SignIn,
                G::Env,
                G::Pages,
                G::Presets,
                G::ProxyMode,
                G::ProxyCred,
                G::LogMode,
                G::LogExists,
                G::LogFormat,
                G::LogStamps,
                G::Folders,
            ]
            .map(Stop::Group),
        )
        .chain(
            [
                C::Fullscreen,
                C::Tofu,
                C::RequireNla,
                C::LegacyGraphics,
                C::Compress,
                C::X11,
                C::Agent,
                C::X11Trusted,
                C::Engine,
                C::Favorite,
            ]
            .map(Stop::Check),
        )
        .chain(
            [
                B::Close,
                B::PortsRefresh,
                B::PwChange,
                B::PwForget,
                B::PwSave,
                B::PwCancel,
                B::EngineHint,
                B::PickKey,
                B::PickLogFolder,
                B::LogPutty,
                B::CopyCmd,
                B::Cancel,
                B::Save,
                B::Connect,
            ]
            .map(Stop::Button),
        )
        .collect();
        for s in &all {
            assert!(seen.contains(s), "{s:?} is never reachable with Tab");
        }
        assert_eq!(seen.len(), all.len());
    }

    /// Tab and Shift+Tab wrap inside the sheet; from the sheet itself they start at either end.
    #[test]
    fn tab_wraps_within_the_sheet() {
        assert_eq!(step(5, Some(0), true), Some(1));
        assert_eq!(step(5, Some(4), true), Some(0));
        assert_eq!(step(5, Some(0), false), Some(4));
        assert_eq!(step(5, Some(3), false), Some(2));
        assert_eq!(step(5, None, true), Some(0));
        assert_eq!(step(5, None, false), Some(4));
        assert_eq!(step(0, None, true), None);
    }

    /// Inside a group the arrow keys move the choice, wrapping like radio buttons; other keys pass through.
    #[test]
    fn arrow_keys_pick_inside_a_group() {
        assert_eq!(arrow_target("right", Some(0), 4), Some(1));
        assert_eq!(arrow_target("down", Some(3), 4), Some(0));
        assert_eq!(arrow_target("left", Some(0), 4), Some(3));
        assert_eq!(arrow_target("up", Some(2), 4), Some(1));
        assert_eq!(arrow_target("home", Some(2), 4), Some(0));
        assert_eq!(arrow_target("end", Some(0), 4), Some(3));
        // Nothing chosen (a tunnel host that no longer exists): → takes the first, ← the last.
        assert_eq!(arrow_target("right", None, 4), Some(0));
        assert_eq!(arrow_target("left", None, 4), Some(3));
        assert_eq!(arrow_target("tab", Some(0), 4), None);
        assert_eq!(arrow_target("space", Some(0), 4), None);
        assert_eq!(arrow_target("right", None, 0), None);
    }

    /// The wiring behind the order: Tab and the workspace's FocusNextControl / FocusPrevControl both go through
    /// `move_focus`, nothing in the editor uses GPUI's window-wide `focus_next`, every control has its own stop
    /// (no implicit `tab_index` chips), and the scroll follows the focus.
    #[test]
    fn tab_goes_through_the_explicit_order() {
        let src = include_str!("session_editor.rs");
        let code = src.split("#[cfg(test)]\nmod tests").next().unwrap_or(src);
        assert!(
            !code.contains("window.focus_next("),
            "focus_next walks the whole window"
        );
        assert!(
            !code.contains("window.focus_prev("),
            "focus_prev walks the whole window"
        );
        assert!(
            !code.contains("workspace::focusable("),
            "a control without an explicit stop"
        );
        assert!(code.contains("\"tab\" => self.move_focus(!k.modifiers.shift, window, cx)"));
        let flat: String = code.split_whitespace().collect();
        assert!(
            flat.contains("_:&crate::FocusNextControl,window,cx|{this.move_focus(true,window,cx)")
        );
        assert!(
            flat.contains("_:&crate::FocusPrevControl,window,cx|{this.move_focus(false,window,cx)")
        );
        let mv = &code[code.find("fn move_focus(").unwrap()..];
        let mv = &mv[..mv.find("\n    }\n").unwrap()];
        assert!(mv.contains("tab_order(&self.shape(cx))"));
        assert!(mv.contains("self.reveal(next, cx);"));
        // Environment is one group, not one stop per chip.
        let env = &code[code.find("fn env_chips(").unwrap()..];
        let env = &env[..env.find("\n    }\n").unwrap()];
        assert!(env.contains("self.choices(Group::Env, envs, items, cx)"));
    }

    #[test]
    fn tab_into_a_field_below_or_above_the_body_scrolls_just_enough() {
        // Viewport 100..500, content can scroll 300 px.
        let view = (100.0, 500.0);
        // Visible field: no change.
        assert_eq!(reveal_offset(0.0, 300.0, view, (200.0, 230.0)), 0.0);
        // Field under the footer (480..510): up by 22 (to 12 px above the bottom).
        assert_eq!(reveal_offset(0.0, 300.0, view, (480.0, 510.0)), -22.0);
        // Field above the top after scrolling down: back down.
        assert_eq!(reveal_offset(-200.0, 300.0, view, (60.0, 90.0)), -148.0);
        // Never past either end.
        assert_eq!(reveal_offset(0.0, 300.0, view, (1000.0, 1030.0)), -300.0);
        assert_eq!(reveal_offset(-10.0, 300.0, view, (0.0, 30.0)), 0.0);
        assert_eq!(reveal_offset(0.0, 0.0, view, (480.0, 510.0)), 0.0);
    }

    /// Owner review 2026-11-30: every block of the scrolling body keeps its content height, else the column
    /// squeezes the settings page (it had only `min_h(200)`) and the wheel has nothing to scroll.
    #[test]
    fn body_blocks_never_shrink() {
        let src = include_str!("session_editor.rs");
        let start = src.find(".id(\"ed-body\")").unwrap();
        let end = start + src[start..].find("// Footer").unwrap();
        let body = &src[start..end];
        assert!(body.contains(".track_scroll(&self.body_scroll)"));
        assert_eq!(
            body.matches(".child(\n").count(),
            body.matches(".flex_none()").count(),
            "{body}"
        );
    }

    /// S13.02 (BUG-044): removing PROD from a session is a deliberate two-step Save (UI_SPEC §5), and the editor
    /// says so: the first Save only asks, names the change, and turns the buttons into "Confirm save" /
    /// "Confirm & connect"; the second Save of the same change applies it; any edit in between asks again.
    #[test]
    fn removing_prod_takes_a_visible_second_save() {
        let mut old = myxterm_sessions::entry("fw", "192.0.2.1", Some("admin"), None);
        old.environment = Some("prod".into());
        let mut new = old.clone();
        new.environment = None;
        let risky = risky_changes(&old, &new, false);
        assert_eq!(risky, vec!["environment: prod → (none)".to_string()]);
        // First Save: nothing shown yet, so it asks.
        assert!(needs_confirm(&risky, None));
        assert_eq!(save_labels(false), ("保存", "保存并连接"));
        // While it asks, the buttons and the footer say the next press applies it.
        assert_eq!(save_labels(true), ("确认保存", "确认并连接"));
        let text = confirm_text(&risky);
        assert!(
            text.starts_with("移除生产环境标记：environment: prod → (none)。"),
            "{text}"
        );
        assert!(text.contains("尚未保存"), "{text}");
        assert!(text.contains("确认保存"), "{text}");
        // Second Save of the same change: applied.
        assert!(!needs_confirm(&risky, Some(&risky)));
        // Picking another environment in between: asks again, with the new change.
        new.environment = Some("lab".into());
        let other = risky_changes(&old, &new, false);
        assert!(needs_confirm(&other, Some(&risky)));
        // A custom label is not PROD either.
        new.environment = Some("Acme DR".into());
        assert_eq!(
            risky_changes(&old, &new, false),
            vec!["environment: prod → Acme DR".to_string()]
        );
        // Non-environment PROD changes keep the general wording.
        let mut moved = old.clone();
        moved.host = "192.0.2.9".into();
        let r = risky_changes(&old, &moved, false);
        assert!(confirm_text(&r).starts_with("修改生产会话：host:"));
        // Nothing risky (or a non-PROD session): one Save applies.
        assert!(!needs_confirm(&[], None));
        let mut lab = old.clone();
        lab.environment = Some("lab".into());
        let mut none = lab.clone();
        none.environment = None;
        assert!(risky_changes(&lab, &none, false).is_empty());
    }

    #[test]
    fn prod_edits_that_change_the_target_need_confirmation() {
        let mut old = myxterm_sessions::entry("fw", "192.0.2.1", Some("admin"), None);
        old.environment = Some("prod".into());
        let mut new = old.clone();
        new.notes = Some("renamed rack".into());
        new.name = "fw-renamed".into();
        assert!(
            risky_changes(&old, &new, false).is_empty(),
            "cosmetic edits pass"
        );
        new.host = "192.0.2.2".into();
        new.environment = Some("lab".into());
        new.ssh.agent_forwarding = true;
        let r = risky_changes(&old, &new, false);
        assert_eq!(r.len(), 3, "{r:?}");
        assert!(r[0].starts_with("host: 192.0.2.1 → 192.0.2.2"));
        let mut x = old.clone();
        x.ssh.x11 = true;
        assert!(
            risky_changes(&old, &x, false).is_empty(),
            "untrusted X11 isn't a widening worth a second Save"
        );
        x.ssh.x11_trusted = true;
        assert_eq!(
            risky_changes(&old, &x, false),
            vec!["X11 forwarding: off → trusted".to_string()]
        );
        assert!(
            risky_changes(&old, &new, true).is_empty(),
            "new sessions have nothing to diff"
        );
        old.environment = Some("lab".into());
        assert!(
            risky_changes(&old, &new, false).is_empty(),
            "non-PROD sessions edit freely"
        );
    }

    #[test]
    fn prod_proxy_changes_need_confirmation() {
        let mut old = myxterm_sessions::entry("fw", "192.0.2.1", Some("admin"), None);
        old.environment = Some("prod".into());
        let mut new = old.clone();
        new.ssh.proxy = Some(Proxy {
            kind: ProxyKind::Socks5,
            host: "proxy.corp".into(),
            port: 1080,
            username: None,
            credential: None,
        });
        assert_eq!(
            risky_changes(&old, &new, false),
            vec!["proxy: (none) → socks5 proxy.corp:1080".to_string()]
        );
        new.ssh.proxy = None;
        new.ssh.proxy_command = vec!["aws".into(), "ssm".into(), "start-session".into()];
        let r = risky_changes(&old, &new, false);
        assert_eq!(r, vec!["proxy: (none) → aws ssm start-session".to_string()]);
    }

    #[test]
    fn prod_serial_port_and_type_changes_need_confirmation() {
        let mut old = myxterm_sessions::entry("core console", "", None, None);
        old.kind = Kind::Serial;
        old.serial.port = "/dev/cu.usbserial-1".into();
        old.environment = Some("prod".into());
        let mut new = old.clone();
        new.serial.port = "/dev/cu.usbserial-2".into();
        let r = risky_changes(&old, &new, false);
        assert_eq!(r, ["串口: /dev/cu.usbserial-1 → /dev/cu.usbserial-2"]);
        new.serial.port = old.serial.port.clone();
        new.kind = Kind::Telnet;
        assert_eq!(risky_changes(&old, &new, false), ["type: Serial → Telnet"]);
    }

    /// SESSION_LOGGING_R1 M8: on PROD, turning automatic logging off or moving or renaming the log is a risky change.
    #[test]
    fn prod_log_changes_need_confirmation() {
        let mut old = myxterm_sessions::entry("fw", "192.0.2.1", Some("admin"), None);
        old.environment = Some("prod".into());
        let mut new = old.clone();
        new.log.format = Some(LogFormat::Raw);
        new.log.timestamps = Some(LogStamps::Utc);
        new.log.mode = LogMode::Always;
        assert!(
            risky_changes(&old, &new, false).is_empty(),
            "more logging is not risky"
        );
        new.log.mode = LogMode::Never;
        new.log.folder = Some("Elsewhere".into());
        new.log.template = Some("{host}.log".into());
        new.log.if_exists = Some(LogIfExists::Append);
        let r = risky_changes(&old, &new, false);
        assert_eq!(r.len(), 4, "{r:?}");
        assert!(
            r[0].starts_with("log automatically: 应用设置 → never"),
            "{r:?}"
        );
        assert!(
            r.iter().any(|x| x == "日志目录: （应用设置） → Elsewhere"),
            "{r:?}"
        );
        assert!(
            r.iter().any(|x| x == "日志已存在时: （应用设置） → append"),
            "{r:?}"
        );
        old.environment = None;
        assert!(risky_changes(&old, &new, false).is_empty());
    }
}

/// SESS-002 in the real editor: the "Custom…" chip and its name field by keyboard, and what Save keeps.
#[cfg(test)]
mod env_custom_ui_tests {
    use super::*;
    use gpui::{Entity, TestAppContext, VisualTestContext};

    fn open<'a>(
        cx: &'a mut TestAppContext,
        env: Option<&str>,
    ) -> (Entity<SessionEditor>, &'a mut VisualTestContext) {
        let mut e = myxterm_sessions::entry("fw", "192.0.2.1", Some("admin"), None);
        e.environment = env.map(str::to_string);
        let (ed, cx) = cx.add_window_view(|window, cx| {
            SessionEditor::new(Some(&e), Vec::new(), Vec::new(), Vec::new(), window, cx)
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        (ed, cx)
    }

    fn focused(ed: &Entity<SessionEditor>, stop: Stop, cx: &mut VisualTestContext) -> bool {
        cx.update(|window, cx| {
            ed.read(cx)
                .stop_handle(stop, cx)
                .is_some_and(|h| h.is_focused(window))
        })
    }

    fn focus(ed: &Entity<SessionEditor>, stop: Stop, cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            let h = ed.read(cx).stop_handle(stop, cx).expect("a stop");
            window.focus(&h, cx);
        });
        cx.run_until_parked();
    }

    fn saved_env(ed: &Entity<SessionEditor>, cx: &mut VisualTestContext) -> Option<String> {
        cx.update(|_, cx| ed.read(cx).build(cx))
            .expect("the form is valid")
            .environment
    }

    /// End picks "Custom…" (the last chip), Tab goes to its name field, the typed name is the environment, Tab
    /// goes on to the page tabs and Shift+Tab comes back; Home (None) hides the field again.
    #[gpui::test]
    fn the_custom_chip_and_its_field_by_keyboard(cx: &mut TestAppContext) {
        let (ed, cx) = open(cx, None);
        let env = Stop::Group(Group::Env);
        let field = Stop::Field(Field::EnvCustom);
        focus(&ed, env, cx);
        cx.simulate_keystrokes("end");
        assert!(ed.read_with(cx, |e, _| e.env_custom));
        assert!(focused(&ed, env, cx), "arrow keys stay on the chips");
        assert_eq!(
            saved_env(&ed, cx),
            None,
            "an empty custom name is no environment"
        );
        cx.simulate_keystrokes("tab");
        assert!(focused(&ed, field, cx));
        cx.simulate_keystrokes("q a");
        assert_eq!(saved_env(&ed, cx).as_deref(), Some("qa"));
        cx.simulate_keystrokes("tab");
        assert!(focused(&ed, Stop::Group(Group::Pages), cx));
        cx.simulate_keystrokes("shift-tab");
        assert!(focused(&ed, field, cx));
        cx.simulate_keystrokes("shift-tab");
        assert!(focused(&ed, env, cx));
        cx.simulate_keystrokes("home");
        assert!(!ed.read_with(cx, |e, _| e.env_custom));
        assert_eq!(saved_env(&ed, cx), None);
        cx.simulate_keystrokes("tab");
        assert!(
            focused(&ed, Stop::Group(Group::Pages), cx),
            "no hidden field in the way"
        );
    }

    /// A session tagged with a value that has no chip (imported "qa") opens on "Custom…" with that value, and Save
    /// keeps it; "live" typed there is saved as typed and counts as PROD; a too-long name is refused.
    #[gpui::test]
    fn an_unknown_tag_opens_as_custom_and_save_keeps_what_was_typed(cx: &mut TestAppContext) {
        let (ed, cx) = open(cx, Some("qa"));
        assert!(ed.read_with(cx, |e, _| e.env_custom));
        assert_eq!(saved_env(&ed, cx).as_deref(), Some("qa"));
        let text = ed.read_with(cx, |e, _| e.env_text.clone());
        cx.update(|_, cx| text.update(cx, |t, cx| t.set_text("live", cx)));
        let saved = saved_env(&ed, cx).expect("an environment");
        assert_eq!(saved, "live");
        assert!(myxterm_sessions::is_prod_env(&saved));
        cx.update(|_, cx| text.update(cx, |t, cx| t.set_text("thirteen-char", cx)));
        let err = cx.update(|_, cx| ed.read(cx).build(cx)).unwrap_err();
        assert!(err.contains("环境名称"), "{err}");
    }

    /// A built-in tag in another spelling opens on its own chip, the custom field hidden, and Save keeps it as it is.
    #[gpui::test]
    fn a_builtin_spelling_opens_on_its_chip(cx: &mut TestAppContext) {
        let (ed, cx) = open(cx, Some("PRODUCTION"));
        assert!(!ed.read_with(cx, |e, _| e.env_custom));
        assert_eq!(saved_env(&ed, cx).as_deref(), Some("PRODUCTION"));
    }
}
