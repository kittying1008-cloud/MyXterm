//! RDP and VNC sessions opened in the system client (SESS-111). MyXterm doesn't embed a viewer yet (PROTO-003/004).
//!
//! What runs, per OS (picked by [`plan`], a pure function so every OS's argv is unit-tested everywhere):
//! - **RDP** · macOS: a generated `.rdp` file opened with `/usr/bin/open` (Microsoft's Windows App or the older
//!   Remote Desktop app handles it); Homebrew `sdl-freerdp`/`xfreerdp` when no Microsoft app is installed.
//!   Windows: `mstsc.exe <file.rdp> /v:host:port`. Linux: Remmina (`remmina -c rdp://…`, it has a password dialog),
//!   else FreeRDP (`sdl-freerdp3`, `sdl-freerdp`, `xfreerdp3`, `xfreerdp`: `/v:host:port /u:user`, `/cert:tofu` only
//!   when the session ticks it).
//! - **VNC** · macOS: `open vnc://host:port` (Screen Sharing, or the user's default VNC app). Windows: TigerVNC,
//!   RealVNC, TightVNC or UltraVNC from Program Files or `PATH` (`host::port`). Linux: `vncviewer host::port`, else
//!   Remmina.
//!
//! Security: every program gets a structured argument vector (never a shell). Host and port are validated as for SSH
//! ([`crate::connect`]); the user name by [`valid_desktop_user`] (a Windows name may hold spaces and any letters), so
//! no value can start with `-` or carry a newline into the `.rdp` file. There is no
//! password anywhere in this module: the client asks for it. The `.rdp` file is written into a private directory
//! (0700, the file 0600 on Unix), holds only address, user name and screen mode, and is deleted after launch.

use myxterm_sessions::{Entry, Kind, RDP_PORT, VNC_PORT};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Mac,
    Windows,
    Linux,
}

impl Os {
    pub const fn current() -> Os {
        if cfg!(target_os = "macos") {
            Os::Mac
        } else if cfg!(windows) {
            Os::Windows
        } else {
            Os::Linux
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Rdp,
    Vnc,
}

impl Protocol {
    pub fn name(self) -> &'static str {
        match self {
            Protocol::Rdp => "RDP",
            Protocol::Vnc => "VNC",
        }
    }
}

/// A validated RDP/VNC destination. Deliberately has no password field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    pub fullscreen: bool,
    pub cert_tofu: bool,
}

impl Target {
    /// `host:port`, IPv6 in brackets.
    pub fn address(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// The same session, reached at `127.0.0.1:port` (the local end of an SSH tunnel).
    pub fn through_local_port(&self, port: u16) -> Target {
        Target {
            host: "127.0.0.1".into(),
            port,
            ..self.clone()
        }
    }

    /// `rdp://[user@]host:port` / `vnc://…` (Remmina, macOS Screen Sharing). The user is percent-encoded.
    fn url(&self) -> String {
        let scheme = match self.protocol {
            Protocol::Rdp => "rdp",
            Protocol::Vnc => "vnc",
        };
        let user = self
            .user
            .as_deref()
            .map(|u| format!("{}@", percent_encode(u)))
            .unwrap_or_default();
        let host = if self.host.contains(':') {
            format!("[{}]", self.host.replace('%', "%25"))
        } else {
            self.host.clone()
        };
        format!("{scheme}://{user}{host}:{}", self.port)
    }

    /// `host::port`, the VNC viewers' "port, not display number" form.
    fn vnc_address(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]::{}", self.host, self.port)
        } else {
            format!("{}::{}", self.host, self.port)
        }
    }
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// Characters Windows forbids in a user name (they would also break a client's command line or `.rdp` line).
const FORBIDDEN_IN_DESKTOP_USER: &[char] = &[
    '"', '/', '[', ']', ':', ';', '|', '=', ',', '+', '*', '?', '<', '>',
];

/// Invisible characters that could make a user name look like another one in the identity strip, or end a line.
fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}'
    )
}

/// An RDP/VNC user name, checked after trimming. It names a Windows (or VNC server) account, so the SSH rules of
/// [`crate::connect::valid_user`] don't apply: spaces, any letters (`Иван Петров`), apostrophes, `user@domain`
/// (UPN) and one `DOMAIN\user` (`.\user` for a local account) are fine. At most 256 characters; no control or
/// invisible characters (a `.rdp` line or the identity strip can't be split or faked); none of
/// `" / [ ] : ; | = , + * ? < >`; no leading `-` (never read as an option by a client).
pub(crate) fn valid_desktop_user(u: &str) -> bool {
    let u = u.trim();
    if u.is_empty() || u.chars().count() > 256 || u.starts_with('-') {
        return false;
    }
    if u.chars()
        .any(|c| c.is_control() || invisible(c) || FORBIDDEN_IN_DESKTOP_USER.contains(&c))
    {
        return false;
    }
    match u.split_once('\\') {
        None => true,
        Some((domain, name)) => {
            !domain.trim().is_empty() && !name.trim().is_empty() && !name.contains('\\')
        }
    }
}

/// The validated target of a saved RDP/VNC session; the error names the field.
pub fn target(e: &Entry) -> Result<Target, String> {
    let protocol = match e.kind {
        Kind::Rdp => Protocol::Rdp,
        Kind::Vnc => Protocol::Vnc,
        _ => return Err("not a remote desktop session".into()),
    };
    let host = e.host.trim();
    if host.is_empty() {
        return Err("host is required".into());
    }
    if !crate::connect::valid_host(host) {
        return Err(format!("invalid host `{host}`"));
    }
    // Checked and kept trimmed (the editor and the RDP tab trim it too); an all-blank name means none.
    let user = match e.user.as_deref().map(str::trim) {
        Some("") | None => None,
        Some(u) if valid_desktop_user(u) => Some(u.to_string()),
        Some(u) => return Err(format!("invalid user name `{}`", u.escape_debug())),
    };
    if e.port == Some(0) {
        return Err("端口必须为 1–65535".into());
    }
    if let Some(v) = e.desktop.tunnel_via.as_deref()
        && (v.trim().is_empty() || v.chars().any(char::is_control))
    {
        return Err("tunnel: pick a saved SSH session".into());
    }
    Ok(Target {
        protocol,
        host: host.to_string(),
        port: e.port.unwrap_or(match protocol {
            Protocol::Rdp => RDP_PORT,
            Protocol::Vnc => VNC_PORT,
        }),
        user,
        fullscreen: e.desktop.fullscreen,
        cert_tofu: e.desktop.cert_tofu,
    })
}

/// Content of the temporary `.rdp` file: address, user name and screen mode only (CRLF; the user name as typed, spaces
/// included: a `.rdp` value runs to the end of its line). Never a password. Written by [`rdp_file_bytes`].
pub fn rdp_file(t: &Target) -> String {
    let mut s = format!("full address:s:{}\r\n", t.address());
    if let Some(u) = &t.user {
        s.push_str(&format!("username:s:{u}\r\n"));
    }
    s.push_str(&format!(
        "screen mode id:i:{}\r\n",
        if t.fullscreen { 2 } else { 1 }
    ));
    s
}

