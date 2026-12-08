//! Quick connect / paste-to-connect parsing (UI_SPEC §15). Turns user text into a validated SSH target and a
//! structured argument vector for the system `ssh` (v0.1 transport; russh replaces it in M06). Nothing here runs a shell.

use myxterm_sessions::{Entry, ProxyKind, SshOptions, X11Forward};
use myxterm_terminal::Command;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SshTarget {
    pub user: Option<String>,
    pub host: String,
    pub port: Option<u16>,
    pub jump: Option<String>,
    pub identity_file: Option<String>,
    /// Advanced settings of a saved session (terminal connection only; the Files panel never runs a remote command).
    pub options: SshOptions,
}

impl SshTarget {
    /// `user@host:port` for display (identity strip, tab title).
    pub fn label(&self) -> String {
        let mut s = String::new();
        if let Some(u) = &self.user {
            s.push_str(u);
            s.push('@');
        }
        s.push_str(&self.host);
        if let Some(p) = self.port.filter(|p| *p != 22) {
            s.push_str(&format!(":{p}"));
        }
        s
    }

    /// Structured `ssh` invocation. `--` ends options, so a destination can never be read as an option.
    /// Options shared by the terminal and the Files panel, so OpenSSH's `%C` resolves to the same control socket.
    fn shared_options(&self) -> Vec<String> {
        let mut args = Vec::new();
        // SSH-010: terminal and Files go through the same proxy (Files never bypasses it). `from_entry` refuses a
        // proxy that can't be expressed (and a proxy with jump hosts), so the fail-closed value is only a backstop:
        // a proxied session never connects directly.
        let proxied = self.has_proxy();
        let proxy = match self.proxy_option() {
            Ok(v) if !(proxied && self.jump.is_some()) => v,
            _ => Some(FAIL_CLOSED.to_string()),
        };
        if let Some(dir) = control_dir() {
            // A proxied session never shares a master with a direct one (or with another route) to the same
            // user@host:port: `%C` doesn't cover the ProxyCommand, so a proxied session's socket is named after
            // a hash of its route and destination instead (`p` + 40 hex, as long as `%C`) (R1 B3).
            // X11 (X11_R1 M1): OpenSSH's master does the X11 setup for every session it carries, with its own
            // ForwardX11Trusted and DISPLAY, and `%C` doesn't cover them. So each X11 mode + display gets its own master:
            // an untrusted tab never rides a trusted master, and an X11 tab never rides one without X11.
            let x11 = self.system_x11().control_key();
            let name = match (&proxy, &x11) {
                (Some(v), _) => format!(
                    "p{}",
                    route_tag(&format!(
                        "{v}\0{}\0{}{}",
                        self.destination(),
                        self.port.unwrap_or(22),
                        x11.as_deref().map(|k| format!("\0{k}")).unwrap_or_default()
                    ))
                ),
                (None, Some(k)) => format!(
                    "x{}",
                    route_tag(&format!(
                        "x11\0{k}\0{}\0{}",
                        self.destination(),
                        self.port.unwrap_or(22)
                    ))
                ),
                (None, None) => "%C".to_string(),
            };
            args.extend([
                "-o".to_string(),
                format!("ControlPath={}/{name}", dir.display()),
            ]);
        }
        if let Some(p) = self.port {
            args.extend(["-p".to_string(), p.to_string()]);
        }
        match &proxy {
            // ProxyCommand before anything that could set ProxyJump: OpenSSH keeps the first of the two (R1 B1).
            Some(v) => args.extend(["-o".to_string(), format!("ProxyCommand={v}")]),
            None => {
                if let Some(j) = &self.jump {
                    args.extend(["-J".to_string(), j.clone()]);
                }
            }
        }
        if let Some(i) = &self.identity_file {
            args.extend(["-i".to_string(), i.clone()]);
        }
        args
    }

    /// The session goes through a SOCKS5/HTTP proxy or a ProxyCommand.
    pub fn has_proxy(&self) -> bool {
        self.options.proxy.is_some() || !self.options.proxy_command.is_empty()
    }

    /// The system-OpenSSH `ProxyCommand` value for this session's proxy, if any. OpenSSH expands `%` tokens in it
    /// and runs it with the user's shell (`$SHELL -c "exec ..."`), so no user text ever reaches the shell (R1 B5):
    /// - SOCKS5/HTTP: `<this executable> --proxy-connect <socks5|http> <host> <port> %h %p`. Host is letters, digits
    ///   and `. - _ :` only, port digits. No proxy sign-in here: proxy passwords need the built-in engine.
    /// - A ProxyCommand argv: `<this executable> --proxy-exec <hex argv> %h %p`. The helper decodes the argv and
    ///   starts it with no shell (exec on Unix); `%r` is filled in here from the session's user.
    ///
    /// `%h`/`%p` come from OpenSSH's own destination, which MyXterm validated (OpenSSH also refuses shell
    /// metacharacters in names it expands); the helpers check them again.
    pub fn proxy_option(&self) -> Result<Option<String>, String> {
        let o = &self.options;
        if !self.has_proxy() {
            return Ok(None);
        }
        let exe = std::env::current_exe()
            .map_err(|e| format!("can't find MyXterm's own program for the proxy helper: {e}"))?;
        let exe = quote_program(&exe)?;
        if let Some(p) = &o.proxy {
            if !myxterm_sessions::valid_proxy_host(&p.host) || p.port == 0 {
                return Err("invalid proxy host or port".into());
            }
            let kind = match p.kind {
                ProxyKind::Socks5 => "socks5",
                ProxyKind::Http => "http",
            };
            return Ok(Some(format!(
                "{exe} --proxy-connect {kind} {} {} %h %p",
                p.host, p.port
            )));
        }
        // Not verified on Windows yet (cmd.exe quoting, no exec): refused there until a Windows CI job runs it
        // (SSH_PROXIES_R2 S1). The built-in engine runs a ProxyCommand on every OS without any shell.
        if cfg!(windows) {
            return Err(
                "a proxy command with the system OpenSSH engine isn't supported on Windows yet: use the built-in engine"
                    .into(),
            );
        }
        myxterm_sessions::validate_proxy_command(&o.proxy_command)?;
        let user = self
            .user
            .clone()
            .or_else(local_user)
            .ok_or("no user name for %r: set Username in the session")?;
        let argv = myxterm_ssh::proxy::fill_user(&o.proxy_command, &user)?;
        let hex = myxterm_ssh::proxy::encode_argv(&argv)?;
        Ok(Some(format!("{exe} --proxy-exec {hex} %h %p")))
    }

    fn destination(&self) -> String {
        match &self.user {
            Some(u) => format!("{u}@{}", self.host),
            None => self.host.clone(),
        }
    }

    /// Structured `ssh` invocation. `--` ends options, so a destination can never be read as an option.
    /// The terminal's connection is an OpenSSH master (private control socket), so the Files panel reuses its
    /// authentication instead of asking for passwords or MFA codes again.
    pub fn command(&self) -> Command {
        let mut args = self.shared_options();
        let o = &self.options;
        let mut opt = |k: &str, v: String| args.extend(["-o".to_string(), format!("{k}={v}")]);
        if o.compression {
            opt("Compression", "yes".into());
        }
        let x11 = self.system_x11();
        let mut env = Vec::new();
        if let Some(display) = &x11.display {
            // Explicit both ways: distributions disagree on the ForwardX11Trusted default (Debian: yes).
            opt("ForwardX11", "yes".into());
            let trusted = x11.mode == X11Forward::Trusted;
            opt(
                "ForwardX11Trusted",
                if trusted { "yes" } else { "no" }.into(),
            );
            env.push(("DISPLAY".to_string(), display.clone()));
            // ssh runs xauth for the cookie; without XAUTHORITY xauth reads $HOME/.Xauthority. Name the real home's
            // file (myxterm_paths), so both engines read the same file even if this process runs with another HOME.
            if let Some(f) = xauthority_default() {
                env.push(("XAUTHORITY".to_string(), f));
            }
        }
        if o.agent_forwarding {
            opt("ForwardAgent", "yes".into());
        }
        if let Some(s) = o.keepalive_secs {
            opt("ServerAliveInterval", s.to_string());
        }
        if let Some(s) = o.connect_timeout_secs {
            opt("ConnectTimeout", s.to_string());
        }
        if let Some(cmd) = &o.remote_command {
            // One argv element; OpenSSH hands it to the remote login shell. Nothing is interpreted locally.
            opt("RemoteCommand", cmd.clone());
            opt("RequestTTY", "yes".into());
        }
        if control_dir().is_some() {
            args.extend([
                "-o".into(),
                "ControlMaster=auto".into(),
                "-o".into(),
                "ControlPersist=15".into(),
            ]);
        }
        args.push("--".into());
        args.push(self.destination());
        Command {
            program: Some(crate::platform::ssh_program()),
            args,
            env,
            ..Default::default()
        }
    }

    /// X11 forwarding for the system OpenSSH engine, decided from the environment without network probes or `stat`s
    /// outside the X socket folders (it runs on the UI thread).
    pub fn system_x11(&self) -> SystemX11 {
        match self.options.x11_mode() {
            X11Forward::Off => SystemX11::off(),
            m => SystemX11::decide(m, &myxterm_ssh::x11::detect::detect(false)),
        }
    }

    /// The terminal command for "Open terminal here" (SFTP-105): the same connection options (so it reuses the
    /// control master: no second sign-in), a TTY, and a constant remote command that `cd`s into `dir` (sent as base64
    /// data, never quoted into the command line: design review R1 B2) and starts the login shell. A saved session's own remote
    /// command is left out for this pane, and `RemoteCommand=none` overrides one from the user's ssh config (minor 14).
    pub fn command_in_dir(&self, dir: &str) -> Option<Command> {
        let remote = myxterm_files::terminal_here_command(dir)?;
        let mut cmd = self.command();
        let mut args = Vec::with_capacity(cmd.args.len() + 4);
        let mut it = cmd.args.drain(..).peekable();
        let ours = |v: &str| {
            let v = v.to_ascii_lowercase();
            v.starts_with("remotecommand=") || v.starts_with("requesttty=")
        };
        while let Some(a) = it.next() {
            if a == "-o" && it.peek().is_some_and(|v| ours(v)) {
                it.next();
                continue;
            }
            if a.strip_prefix("-o").is_some_and(ours) {
                continue;
            }
            if a == "--" {
                args.extend(["-o".to_string(), "RemoteCommand=none".to_string()]);
                args.push("-t".to_string());
                args.push(a);
                args.extend(it.by_ref());
                break;
            }
            args.push(a);
        }
        drop(it);
        args.push(remote);
        cmd.args = args;
        Some(cmd)
    }

    /// How the Files panel reaches this host through the terminal's connection; `None` without a safe control dir.
    /// System ssh panes to one destination share a control master (`ControlPersist`), so a pane's hang-up leaves
    /// it running. The identity of that master: equal for every pane, Files and duplicate that would reuse it.
    pub fn control_key(&self) -> Option<String> {
        (!self.is_builtin() && control_dir().is_some()).then(|| {
            format!(
                "{}\0{}",
                self.shared_options().join("\0"),
                self.destination()
            )
        })
    }

    /// `ssh <ControlPath…> -O exit -- dest`: ends the shared master (tab menu Disconnect of its last pane), so a
    /// disconnected PROD host leaves no signed-in connection behind. Structured arguments, no shell.
    pub fn control_exit_args(&self) -> Option<Vec<String>> {
        self.control_key()?;
        let mut args = self.shared_options();
        args.extend(["-O".into(), "exit".into(), "--".into(), self.destination()]);
        Some(args)
    }

    pub fn files_remote(&self) -> Option<myxterm_files::Remote> {
        control_dir()?;
        Some(myxterm_files::Remote {
            options: self.shared_options(),
            destination: self.destination(),
            label: self.label(),
        })
    }
}

/// `XAUTHORITY` for the ssh child when this process has none: `~/.Xauthority` in the real home.
fn xauthority_default() -> Option<String> {
    if std::env::var_os("XAUTHORITY").is_some_and(|v| !v.is_empty()) {
        return None; // inherited as is
    }
    myxterm_ssh::x11::xauth::default_file()?
        .to_str()
        .map(str::to_string)
}

/// What the system OpenSSH engine does about X11 for one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemX11 {
    /// The mode the session asks for (`Off` when it doesn't).
    pub mode: X11Forward,
    /// `DISPLAY` for the ssh child; `None` = no X11 option is passed.
    pub display: Option<String>,
    /// One dim line for the pane before ssh's own output.
    pub notice: Option<String>,
    /// XQuartz is installed but not running: the pane offers "Start XQuartz".
    pub start_xquartz: bool,
}

impl SystemX11 {
    fn off() -> SystemX11 {
        SystemX11 {
            mode: X11Forward::Off,
            display: None,
            notice: None,
            start_xquartz: false,
        }
    }

    /// Pure: the session's mode and a detection result.
    pub fn decide(mode: X11Forward, status: &myxterm_ssh::X11Status) -> SystemX11 {
        if mode == X11Forward::Off {
            return SystemX11::off();
        }
        let name = if mode == X11Forward::Trusted {
            "trusted"
        } else {
            "untrusted"
        };
        match status {
            myxterm_ssh::X11Status::Available { display, .. } => SystemX11 {
                mode,
                display: Some(display.raw.clone()),
                notice: Some(format!("X11 forwarding ({name}) to {}.", status.line())),
                start_xquartz: false,
            },
            myxterm_ssh::X11Status::Unavailable {
                reason,
                can_start_xquartz,
            } => SystemX11 {
                mode,
                display: None,
                notice: Some(format!(
                    "X11 forwarding unavailable: {reason}. Connecting without it."
                )),
                start_xquartz: *can_start_xquartz,
            },
        }
    }

    /// What separates control masters: the mode and display, when X11 is forwarded.
    fn control_key(&self) -> Option<String> {
        let d = self.display.as_ref()?;
        let m = if self.mode == X11Forward::Trusted {
            "trusted"
        } else {
            "untrusted"
        };
        Some(format!("{m}\0{d}"))
    }
}

/// The session editor's one-line form of a ProxyCommand argv (SSH-010): words split at unquoted whitespace;
/// `'...'` and `"..."` group (no escapes inside, so Windows paths keep their backslashes); quoted parts next to each
/// other join into one word. This only builds the list: nothing is ever run through a shell.
pub fn split_args(line: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' | '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some(q) if q == ch => break,
                        Some(o) => word.push(o),
                        None => return Err(format!("unclosed {ch} in the proxy command")),
                    }
                }
            }
            c if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        out.push(word);
    }
    Ok(out)
}

/// The inverse of [`split_args`], for showing a saved argv in the editor.
pub fn join_args(argv: &[String]) -> String {
    argv.iter()
        .map(|a| {
            if !a.is_empty()
                && !a
                    .chars()
                    .any(|c| c.is_whitespace() || c == '\'' || c == '"')
            {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', "'\"'\"'"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A ProxyCommand that fails without connecting (backstop for a proxy that can't be expressed; see `proxy_option`).
const FAIL_CLOSED: &str = if cfg!(windows) {
    "cmd.exe /c exit 1"
} else {
    "false"
};

/// MyXterm's own executable as the first ProxyCommand word (R1 B5, S4). OpenSSH expands `%` tokens and then hands
/// the string to the user's shell, so the path must be absolute (never resolved against ssh's working directory),
/// still exist (not replaced by an update: Linux reports `... (deleted)`), and use only characters that mean nothing
/// to any shell inside quotes: letters, digits, space and `/ . _ - + , : @`. It is single-quoted on Unix and
/// double-quoted on Windows (`\` allowed there; `%` and `"` refused, since cmd.exe would expand `%NAME%`).
pub(crate) fn quote_program(exe: &std::path::Path) -> Result<String, String> {
    let unusable = |why: &str| {
        format!("MyXterm's program path {why}; use the built-in SSH engine for proxies")
    };
    if !exe.is_absolute() {
        return Err(unusable("isn't absolute"));
    }
    if !exe.is_file() {
        return Err(unusable(
            "no longer exists (replaced by an update? restart MyXterm)",
        ));
    }
    let s = exe.to_str().ok_or_else(|| unusable("isn't valid text"))?;
    let safe = |c: char| c.is_ascii_alphanumeric() || " /._-+,:@".contains(c);
    if cfg!(windows) {
        if !s.chars().all(|c| safe(c) || matches!(c, '\\' | '(' | ')')) {
            return Err(unusable("has characters that can't be quoted safely"));
        }
        return Ok(format!("\"{s}\""));
    }
    if !s.chars().all(safe) {
        return Err(unusable(
            "has characters that can't be quoted safely for every shell",
        ));
    }
    Ok(format!("'{s}'"))
}

/// Short tag of a proxy route, for the control socket name (R1 B3).
fn route_tag(route: &str) -> String {
    myxterm_ssh::proxy::route_tag(route)
}

/// Private directory for OpenSSH control sockets: owned by the user, mode 0700, short enough for the 104-byte
/// Unix-socket limit. `None` (multiplexing off) if any check fails; never an unsafe shared location.
#[cfg(unix)]
pub fn control_dir() -> Option<std::path::PathBuf> {
    use std::os::unix::fs::MetadataExt;
    use std::sync::OnceLock;
    static DIR: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let home = myxterm_paths::home_dir()?;
        let uid = std::fs::metadata(&home).ok()?.uid();
        // A long home or temp path (macOS $TMPDIR is ~50 bytes) would overflow the socket path: the first candidate
        // short enough wins. /tmp is shared, but the ownership and mode checks below refuse a directory someone else made.
        // Sockets are runtime files: a portable copy keeps them out of its data folder (a FAT/exFAT stick can't hold a
        // socket) and out of the profile, in the temp directory only (APP-101).
        let layout = myxterm_paths::layout();
        let cache = layout
            .cache_dir()
            .filter(|_| !layout.is_portable())
            .map(|c| c.join("cm"));
        let dir = pick_control_dir(cache.into_iter().chain([
            std::env::temp_dir().join(format!("myxterm-cm-{uid}")),
            std::path::PathBuf::from(format!("/tmp/myxterm-cm-{uid}")),
        ]))?;
        private_dir(&dir, uid).then_some(dir)
    })
    .clone()
}

/// Makes `dir` a private (0700) directory of `uid`, or says no. Checked before anything is changed (F-SEC-5): a name
/// another local user planted in shared /tmp (a symlink to one of the victim's own directories, or their own
/// directory) is refused without a `chmod`, which would follow the link and lock the victim out of the target. A new
/// directory is created 0700 from the start; only a real directory we own is ever tightened. Between the check and
/// the `chmod` nobody else can swap our directory: /tmp is sticky, the other candidates are inside the user's own
/// directories.
#[cfg(unix)]
fn private_dir(dir: &std::path::Path, uid: u32) -> bool {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    let ours = |m: &std::fs::Metadata| m.is_dir() && m.uid() == uid;
    match std::fs::symlink_metadata(dir) {
        Ok(m) if !ours(&m) => return false,
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = dir.parent()
                && std::fs::create_dir_all(parent).is_err()
            {
                return false;
            }
            match std::fs::DirBuilder::new().mode(0o700).create(dir) {
                // Lost a race with someone creating the name: checked again below like any existing one.
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => return false,
            }
        }
        Err(_) => return false,
    }
    let Ok(m) = std::fs::symlink_metadata(dir) else {
        return false;
    };
    if !ours(&m) {
        return false;
    }
    if m.mode() & 0o077 != 0
        && std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).is_err()
    {
        return false;
    }
    std::fs::symlink_metadata(dir).is_ok_and(|m| ours(&m) && m.mode() & 0o077 == 0)
}

/// The first directory whose control sockets, including OpenSSH's temporary suffix, fit the 104-byte `sun_path`.
/// Both `%C` and our proxy/X11 route names are 40 bytes. OpenSSH first binds `<path>.<16 random characters>`;
/// counting only the final socket name would accept a directory that still makes the SSH process exit.
#[cfg(unix)]
fn pick_control_dir(
    candidates: impl IntoIterator<Item = std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    const SOCKET_PATH_CAPACITY: usize = 104;
    const CONTROL_NAME_BYTES: usize = 40;
    const TEMP_SUFFIX_BYTES: usize = 1 + 16;
    candidates.into_iter().find(|d| {
        d.as_os_str().len() + 1 + CONTROL_NAME_BYTES + TEMP_SUFFIX_BYTES < SOCKET_PATH_CAPACITY
    })
}

#[cfg(not(unix))]
pub fn control_dir() -> Option<std::path::PathBuf> {
    None // Windows OpenSSH has no ControlMaster; the russh transport (M06) provides sharing there.
}

pub(crate) fn valid_host(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 253
        && !h.starts_with('-')
        && h.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '%'))
}