/// The bytes of the `.rdp` file for `os`. ASCII content is written as is everywhere (unchanged). A non-ASCII user
/// name (`Иван Петров`) is UTF-8 on macOS and Linux, and on Windows UTF-16LE with a byte-order mark, the encoding
/// mstsc saves `.rdp` files in: plain bytes would be read in the ANSI code page and garble the name.
pub fn rdp_file_bytes(os: Os, content: &str) -> Vec<u8> {
    if os != Os::Windows || content.is_ascii() {
        return content.as_bytes().to_vec();
    }
    let mut b = vec![0xFF, 0xFE];
    for unit in content.encode_utf16() {
        b.extend_from_slice(&unit.to_le_bytes());
    }
    b
}

/// What [`plan`] may look at: lookups are injected so the plan is pure and testable for every OS.
pub struct Probe<'a> {
    /// A program on `PATH` (or the usual install dirs); `name` without `.exe`.
    pub on_path: &'a dyn Fn(&str) -> Option<PathBuf>,
    /// Whether a file or app bundle exists.
    pub exists: &'a dyn Fn(&Path) -> bool,
    /// Windows `%ProgramFiles%` directories.
    pub program_files: Vec<PathBuf>,
    /// Windows `System32`.
    pub system32: Option<PathBuf>,
    /// macOS application folders (`/Applications`, `~/Applications`).
    pub app_dirs: Vec<PathBuf>,
}

impl Probe<'static> {
    /// The real machine.
    pub fn system() -> Probe<'static> {
        let mut app_dirs = vec![PathBuf::from("/Applications")];
        if let Some(h) = crate::platform::home_dir() {
            app_dirs.push(h.join("Applications"));
        }
        fn exists(p: &Path) -> bool {
            p.exists()
        }
        Probe {
            on_path: &crate::platform::find_program,
            exists: &exists,
            program_files: crate::platform::program_files(),
            system32: crate::platform::system32(),
            app_dirs,
        }
    }
}

/// One client launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// Shown to the user: "Windows App", "Remote Desktop Connection", "xfreerdp" …
    pub client: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Write this `.rdp` content to the path given to [`plan`] before starting the program.
    pub rdp_file: Option<String>,
    /// The program hands the session to another app and exits at once (`open`): wait for its status.
    pub hands_off: bool,
}

/// Where to get a client when none is installed.
pub const MAC_RDP_CLIENT_URL: &str = "https://apps.apple.com/app/windows-app/id1295203466";

fn no_client(os: Os, p: Protocol) -> String {
    match (os, p) {
        (Os::Mac, Protocol::Rdp) => format!(
            "No app on this Mac opens .rdp files. Install Microsoft's Windows App: {MAC_RDP_CLIENT_URL}"
        ),
        (Os::Mac, Protocol::Vnc) => {
            "Screen Sharing wasn't found; it ships with macOS in /System/Applications/Utilities."
                .into()
        }
        (Os::Windows, Protocol::Rdp) => {
            "Remote Desktop Connection (mstsc.exe) wasn't found in System32.".into()
        }
        (Os::Windows, Protocol::Vnc) => {
            "No VNC viewer found. Install TigerVNC (https://tigervnc.org) or RealVNC Viewer.".into()
        }
        (Os::Linux, Protocol::Rdp) => {
            "No RDP client found. Install Remmina or FreeRDP (e.g. sudo apt install remmina)."
                .into()
        }
        (Os::Linux, Protocol::Vnc) => {
            "No VNC viewer found. Install TigerVNC (tigervnc-viewer) or Remmina.".into()
        }
    }
}

fn freerdp_args(t: &Target) -> Vec<String> {
    let mut args = vec![format!("/v:{}", t.address())];
    if let Some(u) = &t.user {
        args.push(format!("/u:{u}"));
    }
    if t.fullscreen {
        args.push("/f".into());
    }
    if t.cert_tofu {
        args.push("/cert:tofu".into());
    }
    args
}

const FREERDP: [&str; 4] = ["sdl-freerdp3", "sdl-freerdp", "xfreerdp3", "xfreerdp"];

fn freerdp(t: &Target, probe: &Probe) -> Option<Launch> {
    FREERDP.iter().find_map(|name| {
        (probe.on_path)(name).map(|program| Launch {
            client: (*name).to_string(),
            program,
            args: freerdp_args(t),
            rdp_file: None,
            hands_off: false,
        })
    })
}

fn remmina(t: &Target, probe: &Probe) -> Option<Launch> {
    (probe.on_path)("remmina").map(|program| Launch {
        client: "Remmina".into(),
        program,
        args: vec!["-c".into(), t.url()],
        rdp_file: None,
        hands_off: false,
    })
}

/// Whether [`plan`] finds a system RDP client here. With none, an RDP session left on "As in Settings" opens in a
/// MyXterm tab when the helper is installed (a fresh Linux install has no Remmina/FreeRDP), instead of an error.
/// macOS always has a fallback (`open` reports a missing `.rdp` handler itself), so this is `true` there.
pub fn rdp_client_available(os: Os, probe: &Probe) -> bool {
    let t = Target {
        protocol: Protocol::Rdp,
        host: "localhost".into(),
        port: 3389,
        user: None,
        fullscreen: false,
        cert_tofu: false,
    };
    plan(os, &t, probe, Path::new("probe.rdp")).is_ok()
}

/// Picks the client and builds its argument vector. `rdp_path` is where the caller will write the `.rdp` file.
pub fn plan(os: Os, t: &Target, probe: &Probe, rdp_path: &Path) -> Result<Launch, String> {
    let open = PathBuf::from("/usr/bin/open");
    match (os, t.protocol) {
        (Os::Mac, Protocol::Rdp) => {
            let ms_app = ["Windows App.app", "Microsoft Remote Desktop.app"]
                .iter()
                .find(|app| probe.app_dirs.iter().any(|d| (probe.exists)(&d.join(app))));
            if ms_app.is_none()
                && let Some(l) = freerdp(t, probe)
            {
                return Ok(l);
            }
            // Without a Microsoft app another .rdp handler may still be registered; `open` reports if none is.
            Ok(Launch {
                client: ms_app
                    .map_or("the default RDP app", |a| a.trim_end_matches(".app"))
                    .into(),
                program: open,
                args: vec![rdp_path.to_string_lossy().into_owned()],
                rdp_file: Some(rdp_file(t)),
                hands_off: true,
            })
        }
        (Os::Mac, Protocol::Vnc) => Ok(Launch {
            client: "Screen Sharing".into(),
            program: open,
            args: vec![t.url()],
            rdp_file: None,
            hands_off: true,
        }),
        (Os::Windows, Protocol::Rdp) => {
            let program = probe
                .system32
                .as_ref()
                .map(|d| d.join("mstsc.exe"))
                .filter(|p| (probe.exists)(p))
                .ok_or_else(|| no_client(os, t.protocol))?;
            Ok(Launch {
                client: "Remote Desktop Connection".into(),
                program,
                args: vec![
                    rdp_path.to_string_lossy().into_owned(),
                    format!("/v:{}", t.address()),
                ],
                rdp_file: Some(rdp_file(t)),
                hands_off: false,
            })
        }
        (Os::Windows, Protocol::Vnc) => {
            const VIEWERS: [(&str, &str); 4] = [
                ("TigerVNC", "TigerVNC\\vncviewer.exe"),
                ("RealVNC Viewer", "RealVNC\\VNC Viewer\\vncviewer.exe"),
                ("TightVNC", "TightVNC\\tvnviewer.exe"),
                ("UltraVNC", "uvnc bvba\\UltraVNC\\vncviewer.exe"),
            ];
            let installed = VIEWERS.iter().find_map(|(name, rel)| {
                probe
                    .program_files
                    .iter()
                    .map(|d| d.join(rel))
                    .find(|p| (probe.exists)(p))
                    .map(|p| (name.to_string(), p))
            });
            let found = installed
                .or_else(|| (probe.on_path)("vncviewer").map(|p| ("vncviewer".into(), p)))
                .or_else(|| (probe.on_path)("tvnviewer").map(|p| ("TightVNC".into(), p)))
                .ok_or_else(|| no_client(os, t.protocol))?;
            Ok(Launch {
                client: found.0,
                program: found.1,
                args: vec![t.vnc_address()],
                rdp_file: None,
                hands_off: false,
            })
        }
        (Os::Linux, Protocol::Rdp) => remmina(t, probe)
            .or_else(|| freerdp(t, probe))
            .ok_or_else(|| no_client(os, t.protocol)),
        (Os::Linux, Protocol::Vnc) => (probe.on_path)("vncviewer")
            .map(|program| Launch {
                client: "vncviewer".into(),
                program,
                args: vec![t.vnc_address()],
                rdp_file: None,
                hands_off: false,
            })
            .or_else(|| remmina(t, probe))
            .ok_or_else(|| no_client(os, t.protocol)),
    }
}