pub(crate) fn valid_user(u: &str) -> bool {
    !u.is_empty()
        && u.len() <= 64
        && !u.starts_with('-')
        && u.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '\\'))
}

/// `[user@]host[:port]` or `[user@][ipv6]:port`.
pub(crate) fn parse_destination(d: &str) -> Result<(Option<String>, String, Option<u16>), String> {
    let (user, rest) = match d.rsplit_once('@') {
        Some((u, r)) => (Some(u.to_string()), r),
        None => (None, d),
    };
    if let Some(u) = &user
        && !valid_user(u)
    {
        return Err(format!("invalid user name `{u}`"));
    }
    let (host, port) = if let Some(inner) = rest.strip_prefix('[') {
        let (h, after) = inner
            .split_once(']')
            .ok_or("unclosed `[` in IPv6 address")?;
        let port = match after.strip_prefix(':') {
            Some(p) => Some(
                p.parse::<u16>()
                    .map_err(|_| format!("invalid port `{p}`"))?,
            ),
            None if after.is_empty() => None,
            None => return Err("unexpected text after `]`".into()),
        };
        (h.to_string(), port)
    } else if rest.matches(':').count() == 1 {
        let (h, p) = rest.split_once(':').unwrap_or((rest, ""));
        (
            h.to_string(),
            Some(
                p.parse::<u16>()
                    .map_err(|_| format!("invalid port `{p}`"))?,
            ),
        )
    } else {
        (rest.to_string(), None)
    };
    if !valid_host(&host) {
        return Err(format!("invalid host `{host}`"));
    }
    Ok((user, host, port))
}

/// Accepts `user@host`, `user@host:2222`, `ssh://user@host:2222`, and `ssh [-p N] [-l user] [-J jump] [-i key] user@host`.
/// Rejects everything else with a reason (never silently ignores an option that changes security, UI_SPEC §15).
pub fn parse(input: &str) -> Result<SshTarget, String> {
    // Only the first line counts: a paste can never press Enter for the user.
    let line = input.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        return Err("type a host, e.g. admin@10.0.0.1".into());
    }
    if let Some(rest) = line.strip_prefix("ssh://") {
        let dest = rest.trim_end_matches('/');
        let (user, host, port) = parse_destination(dest)?;
        return Ok(SshTarget {
            user,
            host,
            port,
            ..SshTarget::default()
        });
    }
    let words: Vec<&str> = line.split_whitespace().collect();
    let words: &[&str] = if words.first() == Some(&"ssh") {
        &words[1..]
    } else {
        &words
    };
    let mut t = SshTarget::default();
    let mut login: Option<String> = None;
    let mut it = words.iter();
    let mut dest: Option<&str> = None;
    while let Some(w) = it.next() {
        match *w {
            "-p" => {
                let v = it.next().ok_or("-p needs a port")?;
                t.port = Some(v.parse().map_err(|_| format!("invalid port `{v}`"))?);
            }
            "-l" => login = Some(it.next().ok_or("-l needs a user")?.to_string()),
            "-J" => {
                let v = it.next().ok_or("-J needs a jump host")?;
                for hop in v.split(',') {
                    parse_destination(hop)?;
                }
                t.jump = Some((*v).to_string());
            }
            "-i" => t.identity_file = Some(it.next().ok_or("-i needs a key file")?.to_string()),
            "--" => {
                dest = it.next().copied();
                break;
            }
            w if w.starts_with('-') => {
                return Err(format!(
                    "option `{w}` isn't supported in quick connect (use a saved session)"
                ));
            }
            w => {
                if dest.is_some() {
                    return Err("a remote command isn't allowed in quick connect".into());
                }
                dest = Some(w);
            }
        }
    }
    if it.next().is_some() {
        return Err("a remote command isn't allowed in quick connect".into());
    }
    let (user, host, port) = parse_destination(dest.ok_or("no destination host")?)?;
    t.host = host;
    t.user = user.or(login);
    if t.port.is_none() {
        t.port = port;
    }
    if let Some(u) = &t.user
        && !valid_user(u)
    {
        return Err(format!("invalid user name `{u}`"));
    }
    Ok(t)
}

fn clean_text(what: &str, v: &str, max: usize) -> Result<(), String> {
    if v.len() > max {
        return Err(format!("{what} is too long (max {max} characters)"));
    }
    if v.chars().any(char::is_control) {
        return Err(format!("{what} can't contain control characters"));
    }
    Ok(())
}

/// Validated SSH target of a saved session (the session editor shows the error next to the field).
pub fn from_entry(e: &Entry) -> Result<SshTarget, String> {
    let host = e.host.trim();
    if host.is_empty() {
        return Err("host is required".into());
    }
    if !valid_host(host) {
        return Err(format!("invalid host `{host}`"));
    }
    if let Some(u) = e.user.as_deref()
        && !valid_user(u)
    {
        return Err(format!("invalid user name `{u}`"));
    }
    if e.port == Some(0) {
        return Err("port must be 1–65535".into());
    }
    if let Some(j) = e.jump.as_deref() {
        for hop in j.split(',') {
            parse_destination(hop.trim()).map_err(|m| format!("jump host: {m}"))?;
        }
    }
    if let Some(i) = e.identity_file.as_deref() {
        clean_text("key file", i, 1024)?;
    }
    if let Some(cmd) = e.ssh.remote_command.as_deref() {
        clean_text("remote command", cmd, 1024)?;
    }
    e.ssh.validate_proxy()?;
    for (what, v) in [
        ("keepalive", e.ssh.keepalive_secs),
        ("connect timeout", e.ssh.connect_timeout_secs),
    ] {
        if let Some(v) = v
            && !(1..=3600).contains(&v)
        {
            return Err(format!("{what} must be 1–3600 seconds"));
        }
    }
    let t = SshTarget {
        user: e.user.clone(),
        host: host.to_string(),
        port: e.port,
        jump: e
            .jump
            .as_deref()
            .map(|j| j.split(',').map(str::trim).collect::<Vec<_>>().join(",")),
        identity_file: e.identity_file.clone(),
        options: e.ssh.clone(),
    };
    if !t.is_builtin() {
        if t.has_proxy() && t.jump.is_some() {
            return Err(
                "system ssh can't combine a proxy with jump hosts (it would drop the proxy): turn on the built-in SSH engine in Advanced SSH, or remove the jump hosts".into(),
            );
        }
        if t.options
            .proxy
            .as_ref()
            .is_some_and(|p| p.username.is_some() || p.credential.is_some())
        {
            return Err(
                "proxy sign-in needs the built-in SSH engine: turn it on in Advanced SSH, or clear the proxy user and password"
                    .into(),
            );
        }
        t.proxy_option()?;
    } else if t
        .options
        .proxy
        .as_ref()
        .is_some_and(|p| p.username.is_some() && p.credential.is_none())
    {
        return Err(
            "the proxy user name needs a password: choose a credential for the proxy, or clear the user name".into(),
        );
    }
    Ok(t)
}

/// Characters mosh's `--ssh` value may hold. Mosh splits that value into words itself, so anything that could
/// change the split (spaces, quotes, backslashes) or mean something to a shell is refused rather than escaped.
fn mosh_word(w: &str) -> bool {
    !w.is_empty()
        && w.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '-' | '_' | '~' | ':' | '+' | '@')
        })
}

/// Install hint when `mosh` isn't found.
pub fn mosh_install_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "mosh isn't installed. Install it with Homebrew (brew install mosh) or MacPorts (sudo port install mosh)."
    } else if cfg!(windows) {
        "mosh isn't available for Windows. Run it in a WSL distribution (sudo apt install mosh) from a WSL local shell session."
    } else {
        "mosh isn't installed. Install it with your package manager (sudo apt install mosh, sudo dnf install mosh)."
    }
}