/// Where one launch's `.rdp` file goes: its own fresh folder in the private directory, and the file named after the
/// session, because Windows App and mstsc title the remote window with the file name ("win-lab", not
/// "myxterm-18ec…-0"). The folder is created by [`write_private`].
pub fn rdp_path(dir: &Path, session_name: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dir.join(format!(
        "myxterm-{nanos:x}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ))
    .join(format!("{}.rdp", rdp_file_stem(session_name)))
}

/// A session name as one plain file name on every OS: letters, digits, space, `.`, `_`, `-`; anything else becomes
/// `-`; no leading dot or dash; at most 64 characters; "Remote desktop" when nothing is left.
fn rdp_file_stem(name: &str) -> String {
    let mapped: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    let stem = mapped
        .trim_start_matches(['.', '-', ' '])
        .trim_end_matches(['.', ' ']);
    if stem.is_empty() {
        "远程桌面".into()
    } else {
        stem.into()
    }
}

/// Creates `path` (never overwrites; 0600 on Unix) with `content`.
pub fn write_private(path: &Path, content: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        #[cfg(unix)]
        let b = {
            use std::os::unix::fs::DirBuilderExt;
            let mut b = std::fs::DirBuilder::new();
            b.mode(0o700);
            b
        };
        #[cfg(not(unix))]
        let b = std::fs::DirBuilder::new();
        match b.create(parent) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut f = o.open(path)?;
    f.write_all(content)?;
    f.sync_all()
}

/// Deletes `.rdp` files older than `age` in `dir` (left behind if MyXterm quit before its delayed delete ran).
pub fn sweep(dir: &Path, age: std::time::Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        let Some(name) = p.file_name().and_then(|f| f.to_str()) else {
            continue;
        };
        if !name.starts_with("myxterm-") {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|el| el >= age);
        if !old {
            continue;
        }
        match e.file_type() {
            // A launch folder: only its .rdp files, then the folder if that left it empty.
            Ok(t) if t.is_dir() => remove_launch_folder(&p),
            // Files from before launch folders existed.
            Ok(t) if t.is_file() && name.ends_with(".rdp") => {
                let _ = std::fs::remove_file(&p);
            }
            _ => {}
        }
    }
}

/// Removes the `.rdp` files in one launch folder, then the folder itself if it is empty. Never follows links and
/// never removes anything else.
fn remove_launch_folder(folder: &Path) {
    if let Ok(files) = std::fs::read_dir(folder) {
        for f in files.flatten() {
            let is_rdp = f.file_type().is_ok_and(|t| t.is_file())
                && f.path().extension().is_some_and(|x| x == "rdp");
            if is_rdp {
                let _ = std::fs::remove_file(f.path());
            }
        }
    }
    let _ = std::fs::remove_dir(folder);
}

/// Seconds after launch at which the `.rdp` file is deleted (the client has read it by then).
pub const RDP_FILE_LIFETIME: std::time::Duration = std::time::Duration::from_secs(20);

/// How a launched client ended, reported by its watcher thread.
#[derive(Debug, Clone)]
pub struct ClientExit {
    pub client: String,
    pub success: bool,
    pub code: Option<i32>,
    /// Exited within [`QUICK_EXIT`]: most likely a failure to connect, worth reporting.
    pub quick: bool,
    /// Last stderr lines (control characters replaced), bounded.
    pub tail: String,
}

pub const QUICK_EXIT: std::time::Duration = std::time::Duration::from_secs(8);

/// Last `max` non-empty lines of `text`, control characters replaced, each line capped.
pub fn tail_lines(text: &str, max: usize) -> String {
    let lines: Vec<String> = text
        .lines()
        .map(|l| {
            l.chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .take(200)
                .collect::<String>()
                .trim()
                .to_string()
        })
        .filter(|l| !l.is_empty())
        .collect();
    lines[lines.len().saturating_sub(max)..].join(" · ")
}

/// Turns `open`'s failure into the precise reason.
pub fn open_failure(stderr: &str, t: &Target) -> String {
    let s = tail_lines(stderr, 2);
    if s.contains("No application knows how to open") || s.contains("kLSApplicationNotFoundErr") {
        no_client(Os::Mac, t.protocol)
    } else if s.is_empty() {
        "open failed".into()
    } else {
        format!("open failed: {s}")
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Launcher: the app-side state (tunnels, PROD confirmation, outcome notices). Owned by the workspace for the life of
// the window; dropping it stops the tunnels it started.

use gpui::{AppContext, Context, EventEmitter, Task};
use myxterm_tunnels::{
    Event as TunnelEvent, Kind as TunnelKind, RunOptions, SshVia, State, Tunnel, Tunnels, Via,
};
use std::collections::HashMap;

/// A one-line outcome for the workspace banner: "Opened … in Windows App", or the precise reason it didn't.
pub struct Notice(pub String);

enum Msg {
    Tunnel(TunnelEvent),
    Exit {
        tunnel: Option<String>,
        exit: ClientExit,
    },
}

/// A launch waiting for its tunnel to come up.
struct Pending {
    target: Target,
    name: String,
    via: String,
}

pub struct Launcher {
    /// Started on first use. No control directory: these tunnels must not be touched by the Tunnels tab's
    /// orphan cleanup (ADR-0005), and they live only as long as this app.
    runner: Option<Tunnels>,
    tx: futures::channel::mpsc::UnboundedSender<Msg>,
    pending: HashMap<String, Pending>,
    /// Local port of each desktop tunnel that is starting or up.
    ports: HashMap<String, u16>,
    /// PROD session armed by a first open; the second open launches (UI_SPEC §5, like PROD multi-input).
    armed: Option<String>,
    _events: Task<()>,
}

impl EventEmitter<Notice> for Launcher {}

/// No system RDP client could open this saved session (none is installed, or no app opens `.rdp` files): the
/// workspace opens it in a MyXterm tab when the built-in engine can run, else shows `message`.
pub struct NoSystemClient {
    pub session: String,
    pub message: String,
}

impl EventEmitter<NoSystemClient> for Launcher {}

/// Whether a launch error is the "no client on this computer" one (the only failure the built-in tab can replace).
pub fn is_no_client(os: Os, p: Protocol, error: &str) -> bool {
    error == no_client(os, p)
}

fn clean_name(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(80)
        .collect()
}

impl Launcher {
    pub fn new(cx: &mut Context<Self>) -> Launcher {
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<Msg>();
        let events = cx.spawn(async move |this, cx| {
            use futures::StreamExt;
            while let Some(m) = rx.next().await {
                if this.update(cx, |l, cx| l.handle(m, cx)).is_err() {
                    break;
                }
            }
        });
        Launcher {
            runner: None,
            tx,
            pending: HashMap::new(),
            ports: HashMap::new(),
            armed: None,
            _events: events,
        }
    }

    /// "Via SSH" tunnels this launcher keeps for system RDP/VNC clients (they stop when the app quits; BUG-064).
    pub fn tunnel_count(&self) -> usize {
        self.runner.as_ref().map_or(0, |r| r.running_ids().len())
    }

    fn notice(&self, text: String, cx: &mut Context<Self>) {
        cx.emit(Notice(text));
    }

    /// Opens a saved RDP/VNC session. `via`: the saved session named by `desktop.tunnel_via`, resolved by the
    /// caller (`None` when it no longer exists).
    ///
    /// `tab_fallback`: when no system RDP client exists, emit [`NoSystemClient`] instead of the error notice (the
    /// caller then opens the built-in tab). Off when the request came from an RDP tab itself.
    pub fn open(
        &mut self,
        e: &Entry,
        via: Option<&Entry>,
        tab_fallback: bool,
        cx: &mut Context<Self>,
    ) {
        let name = clean_name(&e.name);
        let t = match target(e) {
            Ok(t) => t,
            Err(m) => {
                return self.notice(format!("Can't open \"{name}\": {m}. Edit the session."), cx);
            }
        };
        let prod = e
            .environment
            .as_deref()
            .is_some_and(myxterm_sessions::is_prod_env);
        if prod && self.armed.as_deref() != Some(e.id.as_str()) {
            self.armed = Some(e.id.clone());
            return self.notice(
                format!(
                    "\"{name}\" is a PROD session. Open it again to launch the {} client to {}.",
                    t.protocol.name(),
                    t.address()
                ),
                cx,
            );
        }
        self.armed = None;
        if e.desktop.tunnel_via.is_none() {
            let fallback = (tab_fallback && t.protocol == Protocol::Rdp).then(|| e.id.clone());
            return self.launch(t, name, None, fallback, cx);
        }
        match via {
            None => self.notice(
                format!(
                    "\"{name}\": the SSH session for its tunnel no longer exists. Edit the session."
                ),
                cx,
            ),
            Some(v) if v.kind != Kind::Ssh => self.notice(
                format!(
                    "\"{name}\": its tunnel session \"{}\" isn't an SSH session.",
                    clean_name(&v.name)
                ),
                cx,
            ),
            Some(v) => self.tunnel(e, t, v, cx),
        }
    }

    /// Starts (or reuses) a local forward `127.0.0.1:<free port> → host:port` through `via`, then launches.
    fn tunnel(&mut self, e: &Entry, t: Target, via: &Entry, cx: &mut Context<Self>) {
        let name = clean_name(&e.name);
        let via_name = clean_name(&via.name);
        let id = format!("desktop-{}", e.id);
        let tx = self.tx.clone();
        let runner = self.runner.get_or_insert_with(|| {
            let opts = RunOptions {
                control_dir: None,
                ..RunOptions::default()
            };
            Tunnels::new(opts, move |ev| {
                let _ = tx.unbounded_send(Msg::Tunnel(ev));
            })
        });
        match runner.state(&id) {
            State::Up => {
                if let Some(&port) = self.ports.get(&id) {
                    return self.launch(
                        t.through_local_port(port),
                        name,
                        Some((id, via_name)),
                        None,
                        cx,
                    );
                }
            }
            State::Starting { .. } => {
                return self.notice(
                    format!("The SSH tunnel for \"{name}\" is still connecting…"),
                    cx,
                );
            }
            State::Failed { .. } => {
                runner.stop(&id);
            }
            State::Stopped => {}
        }
        let port = match std::net::TcpListener::bind(("127.0.0.1", 0)).and_then(|l| l.local_addr())
        {
            Ok(a) => a.port(),
            Err(err) => {
                return self.notice(
                    format!("Couldn't pick a local port for the tunnel: {err}."),
                    cx,
                );
            }
        };
        let ssh = match tunnel_carrier(via) {
            Ok(s) => s,
            Err(m) => return self.notice(m, cx),
        };
        let mut tun = Tunnel::new(
            &format!("{name} ({})", t.protocol.name()),
            TunnelKind::Local,
            port,
            Via::Ssh(ssh.clone()),
        );
        tun.id = id.clone();
        tun.target_host = Some(t.host.clone());
        tun.target_port = Some(t.port);
        if let Err(err) = runner.start(&tun, &ssh) {
            return self.notice(
                format!("Couldn't start the SSH tunnel for \"{name}\": {err}."),
                cx,
            );
        }
        self.ports.insert(id.clone(), port);
        self.pending.insert(
            id,
            Pending {
                target: t.through_local_port(port),
                name: name.clone(),
                via: via_name.clone(),
            },
        );
        self.notice(
            format!("Connecting an SSH tunnel through \"{via_name}\" for \"{name}\"…"),
            cx,
        );
    }

    fn stop_tunnel(&mut self, id: &str) {
        if let Some(r) = self.runner.as_mut() {
            r.stop(id);
        }
        self.ports.remove(id);
    }

    fn handle(&mut self, m: Msg, cx: &mut Context<Self>) {
        match m {
            Msg::Tunnel(TunnelEvent::State { id, state }) => match state {
                State::Up => {
                    if let Some(p) = self.pending.remove(&id) {
                        self.launch(p.target, p.name, Some((id, p.via)), None, cx);
                    }
                }
                State::Failed { reason, .. } => {
                    if let Some(p) = self.pending.remove(&id) {
                        self.stop_tunnel(&id);
                        self.notice(
                            format!(
                                "The SSH tunnel through \"{}\" failed: {reason}. \"{}\" wasn't opened (tunnels sign in with keys or the SSH agent only).",
                                p.via, p.name
                            ),
                            cx,
                        );
                    }
                }
                State::Stopped => {
                    self.ports.remove(&id);
                }
                State::Starting { .. } => {}
            },
            Msg::Tunnel(TunnelEvent::Log { .. }) => {}
            Msg::Exit { tunnel, exit } => {
                if let Some(id) = tunnel {
                    self.stop_tunnel(&id);
                }
                if exit.quick && !exit.success {
                    let code = exit
                        .code
                        .map(|c| format!(" (exit code {c})"))
                        .unwrap_or_default();
                    let tail = if exit.tail.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", exit.tail)
                    };
                    self.notice(format!("{} closed right away{code}{tail}", exit.client), cx);
                }
            }
        }
    }

    /// Starts the client off the UI thread and reports the outcome. `tunnel`: (tunnel id, carrier name).
    /// `fallback`: the saved session to hand back as [`NoSystemClient`] when no client exists (direct launches only:
    /// the built-in tab can't use a tunnel yet).
    fn launch(
        &mut self,
        t: Target,
        name: String,
        tunnel: Option<(String, String)>,
        fallback: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let tx = self.tx.clone();
        let tunnel_id = tunnel.as_ref().map(|(id, _)| id.clone());
        cx.spawn(async move |this, cx| {
            let port = t.port;
            let protocol = t.protocol;
            let id = tunnel_id.clone();
            let file_name = name.clone();
            let res = cx
                .background_spawn(async move { run(&t, &file_name, id, tx) })
                .await;
            let _ = this.update(cx, |l, cx| match res {
                Ok(client) => {
                    let how = match &tunnel {
                        Some((_, via)) => format!(
                            " through an SSH tunnel via \"{via}\" (127.0.0.1:{port}; it closes with the client, or when MyXterm quits)"
                        ),
                        None => String::new(),
                    };
                    l.notice(format!("Opened \"{name}\" in {client}{how}."), cx);
                }
                Err(m) => {
                    if let Some(id) = &tunnel_id {
                        l.stop_tunnel(id);
                    }
                    let message = format!("Couldn't open \"{name}\": {m}");
                    match fallback {
                        Some(session) if is_no_client(Os::current(), protocol, &m) => {
                            cx.emit(NoSystemClient { session, message })
                        }
                        _ => l.notice(message, cx),
                    }
                }
            });
        })
        .detach();
    }
}

/// Plans, writes the `.rdp` file if needed, and starts the client (blocking; runs on a background thread).
fn run(
    t: &Target,
    session_name: &str,
    tunnel: Option<String>,
    tx: futures::channel::mpsc::UnboundedSender<Msg>,
) -> Result<String, String> {
    let os = Os::current();
    let dir = (t.protocol == Protocol::Rdp && os != Os::Linux)
        .then(|| crate::platform::private_cache_dir("rdp"))
        .flatten();
    if let Some(d) = &dir {
        sweep(d, std::time::Duration::from_secs(600));
    }
    let path = dir
        .as_deref()
        .map(|d| rdp_path(d, session_name))
        .unwrap_or_default();
    let l = plan(os, t, &Probe::system(), &path)?;
    let file = match &l.rdp_file {
        Some(content) => {
            if dir.is_none() {
                return Err(
                    "there's no private folder for the temporary .rdp file (the cache folder is unavailable)."
                        .into(),
                );
            }
            write_private(&path, &rdp_file_bytes(os, content))
                .map_err(|e| format!("couldn't write the .rdp file: {e}"))?;
            Some(path)
        }
        None => None,
    };
    let remove_now = |f: &Option<PathBuf>| {
        if let Some(f) = f {
            let _ = std::fs::remove_file(f);
        }
    };
    let mut cmd = std::process::Command::new(&l.program);
    cmd.args(&l.args)
        // Never inherit a Bitwarden session key from MyXterm's launch environment (VAULT-102 F10).
        .env_remove("BW_SESSION")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    if l.hands_off {
        let out = cmd.output().map_err(|e| {
            remove_now(&file);
            format!("couldn't run {}: {e}", l.program.display())
        })?;
        if !out.status.success() {
            remove_now(&file);
            return Err(open_failure(&String::from_utf8_lossy(&out.stderr), t));
        }
        delete_later(file);
        return Ok(l.client);
    }
    let child = cmd.spawn().map_err(|e| {
        remove_now(&file);
        format!("couldn't start {}: {e}", l.client)
    })?;
    delete_later(file);
    let client = l.client.clone();
    std::thread::Builder::new()
        .name("remote-desktop client".into())
        .spawn(move || watch(child, client, tunnel, tx))
        .map_err(|e| format!("couldn't watch {}: {e}", l.client))?;
    Ok(l.client)
}

/// Deletes the `.rdp` file once the client has read it (retried once; [`sweep`] catches anything left).
fn delete_later(file: Option<PathBuf>) {
    let Some(f) = file else { return };
    let _ = std::thread::Builder::new()
        .name("rdp file cleanup".into())
        .spawn(move || {
            std::thread::sleep(RDP_FILE_LIFETIME);
            if std::fs::remove_file(&f).is_err() && f.exists() {
                std::thread::sleep(std::time::Duration::from_secs(60));
                let _ = std::fs::remove_file(&f);
            }
            // The launch folder it lived in (empty now).
            if let Some(parent) = f.parent() {
                let _ = std::fs::remove_dir(parent);
            }
        });
}

/// Waits for the client, keeping the last 8 KiB of its stderr, then reports how it ended.
fn watch(
    mut child: std::process::Child,
    client: String,
    tunnel: Option<String>,
    tx: futures::channel::mpsc::UnboundedSender<Msg>,
) {
    use std::io::Read;
    let started = std::time::Instant::now();
    let mut tail: Vec<u8> = Vec::new();
    if let Some(mut err) = child.stderr.take() {
        let mut buf = [0u8; 4096];
        while let Ok(n) = err.read(&mut buf) {
            if n == 0 {
                break;
            }
            tail.extend_from_slice(&buf[..n]);
            if tail.len() > 8192 {
                tail.drain(..tail.len() - 8192);
            }
        }
    }
    let status = child.wait();
    let exit = ClientExit {
        client,
        success: status.as_ref().is_ok_and(|s| s.success()),
        code: status.ok().and_then(|s| s.code()),
        quick: started.elapsed() < QUICK_EXIT,
        tail: tail_lines(&String::from_utf8_lossy(&tail), 2),
    };
    let _ = tx.unbounded_send(Msg::Exit { tunnel, exit });
}

/// The SSH carrier for an RDP/VNC tunnel through saved session `via`. A session with a proxy is refused: the tunnel
/// runner can't use proxies yet, and connecting to its host directly would bypass the proxy (SSH_PROXIES_R1 B4).
fn tunnel_carrier(via: &myxterm_sessions::Entry) -> Result<SshVia, String> {
    if via.ssh.proxy.is_some() || !via.ssh.proxy_command.is_empty() {
        return Err(format!(
            "\"{}\" goes through a proxy, and remote-desktop tunnels can't use proxies yet. Pick another session for the tunnel.",
            via.name
        ));
    }
    Ok(SshVia::from_entry(via))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Discussion #89: only the "no client on this computer" error hands an RDP session to the built-in tab.
    #[test]
    fn only_a_missing_client_is_a_no_client_error() {
        let t = Target {
            protocol: Protocol::Rdp,
            host: "h".into(),
            port: 3389,
            user: None,
            fullscreen: false,
            cert_tofu: false,
        };
        let missing = open_failure("No application knows how to open URL file:///tmp/x.rdp", &t);
        assert!(is_no_client(Os::Mac, Protocol::Rdp, &missing));
        assert!(!is_no_client(Os::Mac, Protocol::Vnc, &missing));
        assert!(!is_no_client(
            Os::Mac,
            Protocol::Rdp,
            &open_failure("boom", &t)
        ));
        assert!(!is_no_client(
            Os::Mac,
            Protocol::Rdp,
            "couldn't write the .rdp file: full"
        ));
    }

    #[test]
    fn a_proxied_session_is_never_a_direct_tunnel_carrier() {
        let mut e = myxterm_sessions::entry("gw", "gw.example", Some("ops"), None);
        assert!(tunnel_carrier(&e).is_ok());
        e.ssh.proxy_command = vec!["nc".into(), "%h".into(), "%p".into()];
        assert!(tunnel_carrier(&e).unwrap_err().contains("proxy"));
        e.ssh.proxy_command.clear();
        e.ssh.proxy = Some(myxterm_sessions::Proxy {
            kind: myxterm_sessions::ProxyKind::Socks5,
            host: "proxy.corp".into(),
            port: 1080,
            username: None,
            credential: None,
        });
        assert!(tunnel_carrier(&e).is_err());
    }

    fn rdp(host: &str, user: Option<&str>) -> Target {
        let mut e = myxterm_sessions::entry("win", host, user, None);
        e.kind = Kind::Rdp;
        target(&e).expect("valid")
    }

    fn probe<'a>(
        on_path: &'a dyn Fn(&str) -> Option<PathBuf>,
        exists: &'a dyn Fn(&Path) -> bool,
    ) -> Probe<'a> {
        Probe {
            on_path,
            exists,
            program_files: vec![PathBuf::from("C:\\Program Files")],
            system32: Some(PathBuf::from("C:\\Windows\\System32")),
            app_dirs: vec![PathBuf::from("/Applications")],
        }
    }

    const SECRET: &str = "hunter2-Secret!";

    /// Every launch for every OS and client: nothing that looks like a password, and nothing can be an option.
    fn assert_clean(l: &Launch) {
        for a in &l.args {
            assert!(!a.contains(SECRET), "{a}");
            assert!(!a.starts_with("/p:") && !a.starts_with("-p"), "{a}");
            assert!(!a.to_lowercase().contains("password"), "{a}");
        }
        if let Some(f) = &l.rdp_file {
            assert!(!f.to_lowercase().contains("password"), "{f}");
            assert!(!f.contains(SECRET), "{f}");
            assert!(f.is_ascii());
        }
    }

    #[test]
    fn validation_matches_ssh_rules() {
        let mut e = myxterm_sessions::entry("x", "", None, None);
        e.kind = Kind::Rdp;
        assert!(target(&e).is_err(), "host is required");
        e.host = "-oProxyCommand=x".into();
        assert!(target(&e).is_err());
        e.host = "win01\nfull address:s:evil".into();
        assert!(target(&e).is_err(), "no newline into the .rdp file");
        e.host = "win01.example".into();
        e.user = Some("-u".into());
        assert!(target(&e).is_err());
        e.user = Some("CORP\\ops".into());
        e.port = Some(0);
        assert!(target(&e).is_err());
        e.port = None;
        let t = target(&e).expect("valid");
        assert_eq!((t.port, t.protocol), (3389, Protocol::Rdp));
        e.kind = Kind::Vnc;
        assert_eq!(target(&e).expect("vnc").port, 5900);
        e.kind = Kind::Ssh;
        assert!(target(&e).is_err());
    }

    #[test]
    fn rdp_file_holds_address_user_and_screen_mode_only() {
        let mut t = rdp("win01.example", Some("CORP\\ops"));
        assert_eq!(
            rdp_file(&t),
            "full address:s:win01.example:3389\r\nusername:s:CORP\\ops\r\nscreen mode id:i:1\r\n"
        );
        t.fullscreen = true;
        t.user = None;
        t.host = "2001:db8::5".into();
        assert_eq!(
            rdp_file(&t),
            "full address:s:[2001:db8::5]:3389\r\nscreen mode id:i:2\r\n"
        );
    }

    /// User feedback 2026-12-03: a Windows local account `John Smith` was refused with "invalid user name". RDP/VNC
    /// names follow Windows rules, not SSH's; SSH's stay as they were.
    #[test]
    fn windows_user_names_with_spaces_and_other_scripts_are_accepted() {
        for ok in [
            "John Smith",
            "Иван Петров",
            "CORP\\John Smith",
            ".\\John Smith",
            "john.smith@corp.example",
            "O'Brien",
            "José Müller",
            "ops",
        ] {
            assert!(valid_desktop_user(ok), "{ok}");
            assert!(
                !crate::connect::valid_user(ok) || ok == "ops",
                "SSH rules unchanged: {ok}"
            );
            let t = rdp("win01.example", Some(ok));
            assert_eq!(t.user.as_deref(), Some(ok));
        }
        let long = "a".repeat(300);
        for bad in [
            "",
            "   ",
            "a\"b",
            "a|b",
            "a/b",
            "a:b",
            "a;b",
            "a=b",
            "a,b",
            "a+b",
            "a*b",
            "a?b",
            "a<b",
            "a>b",
            "a[b]",
            "John\nSmith",
            "John\r\nfull address:s:evil",
            "John\tSmith",
            "a\u{7f}b",
            "a\u{85}b",
            "a\u{2028}b",
            "admin\u{202E}nimda",
            "zero\u{200B}width",
            "-u",
            "\\John",
            "CORP\\",
            "A\\B\\C",
            long.as_str(),
        ] {
            assert!(!valid_desktop_user(bad), "{bad:?}");
        }
        assert!(valid_desktop_user(&"a".repeat(256)));
        assert!(
            !valid_desktop_user(&"я".repeat(257)),
            "counted in characters"
        );

        let mut e = myxterm_sessions::entry("x", "win01.example", Some("a|b"), None);
        e.kind = Kind::Rdp;
        assert_eq!(target(&e).unwrap_err(), "invalid user name `a|b`");
        e.user = Some("John\nSmith".into());
        assert!(
            !target(&e).unwrap_err().contains('\n'),
            "the error never prints a raw newline"
        );
        // Kept trimmed; blank means none.
        e.user = Some("  John Smith ".into());
        assert_eq!(target(&e).unwrap().user.as_deref(), Some("John Smith"));
        e.user = Some("  ".into());
        assert_eq!(target(&e).unwrap().user, None);
    }

    /// The space (and the domain) survive every launch path intact: `.rdp` line, FreeRDP argv, Remmina URL.
    #[test]
    fn a_user_name_with_a_space_reaches_every_client_intact() {
        let t = rdp("win01.example", Some("CORP\\John Smith"));
        assert_eq!(
            rdp_file(&t),
            "full address:s:win01.example:3389\r\nusername:s:CORP\\John Smith\r\nscreen mode id:i:1\r\n"
        );
        let free = |n: &str| (n == "xfreerdp3").then(|| PathBuf::from("/usr/bin/xfreerdp3"));
        let l = plan(Os::Linux, &t, &probe(&free, &|_| false), Path::new("x")).expect("plan");
        assert_eq!(l.args, ["/v:win01.example:3389", "/u:CORP\\John Smith"]);
        let remmina = |n: &str| (n == "remmina").then(|| PathBuf::from("/usr/bin/remmina"));
        let l = plan(Os::Linux, &t, &probe(&remmina, &|_| false), Path::new("x")).expect("plan");
        assert_eq!(
            l.args,
            ["-c", "rdp://CORP%5CJohn%20Smith@win01.example:3389"]
        );
        let mstsc = |p: &Path| p == Path::new("C:\\Windows\\System32").join("mstsc.exe");
        let none = |_: &str| None;
        let l = plan(Os::Windows, &t, &probe(&none, &mstsc), Path::new("x.rdp")).expect("plan");
        assert!(
            l.rdp_file
                .as_deref()
                .is_some_and(|f| f.contains("username:s:CORP\\John Smith\r\n"))
        );
        assert!(
            !l.args.iter().any(|a| a.contains("John")),
            "mstsc reads the user from the file"
        );
        let upn = rdp("win01.example", Some("john.smith@corp.example"));
        assert_eq!(
            upn.url(),
            "rdp://john.smith%40corp.example@win01.example:3389"
        );
    }

    /// ASCII `.rdp` files are written as before; a non-ASCII name is UTF-16LE with a BOM on Windows (mstsc's own
    /// encoding) and UTF-8 elsewhere, so `Иван Петров` isn't garbled by the ANSI code page.
    #[test]
    fn rdp_file_bytes_keep_a_non_ascii_name() {
        let ascii = rdp_file(&rdp("win01.example", Some("John Smith")));
        for os in [Os::Mac, Os::Windows, Os::Linux] {
            assert_eq!(rdp_file_bytes(os, &ascii), ascii.as_bytes());
        }
        let cyr = rdp_file(&rdp("win01.example", Some("Иван Петров")));
        assert_eq!(rdp_file_bytes(Os::Mac, &cyr), cyr.as_bytes());
        let w = rdp_file_bytes(Os::Windows, &cyr);
        assert_eq!(&w[..2], &[0xFF, 0xFE]);
        let units: Vec<u16> = w[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        assert_eq!(String::from_utf16(&units).unwrap(), cyr);
        assert!(cyr.contains("username:s:Иван Петров\r\n"));
    }

    #[test]
    fn macos_rdp_opens_a_file_with_the_microsoft_app_or_falls_back() {
        let t = rdp("win01.example", Some("ops"));
        let file = Path::new("/tmp/x/myxterm-1.rdp");
        let none = |_: &str| None;
        let app = |p: &Path| p == Path::new("/Applications/Windows App.app");
        let l = plan(Os::Mac, &t, &probe(&none, &app), file).expect("plan");
        assert_eq!(l.program, PathBuf::from("/usr/bin/open"));
        assert_eq!(l.args, ["/tmp/x/myxterm-1.rdp"]);
        assert_eq!(l.client, "Windows App");
        assert!(l.hands_off);
        assert!(
            l.rdp_file
                .as_deref()
                .is_some_and(|f| f.contains("username:s:ops"))
        );
        assert_clean(&l);
        // No Microsoft app, Homebrew FreeRDP present: FreeRDP.
        let brew = |n: &str| (n == "xfreerdp").then(|| PathBuf::from("/opt/homebrew/bin/xfreerdp"));
        let l = plan(Os::Mac, &t, &probe(&brew, &|_| false), file).expect("plan");
        assert_eq!(l.client, "xfreerdp");
        assert_eq!(l.args, ["/v:win01.example:3389", "/u:ops"]);
        // Nothing at all: still `open`, which names the missing handler itself.
        let l = plan(Os::Mac, &t, &probe(&none, &|_| false), file).expect("plan");
        assert_eq!(l.client, "the default RDP app");
        assert!(
            open_failure("No application knows how to open URL file:///tmp/x.rdp", &t)
                .contains(MAC_RDP_CLIENT_URL)
        );
    }

    #[test]
    fn macos_vnc_uses_a_vnc_url() {
        let mut e = myxterm_sessions::entry("kvm", "192.0.2.30", Some("ops"), Some(5901));
        e.kind = Kind::Vnc;
        let t = target(&e).expect("valid");
        let none = |_: &str| None;
        let l = plan(Os::Mac, &t, &probe(&none, &|_| false), Path::new("/x")).expect("plan");
        assert_eq!(l.args, ["vnc://ops@192.0.2.30:5901"]);
        assert_eq!(l.client, "Screen Sharing");
        assert!(l.rdp_file.is_none() && l.hands_off);
        let v6 = Target {
            host: "fe80::1%en0".into(),
            user: Some("CORP\\ops".into()),
            ..t
        };
        assert_eq!(v6.url(), "vnc://CORP%5Cops@[fe80::1%25en0]:5901");
    }

    #[test]
    fn windows_rdp_runs_mstsc_with_the_file_and_address() {
        let t = rdp("10.1.2.3", Some("ops")).through_local_port(53211);
        let none = |_: &str| None;
        let mstsc = |p: &Path| p == Path::new("C:\\Windows\\System32").join("mstsc.exe");
        let file = Path::new("C:\\Users\\u\\AppData\\Local\\MyXterm\\rdp\\myxterm-1.rdp");
        let l = plan(Os::Windows, &t, &probe(&none, &mstsc), file).expect("plan");
        assert_eq!(
            l.program,
            Path::new("C:\\Windows\\System32").join("mstsc.exe")
        );
        assert_eq!(l.args[1], "/v:127.0.0.1:53211");
        assert_eq!(l.args[0], file.to_string_lossy());
        assert!(!l.hands_off);
        assert!(
            l.rdp_file
                .as_deref()
                .is_some_and(|f| f.starts_with("full address:s:127.0.0.1:53211"))
        );
        assert_clean(&l);
        assert!(plan(Os::Windows, &t, &probe(&none, &|_| false), file).is_err());
    }

    #[test]
    fn windows_vnc_finds_installed_viewers_in_order() {
        let mut e = myxterm_sessions::entry("kvm", "kvm.example", None, None);
        e.kind = Kind::Vnc;
        let t = target(&e).expect("valid");
        let none = |_: &str| None;
        let real = |p: &Path| p.ends_with("RealVNC\\VNC Viewer\\vncviewer.exe");
        let l = plan(Os::Windows, &t, &probe(&none, &real), Path::new("x")).expect("plan");
        assert_eq!(l.client, "RealVNC Viewer");
        assert_eq!(l.args, ["kvm.example::5900"]);
        let tiger = |p: &Path| p.ends_with("TigerVNC\\vncviewer.exe") || real(p);
        assert_eq!(
            plan(Os::Windows, &t, &probe(&none, &tiger), Path::new("x"))
                .expect("plan")
                .client,
            "TigerVNC"
        );
        let err = plan(Os::Windows, &t, &probe(&none, &|_| false), Path::new("x")).unwrap_err();
        assert!(err.contains("TigerVNC"), "{err}");
    }

    #[test]
    fn rdp_client_available_per_os() {
        let nothing = |_: &str| None;
        let no_file = |_: &Path| false;
        let remmina = |n: &str| (n == "remmina").then(|| PathBuf::from("/usr/bin/remmina"));
        let xfreerdp = |n: &str| (n == "xfreerdp3").then(|| PathBuf::from("/usr/bin/xfreerdp3"));
        assert!(!rdp_client_available(Os::Linux, &probe(&nothing, &no_file)));
        assert!(rdp_client_available(Os::Linux, &probe(&remmina, &no_file)));
        assert!(rdp_client_available(Os::Linux, &probe(&xfreerdp, &no_file)));
        assert!(!rdp_client_available(
            Os::Windows,
            &probe(&nothing, &no_file)
        ));
        assert!(rdp_client_available(
            Os::Windows,
            &probe(&nothing, &|_: &Path| true)
        ));
        // macOS: `open` is always the last resort.
        assert!(rdp_client_available(Os::Mac, &probe(&nothing, &no_file)));
    }

    #[test]
    fn linux_rdp_prefers_remmina_then_freerdp_and_tofu_only_when_ticked() {
        let mut t = rdp("win01.example", Some("ops"));
        let both = |n: &str| match n {
            "remmina" => Some(PathBuf::from("/usr/bin/remmina")),
            "xfreerdp3" => Some(PathBuf::from("/usr/bin/xfreerdp3")),
            _ => None,
        };
        let l = plan(Os::Linux, &t, &probe(&both, &|_| false), Path::new("x")).expect("plan");
        assert_eq!(l.args, ["-c", "rdp://ops@win01.example:3389"]);
        assert_clean(&l);
        let free = |n: &str| (n == "xfreerdp3").then(|| PathBuf::from("/usr/bin/xfreerdp3"));
        let l = plan(Os::Linux, &t, &probe(&free, &|_| false), Path::new("x")).expect("plan");
        assert_eq!(l.args, ["/v:win01.example:3389", "/u:ops"]);
        assert!(!l.args.iter().any(|a| a.starts_with("/cert")));
        t.cert_tofu = true;
        t.fullscreen = true;
        let l = plan(Os::Linux, &t, &probe(&free, &|_| false), Path::new("x")).expect("plan");
        assert_eq!(
            l.args,
            ["/v:win01.example:3389", "/u:ops", "/f", "/cert:tofu"]
        );
        assert_clean(&l);
        let none = |_: &str| None;
        assert!(plan(Os::Linux, &t, &probe(&none, &|_| false), Path::new("x")).is_err());
    }

    #[test]
    fn linux_vnc_uses_vncviewer_then_remmina() {
        let mut e = myxterm_sessions::entry("kvm", "2001:db8::7", None, Some(5902));
        e.kind = Kind::Vnc;
        let t = target(&e).expect("valid");
        let viewer = |n: &str| (n == "vncviewer").then(|| PathBuf::from("/usr/bin/vncviewer"));
        let l = plan(Os::Linux, &t, &probe(&viewer, &|_| false), Path::new("x")).expect("plan");
        assert_eq!(l.args, ["[2001:db8::7]::5902"]);
        let rem = |n: &str| (n == "remmina").then(|| PathBuf::from("/usr/bin/remmina"));
        let l = plan(Os::Linux, &t, &probe(&rem, &|_| false), Path::new("x")).expect("plan");
        assert_eq!(l.args, ["-c", "vnc://[2001:db8::7]:5902"]);
    }

    #[test]
    fn a_credential_on_the_session_never_reaches_args_or_file() {
        // The entry refers to a keychain credential and its notes even hold a secret: neither is ever read here.
        for kind in [Kind::Rdp, Kind::Vnc] {
            let mut e = myxterm_sessions::entry("win", "win01.example", Some("ops"), None);
            e.kind = kind;
            e.credential = Some("cred-1".into());
            e.notes = Some(format!("password {SECRET}"));
            let t = target(&e).expect("valid");
            let all = |n: &str| Some(PathBuf::from(format!("/usr/bin/{n}")));
            for os in [Os::Mac, Os::Windows, Os::Linux] {
                if let Ok(l) = plan(os, &t, &probe(&all, &|_| true), Path::new("/p/f.rdp")) {
                    assert_clean(&l);
                }
            }
        }
    }

    #[test]
    fn the_rdp_file_is_private_named_after_the_session_and_swept() {
        let dir = std::env::temp_dir().join(format!("myxterm-rdp-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let p = rdp_path(&dir, "win-lab");
        // The client titles its window with the file name.
        assert_eq!(p.file_name().and_then(|f| f.to_str()), Some("win-lab.rdp"));
        let launch = p.parent().expect("launch folder").to_path_buf();
        assert_eq!(launch.parent(), Some(dir.as_path()));
        // Two launches of one session never share a folder or a file.
        assert_ne!(rdp_path(&dir, "win-lab"), p);
        write_private(&p, b"full address:s:h:3389\r\n").expect("write");
        assert!(write_private(&p, b"x").is_err(), "never overwrites");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).expect("meta").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            let mode = std::fs::metadata(&launch)
                .expect("meta")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        let other = dir.join("keep.txt");
        std::fs::write(&other, "x").expect("write");
        let old_style = dir.join("myxterm-1-2-3.rdp");
        write_private(&old_style, b"x").expect("write");
        sweep(&dir, std::time::Duration::from_secs(3600));
        assert!(p.exists(), "fresh files stay");
        sweep(&dir, std::time::Duration::ZERO);
        assert!(
            !p.exists() && !launch.exists() && !old_style.exists() && other.exists(),
            "only our .rdp files and launch folders are swept"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_names_become_one_plain_file_name() {
        assert_eq!(rdp_file_stem("win-lab"), "win-lab");
        assert_eq!(rdp_file_stem("DC-East/Firewalls"), "DC-East-Firewalls");
        assert_eq!(rdp_file_stem("../../etc/passwd"), "etc-passwd");
        assert_eq!(rdp_file_stem("..."), "远程桌面");
        assert_eq!(rdp_file_stem("a:b*c?\"<>|\u{7}"), "a-b-c------");
        assert_eq!(rdp_file_stem("Сервер 1"), "Сервер 1");
        assert!(rdp_file_stem(&"x".repeat(300)).chars().count() <= 64);
        assert!(!rdp_file_stem("win-lab").contains(std::path::MAIN_SEPARATOR));
    }

    /// Manual check on a desktop session: really launches this OS's clients at an address nothing listens on
    /// (they show "can't connect"). `MYXTERM_LAUNCH_TEST=1 cargo nextest run -p myxterm-desktop --run-ignored all
    /// real_client_launch`. Quit the clients afterwards.
    #[test]
    #[ignore = "opens GUI clients on the desktop"]
    fn real_client_launch() {
        if std::env::var_os("MYXTERM_LAUNCH_TEST").is_none() {
            return;
        }
        let (tx, _rx) = futures::channel::mpsc::unbounded::<Msg>();
        let mut e = myxterm_sessions::entry("launch test", "127.0.0.1", None, Some(59001));
        e.kind = Kind::Vnc;
        let vnc = run(&target(&e).expect("valid"), "launch test", None, tx.clone());
        eprintln!("VNC: {vnc:?}");
        assert!(vnc.is_ok(), "{vnc:?}");
        e.kind = Kind::Rdp;
        e.user = Some("launch-test".into());
        e.port = Some(59002);
        let rdp = run(&target(&e).expect("valid"), "launch test", None, tx);
        eprintln!("RDP: {rdp:?}");
        assert!(rdp.is_ok(), "{rdp:?}");
        if let Some(dir) = crate::platform::private_cache_dir("rdp") {
            let count = || {
                std::fs::read_dir(&dir)
                    .map(|d| {
                        d.flatten()
                            .filter(|f| f.path().extension().is_some_and(|x| x == "rdp"))
                            .count()
                    })
                    .unwrap_or(0)
            };
            eprintln!("rdp files right after launch: {}", count());
            std::thread::sleep(RDP_FILE_LIFETIME + std::time::Duration::from_secs(2));
            eprintln!(
                "rdp files after {} s: {}",
                RDP_FILE_LIFETIME.as_secs() + 2,
                count()
            );
            assert_eq!(count(), 0, "the .rdp file is deleted after launch");
        }
    }

    #[test]
    fn stderr_tails_are_bounded_and_clean() {
        let t = tail_lines("a\n\n\x1b[31mb\nc\n", 2);
        assert_eq!(t, "[31mb · c");
        assert_eq!(tail_lines(&"x".repeat(1000), 1).len(), 200);
    }
}