/// Mosh (PROTO-002): `mosh --ssh=<ssh -p N [-i key]> -- user@host`, one argv element per word. The `--ssh` value is
/// built only from validated fields (port number, key path in a strict character set), never from free text.
/// `mosh_dir` goes first on `PATH` so mosh finds its `mosh-client` even when the app was started with a minimal
/// `PATH` (Finder, desktop launchers); a UTF-8 locale is set when none is (mosh refuses to start without one).
pub fn mosh_command(
    e: &Entry,
    mosh: &std::path::Path,
    ssh_program: &str,
    path_var: Option<&str>,
    locale: &[(&str, Option<&str>)],
) -> Result<Command, String> {
    let t = from_entry(e)?;
    if t.jump.is_some() {
        return Err("mosh can't use jump hosts: its UDP traffic goes straight to the host".into());
    }
    if t.options.proxy.is_some() || !t.options.proxy_command.is_empty() {
        return Err("mosh can't use a proxy: its UDP traffic goes straight to the host".into());
    }
    let ssh = if mosh_word(ssh_program) {
        ssh_program
    } else {
        "ssh"
    };
    let mut words = vec![ssh.to_string()];
    if let Some(p) = t.port {
        words.extend(["-p".to_string(), p.to_string()]);
    }
    if let Some(i) = &t.identity_file {
        if !mosh_word(i) || i.starts_with('-') {
            return Err(
                "mosh: the key file path can only use letters, digits and / . - _ ~ (no spaces or quotes)".into(),
            );
        }
        words.extend(["-i".to_string(), i.clone()]);
    }
    let mut env = Vec::new();
    if let Some(dir) = mosh.parent().filter(|d| !d.as_os_str().is_empty()) {
        let sep = if cfg!(windows) { ";" } else { ":" };
        let path = match path_var.filter(|p| !p.is_empty()) {
            Some(p) => format!("{}{sep}{p}", dir.display()),
            None => dir.display().to_string(),
        };
        env.push(("PATH".to_string(), path));
    }
    let utf8 = |v: &Option<&str>| {
        v.is_some_and(|v| {
            let v = v.to_ascii_lowercase();
            v.contains("utf-8") || v.contains("utf8")
        })
    };
    // POSIX precedence: LC_ALL, then LC_CTYPE, then LANG.
    let effective = locale
        .iter()
        .find(|(_, v)| v.is_some_and(|v| !v.is_empty()))
        .map(|(_, v)| *v);
    if !effective.is_some_and(|v| utf8(&v)) {
        let lang = if cfg!(target_os = "macos") {
            "en_US.UTF-8"
        } else {
            "C.UTF-8"
        };
        env.push(("LC_ALL".to_string(), lang.to_string()));
    }
    Ok(Command {
        program: Some(mosh.to_string_lossy().into_owned()),
        args: vec![
            format!("--ssh={}", words.join(" ")),
            "--".into(),
            t.destination(),
        ],
        env,
        ..Default::default()
    })
}

/// The mosh tab of a saved session on this machine: the command and the identity label, or why it can't run.
pub fn mosh_session(e: &Entry) -> Result<(Command, String), String> {
    let mosh =
        crate::platform::find_program("mosh").ok_or_else(|| mosh_install_hint().to_string())?;
    let path = std::env::var("PATH").ok();
    let vars = ["LC_ALL", "LC_CTYPE", "LANG"].map(|k| (k, std::env::var(k).ok()));
    let locale: Vec<(&str, Option<&str>)> = vars.iter().map(|(k, v)| (*k, v.as_deref())).collect();
    let cmd = mosh_command(
        e,
        &mosh,
        &crate::platform::ssh_program(),
        path.as_deref(),
        &locale,
    )?;
    let label = from_entry(e)?.label();
    Ok((cmd, label))
}

/// The mosh command line for the editor preview (display only).
pub fn display_mosh(cmd: &Command) -> String {
    let mut out = String::from("mosh");
    for a in &cmd.args {
        out.push(' ');
        if a.contains(' ') {
            out.push('\'');
            out.push_str(a);
            out.push('\'');
        } else {
            out.push_str(a);
        }
    }
    out
}

/// The equivalent OpenSSH command line, for the editor preview and "Copy as ssh command" (display only: we never
/// run it through a shell). Arguments with spaces or quotes are single-quoted.
pub fn display_command(t: &SshTarget) -> String {
    let cmd = t.command();
    let mut words: Vec<&str> = Vec::new();
    let mut args = cmd.args.iter().peekable();
    while let Some(a) = args.next() {
        // The private ControlMaster plumbing is MyXterm's business, not part of the user's command line.
        if a == "-o" && args.peek().is_some_and(|v| v.starts_with("Control")) {
            args.next();
            continue;
        }
        words.push(a);
    }
    let mut out = String::from("ssh");
    for a in words {
        out.push(' ');
        if a.is_empty()
            || a.chars()
                .any(|c| c.is_whitespace() || "'\"$`\\;&|<>()*?!#~".contains(c))
        {
            out.push('\'');
            out.push_str(&a.replace('\'', r"'\''"));
            out.push('\'');
        } else {
            out.push_str(a);
        }
    }
    out
}

/// The local login name, OpenSSH's default user (`USER`, `USERNAME` on Windows, then `LOGNAME`).
pub fn local_user() -> Option<String> {
    ["USER", "USERNAME", "LOGNAME"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|u| u.trim().to_string())
        .find(|u| valid_user(u))
}

/// Options of a saved session the built-in engine can't honour yet (refused, never silently dropped).
pub fn builtin_unsupported(o: &SshOptions) -> Option<String> {
    let mut v = Vec::new();
    if o.agent_forwarding {
        v.push("agent forwarding");
    }
    if o.remote_command.is_some() {
        v.push("a remote command");
    }
    (!v.is_empty()).then(|| {
        format!(
            "the built-in SSH engine doesn't support {} yet: turn {} off or untick \"Built-in SSH engine\"",
            v.join(", "),
            if v.len() == 1 { "it" } else { "them" }
        )
    })
}

/// `~/` → the home directory, for key paths typed in the editor.
fn expand_home(p: &str) -> std::path::PathBuf {
    match p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        Some(rest) => crate::platform::home_dir()
            .map(|h| h.join(rest))
            .unwrap_or_else(|| p.into()),
        None => p.into(),
    }
}

impl SshTarget {
    /// The built-in engine's proxy (SSH-010). The password is fetched from the vault only while connecting, on a
    /// blocking thread, under the credential's host scope for the proxy host.
    fn builtin_proxy(&self) -> Result<Option<myxterm_ssh::Proxy>, String> {
        let o = &self.options;
        o.validate_proxy()?;
        if !o.proxy_command.is_empty() {
            return Ok(Some(myxterm_ssh::Proxy::Command(o.proxy_command.clone())));
        }
        let Some(p) = &o.proxy else { return Ok(None) };
        if p.credential.is_none() && p.username.is_some() {
            return Err(
                "the proxy user name needs a password: choose a credential for the proxy, or clear the user name".into(),
            );
        }
        // A proxy credential's sign-in is attached by `ssh_tab::prepare` through the connection's broker, which
        // enforces the vault's gates (SSH_PROXIES_R1 B6). Without it the proxy gets no credentials (it then refuses
        // the connection; nothing is ever sent elsewhere).
        let auth = None;
        Ok(Some(myxterm_ssh::Proxy::Server(myxterm_ssh::ProxyServer {
            kind: match p.kind {
                ProxyKind::Socks5 => myxterm_ssh::ProxyKind::Socks5,
                ProxyKind::Http => myxterm_ssh::ProxyKind::Http,
            },
            host: p.host.clone(),
            port: p.port,
            auth,
        })))
    }

    pub fn is_builtin(&self) -> bool {
        self.options.engine == myxterm_sessions::Engine::Builtin
    }

    /// The built-in engine's view of this target: explicit hops, keys and known_hosts; no `~/.ssh/config`.
    /// `default_user` stands in for a missing user name (the local login name, like OpenSSH).
    pub fn builtin(&self, default_user: Option<&str>) -> Result<myxterm_sshterm::Target, String> {
        if let Some(m) = builtin_unsupported(&self.options) {
            return Err(m);
        }
        let need_user = || {
            default_user
                .map(str::to_string)
                .ok_or("no user name: set Username in the session")
        };
        let user = match &self.user {
            Some(u) => u.clone(),
            None => need_user()?,
        };
        let defaults = myxterm_ssh::default_identity_files();
        let mut hop = myxterm_sshterm::Hop::new(self.host.clone(), self.port.unwrap_or(22), user);
        if let Some(i) = &self.identity_file {
            hop.identity_files.push(expand_home(i));
        }
        hop.default_identity_files = defaults.clone();
        // Portable mode: MyXterm's own data/ssh/known_hosts only, never the host computer's (APP-101, ADR-0010).
        let known = match myxterm_paths::known_hosts_override() {
            Some(own) => {
                if let Some(dir) = own.parent()
                    && myxterm_paths::ensure_writable().is_ok()
                {
                    // "Trust and save" appends to the file, whose folder must exist.
                    let _ = std::fs::create_dir_all(dir);
                }
                own
            }
            None => myxterm_ssh::default_known_hosts()
                .ok_or("no home directory, so there is no known_hosts file to verify host keys")?,
        };
        let mut t = myxterm_sshterm::Target::new(hop, vec![known]);
        if let Some(j) = &self.jump {
            for spec in j.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let (u, h, p) = parse_destination(spec).map_err(|m| format!("jump host: {m}"))?;
                let u = match u {
                    Some(u) => u,
                    None => need_user()?,
                };
                let mut jh = myxterm_sshterm::Hop::new(h, p.unwrap_or(22), u);
                jh.default_identity_files = defaults.clone();
                t.jumps.push(jh);
            }
        }
        t.proxy = self.builtin_proxy()?;
        let secs = |v: Option<u32>| v.map(|s| std::time::Duration::from_secs(u64::from(s)));
        t.x11 = match self.options.x11_mode() {
            X11Forward::Off => None,
            X11Forward::Untrusted => Some(myxterm_ssh::X11Mode::Untrusted),
            X11Forward::Trusted => Some(myxterm_ssh::X11Mode::Trusted),
        };
        t.keepalive = secs(self.options.keepalive_secs);
        t.timeout = secs(self.options.connect_timeout_secs);
        Ok(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tab menu Disconnect (TAB_MENU_R2 M1): panes to one destination share one master key; a different user or
    /// port is another master; the exit command is structured and names the same socket.
    #[test]
    fn control_master_key_and_exit_command() {
        let a = parse("ops@db1:2222").unwrap();
        let b = parse("ops@db1:2222").unwrap();
        let c = parse("root@db1:2222").unwrap();
        if a.is_builtin() || control_dir().is_none() {
            assert_eq!(a.control_key(), None);
            assert_eq!(a.control_exit_args(), None);
            return;
        }
        assert_eq!(a.control_key(), b.control_key());
        assert_ne!(a.control_key(), c.control_key());
        let args = a.control_exit_args().unwrap();
        assert!(args.iter().any(|x| x.starts_with("ControlPath=")));
        let n = args.len();
        assert_eq!(&args[n - 4..n - 1], ["-O", "exit", "--"]);
        assert!(args[n - 1].ends_with("db1"));
    }

    /// F-SEC-5: a planted symlink is refused without changing the mode of what it points to; a new directory is 0700;
    /// our own loose directory is tightened.
    #[cfg(unix)]
    #[test]
    fn control_dir_never_chmods_through_a_planted_link() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = std::env::temp_dir().join(format!("myxterm-fsec5-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        struct Clean(std::path::PathBuf);
        impl Drop for Clean {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let t = Clean(root);
        let t = &t.0;
        let uid = std::fs::metadata(t).unwrap().uid();
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().mode() & 0o777;

        let victim = t.join("shared-project");
        std::fs::create_dir(&victim).unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let planted = t.join("myxterm-cm-planted");
        std::os::unix::fs::symlink(&victim, &planted).unwrap();
        assert!(!private_dir(&planted, uid));
        assert_eq!(mode(&victim), 0o755, "the link's target keeps its mode");

        let file = t.join("myxterm-cm-file");
        std::fs::write(&file, b"").unwrap();
        assert!(!private_dir(&file, uid));
        assert!(!private_dir(&t.join("other-user"), uid + 1));

        let fresh = t.join("a").join("cm");
        assert!(private_dir(&fresh, uid));
        assert_eq!(mode(&fresh), 0o700);

        let loose = t.join("loose");
        std::fs::create_dir(&loose).unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(private_dir(&loose, uid));
        assert_eq!(mode(&loose), 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn control_dir_falls_back_until_the_socket_path_fits() {
        use std::path::PathBuf;
        let long_home = PathBuf::from(format!(
            "/Users/{}/Library/Caches/MyXterm/cm",
            "x".repeat(40)
        ));
        let mac_tmp =
            PathBuf::from("/var/folders/dj/ybsxrlz11897s1pd_61xtfpc0000gn/T/myxterm-cm-501");
        let tmp = PathBuf::from("/tmp/myxterm-cm-501");
        assert_eq!(
            pick_control_dir([long_home.clone(), mac_tmp.clone(), tmp.clone()]),
            Some(tmp),
            "a long home and the macOS $TMPDIR both overflow; /tmp is used"
        );
        let short = PathBuf::from("/Users/ana/Library/Caches/MyXterm/cm");
        assert_eq!(
            pick_control_dir([short.clone(), mac_tmp.clone()]),
            Some(short)
        );
        assert_eq!(
            pick_control_dir([long_home, mac_tmp]),
            None,
            "no candidate fits: multiplexing off"
        );
    }

    #[cfg(unix)]
    #[test]
    fn control_dir_reserves_openssh_temporary_suffix() {
        use std::path::PathBuf;
        // A 50-byte directory passes the old final-name check, but ssh's temporary socket is 108 bytes.
        let long = PathBuf::from(format!("/{}", "x".repeat(49)));
        let fallback = PathBuf::from("/tmp/myxterm-cm-1000");
        assert_eq!(
            pick_control_dir([long.clone(), fallback.clone()]),
            Some(fallback),
            "reserve the dot and 16 random characters OpenSSH appends before binding"
        );
        assert_eq!(
            pick_control_dir([long]),
            None,
            "no safe candidate: sharing off"
        );
    }

    #[cfg(unix)]
    #[test]
    fn control_dir_checks_temporary_socket_byte_boundaries() {
        use std::path::PathBuf;
        // 45 directory bytes + slash + 40-byte name + dot + 16 random bytes = 103; NUL needs byte 104.
        let fits = PathBuf::from(format!("/{}", "x".repeat(44)));
        let full = PathBuf::from(format!("/{}", "x".repeat(45)));
        assert_eq!(pick_control_dir([fits.clone()]), Some(fits));
        assert_eq!(pick_control_dir([full]), None);

        let utf8_fits = PathBuf::from(format!("/{}", "界".repeat(14)));
        let utf8_full = PathBuf::from(format!("/{}", "界".repeat(15)));
        assert_eq!(pick_control_dir([utf8_fits.clone()]), Some(utf8_fits));
        assert_eq!(
            pick_control_dir([utf8_full]),
            None,
            "count bytes, not characters"
        );
    }

    #[cfg(unix)]
    #[test]
    fn control_socket_temporary_name_binds_in_selected_directory() {
        use std::os::unix::{fs::DirBuilderExt, net::UnixListener};
        use std::path::PathBuf;
        let root = PathBuf::from(format!("/tmp/myxterm-cm-test-{}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        struct Clean(PathBuf);
        impl Drop for Clean {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let root = Clean(root);
        let long = root.0.join("x".repeat(49 - root.0.as_os_str().len()));
        std::fs::create_dir(&long).unwrap();
        let dir = pick_control_dir([long, root.0.clone()]).unwrap();
        // Same lengths as OpenSSH's <40-byte hash>.<16 random characters>, with synthetic contents only.
        let path = dir.join(format!("{}.0123456789ABCDEF", "0".repeat(40)));
        let listener =
            UnixListener::bind(&path).expect("the selected temporary socket path must fit");
        drop(listener);
    }

    #[test]
    fn builtin_target_maps_hops_keys_and_options() {
        let mut t =
            parse("ssh -p 2222 -J ops@bastion:2200,gw -i ~/keys/id_lab root@db.lab").expect("ok");
        t.options.keepalive_secs = Some(20);
        t.options.connect_timeout_secs = Some(5);
        let b = t.builtin(Some("me")).expect("builtin");
        assert_eq!(b.hop.label(), "root@db.lab:2222");
        assert_eq!(b.jumps.len(), 2);
        assert_eq!(b.jumps[0].label(), "ops@bastion:2200");
        assert_eq!(
            b.jumps[1].label(),
            "me@gw",
            "a jump without a user gets the local user"
        );
        let first = &b.hop.identity_files[0];
        assert!(
            first.ends_with("keys/id_lab") && !first.starts_with("~"),
            "{first:?}"
        );
        assert_eq!(b.keepalive, Some(std::time::Duration::from_secs(20)));
        assert_eq!(b.timeout, Some(std::time::Duration::from_secs(5)));
        assert!(b.known_hosts[0].ends_with("known_hosts"));

        let mut no_user = parse("db.lab").expect("ok");
        assert_eq!(no_user.builtin(Some("me")).unwrap().hop.user, "me");
        assert!(no_user.builtin(None).is_err());
        no_user.options.agent_forwarding = true;
        no_user.options.remote_command = Some("sudo -i".into());
        let e = no_user.builtin(Some("me")).unwrap_err();
        assert!(e.contains("agent forwarding, a remote command"), "{e}");
        // X11 is supported by the built-in engine now (SSH-018).
        let mut x = parse("db.lab").expect("ok");
        x.options.x11 = true;
        assert_eq!(
            x.builtin(Some("me")).unwrap().x11,
            Some(myxterm_ssh::X11Mode::Untrusted)
        );
        x.options.x11_trusted = true;
        assert_eq!(
            x.builtin(Some("me")).unwrap().x11,
            Some(myxterm_ssh::X11Mode::Trusted)
        );
    }

    #[test]
    fn simple_forms() {
        let t = parse("admin@10.0.0.1").expect("ok");
        assert_eq!(
            (t.user.as_deref(), t.host.as_str(), t.port),
            (Some("admin"), "10.0.0.1", None)
        );
        assert_eq!(parse("fw-edge-01").expect("ok").host, "fw-edge-01");
        assert_eq!(
            parse("root@server.example:2222").expect("ok").port,
            Some(2222)
        );
        assert_eq!(
            parse("ssh://admin@server.example:2222/")
                .expect("ok")
                .label(),
            "admin@server.example:2222"
        );
        assert_eq!(
            parse("admin@[2001:db8::1]:22").expect("ok").host,
            "2001:db8::1"
        );
        assert_eq!(parse("2001:db8::1").expect("ok").host, "2001:db8::1");
    }

    #[test]
    fn ssh_command_lines() {
        let t = parse("ssh -p 2222 root@server.example").expect("ok");
        assert_eq!((t.user.as_deref(), t.port), (Some("root"), Some(2222)));
        let t = parse("ssh -l admin -J jump@bastion:2206 target").expect("ok");
        assert_eq!(
            (t.user.as_deref(), t.jump.as_deref(), t.host.as_str()),
            (Some("admin"), Some("jump@bastion:2206"), "target")
        );
    }

    #[test]
    fn dangerous_or_unsupported_input_is_refused() {
        assert!(parse("ssh -o ProxyCommand=evil host").is_err());
        assert!(parse("ssh host rm -rf /").is_err());
        assert!(parse("-oProxyCommand=x").is_err());
        assert!(parse("user@-host").is_err());
        assert!(parse("us er@host").is_err());
        assert!(parse("host;reboot").is_err());
        assert!(parse("").is_err());
    }

    #[test]
    fn saved_session_options_become_structured_args() {
        let mut e = myxterm_sessions::entry("db", "db.example", Some("ops"), Some(2222));
        e.jump = Some("j1@bastion.example, j2@inner.example:2206".into());
        e.ssh.compression = true;
        e.ssh.keepalive_secs = Some(30);
        e.ssh.remote_command = Some("sudo -i".into());
        let t = from_entry(&e).expect("valid");
        assert_eq!(
            t.jump.as_deref(),
            Some("j1@bastion.example,j2@inner.example:2206")
        );
        let c = t.command();
        let n = c.args.len();
        assert_eq!(&c.args[n - 2..], ["--", "ops@db.example"]);
        for kv in [
            "Compression=yes",
            "ServerAliveInterval=30",
            "RemoteCommand=sudo -i",
            "RequestTTY=yes",
        ] {
            assert!(
                c.args.windows(2).any(|w| w[0] == "-o" && w[1] == kv),
                "{kv}"
            );
        }
        let shown = display_command(&t);
        assert!(shown.starts_with("ssh "), "{shown}");
        assert!(shown.contains("'RemoteCommand=sudo -i'"), "{shown}");
        assert!(!shown.contains("Control"), "{shown}");
        // The Files panel never inherits a remote command.
        assert!(
            !t.files_remote()
                .map(|r| r.options.join(" "))
                .unwrap_or_default()
                .contains("RemoteCommand")
        );
    }

    fn proxy(kind: myxterm_sessions::ProxyKind) -> myxterm_sessions::Proxy {
        myxterm_sessions::Proxy {
            kind,
            host: "proxy.corp".into(),
            port: 1080,
            username: None,
            credential: None,
        }
    }

    #[test]
    fn system_engine_proxy_is_one_proxycommand_of_safe_words() {
        use myxterm_sessions::{Engine, ProxyKind};
        let mut e = myxterm_sessions::entry("db", "db.example", Some("ops"), None);
        e.ssh.engine = Engine::System;
        e.ssh.proxy = Some(proxy(ProxyKind::Socks5));
        let t = from_entry(&e).expect("valid");
        let v = t.proxy_option().unwrap().unwrap();
        let exe = quote_program(&std::env::current_exe().unwrap()).unwrap();
        assert_eq!(
            v,
            format!("{exe} --proxy-connect socks5 proxy.corp 1080 %h %p")
        );
        let c = t.command();
        assert!(
            c.args
                .windows(2)
                .any(|w| w[0] == "-o" && w[1] == format!("ProxyCommand={v}")),
            "{:?}",
            c.args
        );
        // The Files panel takes the same route (never a direct connection behind the proxy's back).
        if let Some(r) = t.files_remote() {
            assert!(
                r.options.iter().any(|o| o.starts_with("ProxyCommand=")),
                "{:?}",
                r.options
            );
        }
        let mut h = e.clone();
        h.ssh.proxy = Some(proxy(ProxyKind::Http));
        assert!(
            from_entry(&h)
                .unwrap()
                .proxy_option()
                .unwrap()
                .unwrap()
                .contains(" --proxy-connect http ")
        );

        // Proxy sign-in is the built-in engine's: refused here with a reason, never silently dropped.
        e.ssh.proxy.as_mut().unwrap().username = Some("ana".into());
        let err = from_entry(&e).unwrap_err();
        assert!(err.contains("built-in SSH engine"), "{err}");
        // Hostile proxy hosts never reach the command line.
        for bad in ["$(touch x)", "a;b", "a b", "-oX", "h%h", "`id`"] {
            e.ssh.proxy = Some(myxterm_sessions::Proxy {
                host: bad.into(),
                ..proxy(ProxyKind::Socks5)
            });
            assert!(from_entry(&e).is_err(), "{bad}");
        }
        // Mosh's UDP would bypass the proxy.
        e.ssh.proxy = Some(proxy(ProxyKind::Socks5));
        assert!(mosh_command(&e, std::path::Path::new("/usr/bin/mosh"), "ssh", None, &[]).is_err());
    }

    #[test]
    fn editor_argv_line_round_trips() {
        let argv: Vec<String> = [
            "aws",
            "ssm",
            "start-session",
            "--target",
            "%h",
            "two words",
            "it's",
            "say \"hi\"",
            "",
            r"C:\Program Files\x.exe",
            "$(id);`x`",
        ]
        .map(String::from)
        .to_vec();
        let line = join_args(&argv);
        assert_eq!(split_args(&line).unwrap(), argv, "{line}");
        assert_eq!(
            split_args(r#"  nc  "a b"'c'  %h "#).unwrap(),
            ["nc", "a bc", "%h"].map(String::from).to_vec()
        );
        assert!(split_args("nc 'open").is_err());
        assert!(split_args("   ").unwrap().is_empty());
    }

    /// REG-033 / R1 B5 on the system engine: user text reaches OpenSSH's `$SHELL -c` only as hex. The words after
    /// the quoted executable are `--proxy-exec`, `[0-9a-f]+`, `%h`, `%p`; the helper's decoding gives back every
    /// hostile argument literally, with `%r` filled in from the session (backslash kept). The run under sh, bash,
    /// zsh, dash, ksh, csh and tcsh is crates/ssh/tests/proxy.rs `proxy_exec_argv_survives_every_shell`.
    #[test]
    fn hostile_proxy_command_arguments_reach_the_program_literally() {
        use myxterm_sessions::Engine;
        let hostile = [
            "two words",
            "; touch x",
            "$(touch x)",
            "`touch x`",
            "' ; touch x; '",
            "a!b x!#:1y !!",
            r"C:\path \back",
            "%h:%p %r 100%%",
        ];
        let mut e = myxterm_sessions::entry("db", "db.example", Some(r"CORP\ops"), None);
        e.ssh.engine = Engine::System;
        e.ssh.proxy_command = std::iter::once("/usr/bin/prog")
            .chain(hostile)
            .map(String::from)
            .collect();
        // Windows: a proxy command with the system engine is refused before anything runs (the built-in engine
        // takes it there); the argv checks below are the Unix path.
        if cfg!(windows) {
            let why = from_entry(&e).expect_err("refused on Windows");
            assert!(why.contains("isn't supported on Windows yet"), "{why}");
            return;
        }
        let t = from_entry(&e).expect("valid");
        let v = t.proxy_option().unwrap().unwrap();
        let exe = quote_program(&std::env::current_exe().unwrap()).unwrap();
        let rest = v
            .strip_prefix(&format!("{exe} "))
            .expect("starts with the helper");
        let words: Vec<&str> = rest.split(' ').collect();
        assert_eq!(words.len(), 4, "{rest}");
        assert_eq!((words[0], words[2], words[3]), ("--proxy-exec", "%h", "%p"));
        assert!(words[1].chars().all(|c| c.is_ascii_hexdigit()), "{rest}");
        let argv =
            myxterm_ssh::proxy::exec_argv(&[words[1].into(), "db.example".into(), "22".into()])
                .unwrap();
        let mut want = vec!["/usr/bin/prog".to_string()];
        want.extend(hostile[..7].iter().map(|s| s.to_string()));
        want.push(r"db.example:22 CORP\ops 100%".into());
        assert_eq!(argv, want);
        // Backslashes and Windows no longer need the built-in engine.
        assert!(!v.contains('\\'));
    }

    /// Runs `ssh -G` (no connection) with the arguments MyXterm builds and returns the effective config, or `None`
    /// where no ssh client is installed.
    fn ssh_g(args: &[String]) -> Option<String> {
        let ssh = [
            "/usr/bin/ssh",
            "/opt/homebrew/bin/ssh",
            "/usr/local/bin/ssh",
        ]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists())?;
        let out = std::process::Command::new(ssh)
            .args(["-G", "-F", "/dev/null"])
            .args(args)
            .output()
            .ok()?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Some(String::from_utf8_lossy(&out.stdout).to_string())
    }

    /// R1 B1: OpenSSH drops a ProxyCommand once a jump host is set. The system engine refuses proxy + jump hosts, and
    /// a target built around that check still never emits `-J` next to a proxy (it fails closed). Checked on
    /// `ssh -G` output, not on the argv.
    #[test]
    fn system_engine_never_lets_a_jump_host_replace_the_proxy() {
        use myxterm_sessions::{Engine, ProxyKind};
        let mut e = myxterm_sessions::entry("db", "db.example", Some("ops"), None);
        e.ssh.engine = Engine::System;
        e.ssh.proxy = Some(proxy(ProxyKind::Socks5));
        let t = from_entry(&e).expect("valid");
        if let Some(g) = ssh_g(&t.command().args) {
            let pc = g
                .lines()
                .find(|l| l.starts_with("proxycommand "))
                .unwrap_or_default();
            assert!(pc.contains("--proxy-connect socks5 proxy.corp 1080"), "{g}");
            assert!(!g.lines().any(|l| l.starts_with("proxyjump ")), "{g}");
        }
        e.jump = Some("ops@bastion.example".into());
        let err = from_entry(&e).unwrap_err();
        assert!(err.contains("jump hosts"), "{err}");
        e.ssh.proxy = None;
        e.ssh.proxy_command = vec!["nc".into(), "%h".into(), "%p".into()];
        assert!(from_entry(&e).is_err());
        // Backstop: a target that skipped from_entry.
        let mut raw = from_entry(&myxterm_sessions::entry(
            "db",
            "db.example",
            Some("ops"),
            None,
        ))
        .unwrap();
        raw.jump = Some("bastion.example".into());
        raw.options.proxy = Some(proxy(ProxyKind::Http));
        raw.options.engine = Engine::System;
        let args = raw.command().args;
        assert!(!args.iter().any(|a| a == "-J"), "{args:?}");
        assert!(
            args.iter()
                .any(|a| a == &format!("ProxyCommand={FAIL_CLOSED}")),
            "{args:?}"
        );
        if let Some(g) = ssh_g(&args) {
            assert!(
                g.lines()
                    .any(|l| l == format!("proxycommand {FAIL_CLOSED}")),
                "{g}"
            );
            assert!(!g.lines().any(|l| l.starts_with("proxyjump ")), "{g}");
        }
        // The built-in engine carries proxy + jump itself.
        let mut b = myxterm_sessions::entry("db", "db.example", Some("ops"), None);
        b.ssh.engine = Engine::Builtin;
        b.jump = Some("ops@bastion.example".into());
        b.ssh.proxy = Some(proxy(ProxyKind::Socks5));
        assert!(
            from_entry(&b)
                .unwrap()
                .builtin(Some("me"))
                .unwrap()
                .proxy
                .is_some()
        );
    }

    /// R1 B3: `%C` doesn't cover the ProxyCommand, so a proxied session gets its own control socket and never
    /// attaches to a direct session's master to the same user@host:port (terminal and Files alike).
    #[cfg(unix)]
    #[test]
    fn proxied_and_direct_sessions_never_share_a_control_master() {
        use myxterm_sessions::{Engine, ProxyKind};
        if control_dir().is_none() {
            return;
        }
        let path = |t: &SshTarget| {
            t.command()
                .args
                .iter()
                .find_map(|a| a.strip_prefix("ControlPath=").map(str::to_string))
                .expect("control path")
        };
        let mut e = myxterm_sessions::entry("db", "db.example", Some("ops"), None);
        e.ssh.engine = Engine::System;
        let direct = path(&from_entry(&e).unwrap());
        assert!(direct.ends_with("/%C"), "{direct}");
        e.ssh.proxy = Some(proxy(ProxyKind::Socks5));
        let socks = from_entry(&e).unwrap();
        let s = path(&socks);
        e.ssh.proxy = Some(proxy(ProxyKind::Http));
        let h = path(&from_entry(&e).unwrap());
        e.ssh.proxy = None;
        e.ssh.proxy_command = vec!["nc".into(), "%h".into(), "%p".into()];
        let c = path(&from_entry(&e).unwrap());
        let all = [&direct, &s, &h, &c];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a, b);
            }
        }
        let name = s.rsplit('/').next().unwrap();
        assert!(
            name.starts_with('p') && name.len() == 40 && !name.contains('%'),
            "{s}"
        );
        // Files uses the same socket as its terminal.
        let files = socks.files_remote().unwrap();
        assert!(
            files
                .options
                .iter()
                .any(|o| o == &format!("ControlPath={s}")),
            "{:?}",
            files.options
        );
        // The socket name is as long as a `%C` one, so it fits wherever those do.
        assert_eq!(s.len(), direct.replace("%C", &"0".repeat(40)).len(), "{s}");
    }

    /// R1 S4: the helper word is an absolute path that exists and has no shell-special characters.
    #[cfg(unix)]
    #[test]
    fn the_helper_path_must_be_absolute_existing_and_plain() {
        let exe = std::env::current_exe().unwrap();
        assert_eq!(quote_program(&exe).unwrap(), format!("'{}'", exe.display()));
        assert!(quote_program(std::path::Path::new("myxterm")).is_err());
        assert!(quote_program(std::path::Path::new("/nonexistent/myxterm (deleted)")).is_err());
        let dir = std::env::temp_dir().join(format!("myxterm-s4-{}!x", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("myxterm");
        std::fs::write(&f, b"").unwrap();
        assert!(quote_program(&f).is_err(), "`!` in the path");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_engine_maps_the_proxy() {
        use myxterm_sessions::{Engine, ProxyKind};
        let mut e = myxterm_sessions::entry("db", "db.example", Some("ops"), None);
        e.ssh.engine = Engine::Builtin;
        e.ssh.proxy = Some(proxy(ProxyKind::Http));
        let b = from_entry(&e).unwrap().builtin(Some("me")).unwrap();
        match &b.proxy {
            Some(myxterm_ssh::Proxy::Server(p)) => {
                assert_eq!(
                    (p.kind, p.host.as_str(), p.port),
                    (myxterm_ssh::ProxyKind::Http, "proxy.corp", 1080)
                );
                assert!(p.auth.is_none());
            }
            o => panic!("{o:?}"),
        }
        // With a credential the password is fetched while connecting; here only the user name is set.
        e.ssh.proxy.as_mut().unwrap().credential = Some("c-1".into());
        e.ssh.proxy.as_mut().unwrap().username = Some("ana".into());
        let b = from_entry(&e).unwrap().builtin(Some("me")).unwrap();
        match &b.proxy {
            // The sign-in is attached by ssh_tab::prepare through the broker (vault gates), never here.
            Some(myxterm_ssh::Proxy::Server(p)) => assert!(p.auth.is_none()),
            o => panic!("{o:?}"),
        }
        e.ssh.proxy.as_mut().unwrap().credential = None;
        assert!(from_entry(&e).is_err(), "a user name without a password");
        e.ssh.proxy = None;
        e.ssh.proxy_command = ["aws", "ssm", "start-session", "--target", "%h"]
            .map(String::from)
            .to_vec();
        let b = from_entry(&e).unwrap().builtin(Some("me")).unwrap();
        assert_eq!(
            b.proxy,
            Some(myxterm_ssh::Proxy::Command(e.ssh.proxy_command.clone()))
        );
        // Backslashes are fine for the built-in engine (no shell at all).
        e.ssh.proxy_command = [r"C:\Tools\plink.exe", "-nc", "%h:%p"]
            .map(String::from)
            .to_vec();
        assert!(from_entry(&e).unwrap().builtin(Some("me")).is_ok());
    }

    #[test]
    fn invalid_saved_sessions_are_refused_with_a_reason() {
        let base = myxterm_sessions::entry("x", "host.example", None, None);
        let bad = |f: &dyn Fn(&mut Entry)| {
            let mut e = base.clone();
            f(&mut e);
            from_entry(&e).is_err()
        };
        assert!(bad(&|e| e.host = String::new()));
        assert!(bad(&|e| e.host = "-oProxyCommand=x".into()));
        assert!(bad(&|e| e.jump = Some("ok@host,-bad".into())));
        assert!(bad(&|e| e.ssh.remote_command = Some("a\nreboot".into())));
        assert!(bad(&|e| e.ssh.keepalive_secs = Some(0)));
        assert!(bad(&|e| e.port = Some(0)));
        assert!(from_entry(&base).is_ok());
    }

    #[test]
    fn mosh_builds_one_ssh_argument_from_validated_fields() {
        let mut e = myxterm_sessions::entry("roam", "dev.example", Some("me"), Some(2222));
        e.kind = myxterm_sessions::Kind::Mosh;
        let mosh = std::path::Path::new("/opt/homebrew/bin/mosh");
        let utf8 = [
            ("LC_ALL", None),
            ("LC_CTYPE", None),
            ("LANG", Some("en_GB.UTF-8")),
        ];
        let c = mosh_command(&e, mosh, "/usr/bin/ssh", Some("/usr/bin:/bin"), &utf8).expect("ok");
        assert_eq!(c.program.as_deref(), Some("/opt/homebrew/bin/mosh"));
        assert_eq!(
            c.args,
            ["--ssh=/usr/bin/ssh -p 2222", "--", "me@dev.example"]
        );
        let path = c
            .env
            .iter()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| v.as_str());
        let sep = if cfg!(windows) { ";" } else { ":" };
        assert_eq!(
            path,
            Some(format!("/opt/homebrew/bin{sep}/usr/bin:/bin").as_str())
        );
        assert!(
            !c.env.iter().any(|(k, _)| k == "LC_ALL"),
            "a UTF-8 locale is kept"
        );
        assert_eq!(
            display_mosh(&c),
            "mosh '--ssh=/usr/bin/ssh -p 2222' -- me@dev.example"
        );

        // No UTF-8 locale: one is set, since mosh refuses to start without it.
        let c = mosh_command(&e, mosh, "/usr/bin/ssh", None, &[("LANG", Some("C"))]).expect("ok");
        assert!(
            c.env
                .iter()
                .any(|(k, v)| k == "LC_ALL" && v.ends_with("UTF-8"))
        );

        // A key file joins the --ssh value only in a strict character set.
        e.identity_file = Some("~/.ssh/id_ed25519".into());
        let c = mosh_command(&e, mosh, "/usr/bin/ssh", None, &utf8).expect("ok");
        assert_eq!(c.args[0], "--ssh=/usr/bin/ssh -p 2222 -i ~/.ssh/id_ed25519");
        for bad in ["~/my keys/id", "~/k\"; touch x", "-oProxyCommand=x", "a'b"] {
            e.identity_file = Some(bad.into());
            assert!(
                mosh_command(&e, mosh, "/usr/bin/ssh", None, &utf8).is_err(),
                "{bad}"
            );
        }
        e.identity_file = None;
        // An ssh path mosh would split is replaced by plain `ssh`.
        let c = mosh_command(&e, mosh, "C:\\Program Files\\ssh.exe", None, &utf8).expect("ok");
        assert_eq!(c.args[0], "--ssh=ssh -p 2222");
        // Validation is the SSH one; jump hosts are refused.
        e.host = "-oProxyCommand=x".into();
        assert!(mosh_command(&e, mosh, "ssh", None, &utf8).is_err());
        e.host = "dev.example".into();
        e.jump = Some("bastion".into());
        assert!(mosh_command(&e, mosh, "ssh", None, &utf8).is_err());
    }

    #[test]
    fn only_the_first_line_is_used() {
        let t = parse("admin@host\nreboot\n").expect("ok");
        assert_eq!(t.host, "host");
    }

    #[test]
    fn command_uses_structured_args_and_double_dash() {
        let c = parse("ssh -p 2201 tester@127.0.0.1").expect("ok").command();
        assert_eq!(c.program, Some(crate::platform::ssh_program()));
        let n = c.args.len();
        assert_eq!(&c.args[n - 2..], ["--", "tester@127.0.0.1"]);
        assert!(c.args.windows(2).any(|w| w == ["-p", "2201"]));
        assert!(!c.args.iter().any(|a| a.contains("ProxyCommand")));
        #[cfg(unix)]
        if let Some(dir) = control_dir() {
            assert!(
                c.args
                    .contains(&format!("ControlPath={}/%C", dir.display()))
            );
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&dir).expect("dir").permissions().mode() & 0o777,
                0o700
            );
        }
    }

    fn xquartz() -> myxterm_ssh::X11Status {
        myxterm_ssh::X11Status::Available {
            kind: myxterm_ssh::x11::ServerKind::XQuartz,
            display: myxterm_ssh::XDisplay::parse(
                "/private/tmp/com.apple.launchd.a/org.xquartz:0",
                myxterm_ssh::x11::Os::MacOs,
            )
            .unwrap(),
            on_demand: true,
            assumed: false,
        }
    }

    #[test]
    fn system_x11_decisions() {
        let none = myxterm_ssh::X11Status::Unavailable {
            reason: "no X server".into(),
            can_start_xquartz: false,
        };
        assert_eq!(
            SystemX11::decide(X11Forward::Off, &xquartz()),
            SystemX11::off()
        );
        let u = SystemX11::decide(X11Forward::Untrusted, &xquartz());
        assert_eq!(
            u.display.as_deref(),
            Some("/private/tmp/com.apple.launchd.a/org.xquartz:0")
        );
        assert!(
            u.notice
                .unwrap()
                .starts_with("X11 forwarding (untrusted) to XQuartz")
        );
        let n = SystemX11::decide(X11Forward::Trusted, &none);
        assert!(n.display.is_none());
        assert_eq!(
            n.notice.as_deref(),
            Some("X11 forwarding unavailable: no X server. Connecting without it.")
        );
        assert!(
            n.control_key().is_none(),
            "no X11 option, so the plain master"
        );
        assert!(!n.start_xquartz);
        let stopped = myxterm_ssh::X11Status::Unavailable {
            reason: "XQuartz is installed but DISPLAY isn't set".into(),
            can_start_xquartz: true,
        };
        let s = SystemX11::decide(X11Forward::Untrusted, &stopped);
        assert!(s.start_xquartz && s.display.is_none());
        assert_ne!(
            SystemX11::decide(X11Forward::Trusted, &xquartz()).control_key(),
            SystemX11::decide(X11Forward::Untrusted, &xquartz()).control_key()
        );
    }

    /// SSH-018 end to end, system OpenSSH engine: the exact argv and environment MyXterm builds, run against the CI
    /// fixture (real sshd with X11Forwarding + xauth, real Xvfb on :99; scripts/ci/x11-e2e-setup.sh). Ignored and
    /// skipped unless `MYXTERM_X11_E2E=1`.
    #[cfg(unix)]
    #[test]
    #[ignore = "needs the CI fixture (scripts/ci/x11-e2e-setup.sh)"]
    fn x11_e2e_system_openssh_argv_reaches_xvfb() {
        if std::env::var("MYXTERM_X11_E2E").as_deref() != Ok("1") {
            eprintln!(
                "SKIP: set MYXTERM_X11_E2E=1 with the fixture from scripts/ci/x11-e2e-setup.sh"
            );
            return;
        }
        let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} not set"));
        let line = format!(
            "ssh -p {} -i {} {}@127.0.0.1",
            var("MYXTERM_X11_E2E_PORT"),
            var("MYXTERM_X11_E2E_KEY"),
            var("MYXTERM_X11_E2E_USER")
        );
        for (mode, want_xtest) in [(X11Forward::Untrusted, false), (X11Forward::Trusted, true)] {
            let mut t = parse(&line).expect("target");
            t.options.set_x11_mode(mode);
            t.options.remote_command = Some(
                "echo \"R=$(xdpyinfo -queryExtensions 2>/dev/null | grep -c XTEST)/$(xdpyinfo 2>/dev/null | awk '/dimensions/{print $2}')/${DISPLAY%%:*}\""
                    .into(),
            );
            let x = t.system_x11();
            assert_eq!(x.display.as_deref(), Some(":99"), "{x:?}");
            let cmd = t.command();
            let mut child = std::process::Command::new(cmd.program.as_deref().unwrap_or("ssh"))
                .args(&cmd.args)
                .envs(cmd.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("ssh");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while child.try_wait().expect("wait").is_none() {
                if std::time::Instant::now() > deadline {
                    let _ = child.kill();
                    panic!("ssh didn't finish within 60 s ({mode:?})");
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            let out = child.wait_with_output().expect("output");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let got = stdout
                .lines()
                .find_map(|l| l.trim().strip_prefix("R="))
                .unwrap_or_else(|| {
                    panic!("{mode:?}: no result\nstdout: {stdout}\nstderr: {stderr}")
                })
                .to_string();
            let mut parts = got.split('/');
            let xtest: u32 = parts.next().unwrap().parse().expect("count");
            assert_eq!(
                parts.next(),
                Some("1234x567"),
                "{mode:?} reached the runner's Xvfb: {got}\n{stderr}"
            );
            assert_eq!(parts.next(), Some("localhost"), "{mode:?}: {got}");
            assert_eq!(
                xtest >= 1,
                want_xtest,
                "{mode:?}: XTEST visible = trusted: {got}\n{stderr}"
            );
        }
    }

    #[test]
    fn x11_argv_env_and_separate_masters() {
        let mut t = parse("ssh tester@127.0.0.1").expect("ok");
        let off = t.command();
        assert!(!off.args.iter().any(|a| a.starts_with("ForwardX11")));
        assert!(off.env.is_empty());
        for (mode, want) in [(X11Forward::Untrusted, "no"), (X11Forward::Trusted, "yes")] {
            t.options.set_x11_mode(mode);
            let x = t.system_x11();
            let c = t.command();
            match &x.display {
                Some(d) => {
                    assert!(c.args.windows(2).any(|w| w == ["-o", "ForwardX11=yes"]));
                    assert!(
                        c.args
                            .windows(2)
                            .any(|w| w[0] == "-o" && w[1] == format!("ForwardX11Trusted={want}"))
                    );
                    assert_eq!(c.env[0], ("DISPLAY".to_string(), d.clone()));
                    // XAUTHORITY: inherited, or named explicitly (the real home's ~/.Xauthority).
                    match std::env::var_os("XAUTHORITY").filter(|v| !v.is_empty()) {
                        Some(_) => assert_eq!(c.env.len(), 1),
                        None => assert!(
                            c.env[1..]
                                .iter()
                                .any(|(k, v)| k == "XAUTHORITY" && v.ends_with(".Xauthority")),
                            "{:?}",
                            c.env
                        ),
                    }
                    // Never in the copyable command line.
                    assert!(!display_command(&t).contains("DISPLAY"));
                    #[cfg(unix)]
                    if control_dir().is_some() {
                        let cp = |c: &Command| {
                            c.args
                                .iter()
                                .find(|a| a.starts_with("ControlPath="))
                                .cloned()
                        };
                        assert_ne!(cp(&c), cp(&off), "an X11 tab gets its own master");
                        // Files rides the tab's own master.
                        let files = t.files_remote().unwrap();
                        assert!(files.options.contains(&cp(&c).unwrap()));
                    }
                }
                None => {
                    // No X server on this machine (CI): no X11 option at all, and a notice instead.
                    assert!(!c.args.iter().any(|a| a.starts_with("ForwardX11")));
                    assert!(x.notice.unwrap().contains("unavailable"));
                }
            }
        }
    }

    #[test]
    fn terminal_here_reuses_the_connection_and_quotes_the_folder() {
        let mut t = parse("ssh -p 2201 tester@127.0.0.1").expect("ok");
        t.options.remote_command = Some("tmux attach".into());
        let base = t.command();
        let c = t.command_in_dir("/srv/it's here").expect("cmd");
        let n = c.args.len();
        assert_eq!(
            &c.args[n - 6..],
            [
                "-o",
                "RemoteCommand=none",
                "-t",
                "--",
                "tester@127.0.0.1",
                &myxterm_files::terminal_here_command("/srv/it's here").expect("cmd"),
            ]
        );
        assert!(
            !c.args[n - 1].contains("it's"),
            "the folder never appears in the command line"
        );
        assert!(c.args.windows(2).any(|w| w == ["-p", "2201"]));
        assert!(!c.args.iter().any(|a| a.starts_with("RemoteCommand=tmux")));
        assert!(t.command_in_dir("relative/dir").is_none());
        // Same ControlPath as the terminal: the new pane rides the existing master.
        assert_eq!(
            c.args.iter().find(|a| a.starts_with("ControlPath=")),
            base.args.iter().find(|a| a.starts_with("ControlPath="))
        );
        assert!(t.command_in_dir("/a\0b").is_none());
    }
}
