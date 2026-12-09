> 本文件是上游项目说明存档。下方官方安装命令、发布链接、签名与平台验证记录不代表本汉化分支；汉化版请以 [中文 README](README.md) 为准。

<div align="center">

# MyXterm

**A free, open-source SSH client and connection manager for macOS, Windows and Linux.**
Saved sessions, tabbed terminals, SFTP, tunnels, serial consoles, Telnet, RDP/VNC launchers and a network toolbox in
one keyboard-first app, built so you always know which host your keystrokes go to. An open-source MobaXterm
alternative that also runs natively on Mac and Linux.

[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![CI](https://github.com/adramelech/MyXterm/actions/workflows/ci.yml/badge.svg)](https://github.com/adramelech/MyXterm/actions/workflows/ci.yml)
[![Security](https://github.com/adramelech/MyXterm/actions/workflows/security.yml/badge.svg)](https://github.com/adramelech/MyXterm/actions/workflows/security.yml)
[![As seen on Open Source Alternatives](https://www.opensourcealternatives.to/badge-osa.svg)](https://www.opensourcealternatives.to/)
![Status: stable release v0.1.1](https://img.shields.io/badge/status-stable%20v0.1.1-green.svg)
![Rust 1.100](https://img.shields.io/badge/rust-1.100-dea584.svg)

![MyXterm connection manager: the Hosts page with saved SSH hosts tagged PROD, STG and LAB, dark theme](docs/screenshots/hosts-dark.png)

</div>

> **Status: [v0.1.1](https://github.com/adramelech/MyXterm/releases/tag/v0.1.1) is the latest stable release** (0.1.1 adds a terminal scrollbar to 0.1.0).
> MyXterm runs day to day on macOS (Apple Silicon); Intel Macs have their own package (`myxterm-macos-x86_64-<tag>.dmg`). Builds for Windows, macOS and Linux are on
> [GitHub Releases](https://github.com/adramelech/MyXterm/releases) and the
> [download page](https://myxterm.org/download), or build from source. **macOS builds are signed with Developer ID and
> notarized by Apple**, so they open without the "Open Anyway" step; on a Mac, `brew install --cask
> adramelech/tap/myxterm` installs it. Windows and Linux builds are not code-signed yet, so Windows SmartScreen may
> warn. Releases are tested by hand on macOS, Windows 11 and Ubuntu Linux, and the Linux packages are install-tested in
> CI on 10 distributions. Stable is not finished: the [known limitations](CHANGELOG.md#known-limitations) of 0.1.x
> include an Intel Mac package only started in CI (not tried by hand), no external security audit yet and partial X11 forwarding.
> The Hosts, palette and editor screenshots use synthetic demo data (RFC 5737 documentation addresses); the live
> sessions are the project's own lab machines.

**Homebrew (macOS):** `brew install --cask adramelech/tap/myxterm` installs the newest stable release
(`brew upgrade --cask myxterm` updates it). Testers of later release candidates can use
`brew install --cask adramelech/tap/myxterm@rc` instead. The casks are built from the `v*` releases on GitHub (never
from preview builds).

**Scoop (Windows):**

```powershell
scoop bucket add myxterm https://github.com/adramelech/scoop-bucket
scoop install myxterm/myxterm
```

This is the portable `.zip`, unpacked and updated by Scoop (`scoop update myxterm`). It is not code-signed yet; Scoop
checks the download against the release's SHA-256. Your data is in `~\scoop\persist\myxterm\data` and survives
updates; `scoop uninstall --purge myxterm` removes it together with the program. `myxterm/myxterm-rc` follows the
newest release, release candidates included, for testers. The bucket is
[adramelech/scoop-bucket](https://github.com/adramelech/scoop-bucket).

## Why MyXterm

Network, security and systems engineers spend all day in terminals, often on production devices. The tools they use
are often Windows-only or paid. Some are slow or cluttered. Others are unsafe in small ways that cause outages: a file
browser showing a different host from the terminal, the same MFA prompt twice, a frozen tab, chaos at 100 tabs.
MyXterm's goals are:

- **Safe by design.** Every remote pane has an identity strip that can't be hidden: host, hops, environment. Production
  is marked by more than colour. Selecting a PROD host says "Connect to PROD" out loud. Host-key changes are a hard stop,
  never "accept once".
- **Fast.** A GPU-rendered terminal with a performance budget enforced by benchmarks
  ([budget](docs/performance/PERFORMANCE_BUDGET.md)). When idle it uses 0 % CPU: no polling and no idle animations.
- **Everywhere.** One product on macOS, Windows and Linux, with platform conventions respected (⌘ on macOS,
  Ctrl+Shift elsewhere).
- **Yours.** Local-first. No accounts, no telemetry, no cloud, works offline. Secrets live only in the OS keychain.

## Free forever

MyXterm is and will remain **free and open source** under the [Apache License 2.0](LICENSE). There are no paid
editions, premium features, license keys, subscriptions, ads, mandatory accounts or telemetry. Companies get every
feature, enterprise ones included.

## Screenshots

| | |
|---|---|
| ![SSH session with the Files panel: a split terminal on a Linux host beside the SFTP browser at /etc](website/assets/remote/ssh-files.png) | ![Remote Desktop to Windows 11 in a MyXterm tab, with MyXterm running inside it](website/assets/remote/rdp-windows.png) |
| **SSH and SFTP side by side**: the Files panel is bound to the session's host and login | **Remote Desktop in a tab**: the built-in RDP client, here a Windows 11 desktop |
| ![Commander: this Mac's Applications folder and a Linux server's /var/log side by side](website/assets/remote/ssh-commander.png) | ![New host key card with the key type, the SHA256 fingerprint and Trust and save, Trust once, Cancel](docs/screenshots/hostkey-dark.png) |
| **Commander**: two panels, F5 copies over SCP/SFTP, copies are verified | **Host keys**: the first connection shows the fingerprint; there is no default button |
| ![SSH session marked PROD: red identity strip, tab marker and status bar](docs/screenshots/prod-strip-dark.png) | ![Close confirmation for a PROD tab with a live session, on Windows](docs/screenshots/close-confirm-dark.png) |
| **Production is marked** on the strip, the tab and the status bar | **No accidental closes**: live sessions ask first (Windows) |
| ![Terminal output colouring](docs/screenshots/terminal-highlight-dark.png) | ![Split local terminals](docs/screenshots/terminal-split-dark.png) |
| **Output colouring**: errors, warnings and state changes stand out; addresses stay plain unless you switch on Rich | **Split panes**, each with its own identity strip |
| ![Command palette with a PROD host highlighted](docs/screenshots/palette-dark.png) | ![Session editor for a PROD host](docs/screenshots/editor-dark.png) |
| **Command palette**: hosts and commands; Enter on a PROD host says "Connect to PROD" | **Session editor**: SSH, Mosh, Telnet, Serial, RDP, VNC, Local; the equivalent `ssh` command as you type |
| ![Hosts page, light theme](docs/screenshots/hosts-light.png) | ![High-contrast theme](docs/screenshots/hosts-high-contrast.png) |
| **Light theme**: soft paper planes, colour reserved for production | **High contrast**: outlines instead of tints |
| ![MyXterm on a Linux desktop, seen over Remote Desktop: Multi-input sends the typing to both panes](website/assets/remote/rdp-linux.png) | ![Settings](docs/screenshots/settings-dark.png) |
| **Multi-input**: one keyboard, several panes, with a banner while it is on | **Settings**: searchable, local only, nothing synced |

Windows and Linux screenshots are on the [download pages](https://myxterm.org/download).

## What works today

Each item works on macOS today. Most are partial against their full spec
([`docs/features.toml`](docs/features.toml) tracks every item and its acceptance criteria).

**Terminal**
- GPU-rendered terminal, local shells (zsh, bash, fish, PowerShell, WSL detection), tabs and split panes.
- A tab menu (rename, duplicate, disconnect but keep the tab, close other tabs, copy the SSH command); tabs reorder by
  drag or by keys.
- Scrollback search, a paste guard (asks before multi-line pastes; on PROD before any paste with a line break),
  working-directory tracking, per-pane font zoom.
- Links that programs print (OSC 8) show their real address before anything opens; command marks (OSC 133) jump
  between prompts.
- Session logging with per-session settings, Save output to a text or HTML file, output highlighting.

**SSH**
- System OpenSSH, or the built-in engine (russh) with in-pane sign-in: password, keyboard-interactive/MFA, keys, agent.
- Host-key card with fingerprint; a changed key is a hard stop.
- ProxyJump chains, SOCKS5 / HTTP CONNECT / proxy-command proxies, `~/.ssh/config` import.
- X11 forwarding in both engines, untrusted by default; finds XQuartz, Xorg/XWayland, WSLg or VcXsrv.
- An SSH keys tab: key list with fingerprints, Ed25519/ECDSA/RSA generation, the agent's keys, a known-hosts manager,
  and deploying a public key to a host (like `ssh-copy-id`).
- Remember this password: stored in the OS keychain only after the server accepted it (built-in engine, and system
  ssh on macOS and Linux).
- Reconnect bar: same pane, scrollback kept, honest about the lost process.

**Files (SFTP)**
- The Files dock opens by itself on SSH tabs, bound to the tab's own connection, never inferred from prompt text.
- A two-panel **Commander** (local ⇄ remote, Total Commander style).
- Verified transfers: temporary file plus atomic rename, SHA-256 check, success only after verification. Conflict
  cards with apply-to-all. Measured against OpenSSH in
  [`docs/performance/SFTP_SCALE_2026-11-30.md`](docs/performance/SFTP_SCALE_2026-11-30.md).
- SCP mode for devices without SFTP (single files by path), and ZMODEM (`sz` / `rz`) in SSH, Telnet and serial tabs.

**Sessions**
- A session store built for 10,000+ hosts: folders, environments (PROD / STG / LAB / custom), favourites, recent.
- Grid and list views. Quick connect and paste-to-connect.
- Import from MobaXterm, PuTTY, SecureCRT and OpenSSH config (Royal TS planned).

**Credentials**
- Named credentials in the OS keychain; one change updates every session that uses one.
- Optional external providers: 1Password, Bitwarden, KeePassXC CLIs.

**More protocols and tools**
- SSH tunnels (local / remote / SOCKS) with conflict detection. Listeners bind to loopback by default.
- Serial consoles, Telnet (marked unencrypted), mosh.
- Run command on hosts: one command on many SSH hosts with a preview, a canary host first and PROD last.
- RDP sessions open in a built-in MyXterm tab by default, and the system's RDP app stays an option; VNC opens in the
  system client. A system client never gets a password on its command line.
- Network toolbox: ping, traceroute, DNS lookup, TCP port check, Wake-on-LAN.
- FTP/FTPS: the protocol core and transfer engine are in (explicit TLS only, no downgrade, injection-safe); the app
  integration is next.

**App**
- Dark, light and high-contrast themes.
- A command bar that can be pinned or hidden, menus generated from one command table, a command palette.
- Searchable settings, toasts, JetBrains Mono bundled.
- An update check that is off until you agree; portable mode for the Windows `.zip` and the Linux `.tar.gz` (on macOS: a
  `MyXterm.portable` file next to `MyXterm.app`, see [where MyXterm keeps your files](docs/user/DATA_LOCATIONS.md)).

See the [roadmap](ROADMAP.md) for what's next: workspaces, snippets and macros, FTP/FTPS in the app, signed releases
and signed update metadata.

## Build from source

You need Rust **1.100** (`rustup` picks it up from `rust-toolchain.toml`).

```bash
git clone https://github.com/adramelech/MyXterm.git
cd MyXterm
cargo run --release -p myxterm-desktop
```

- **macOS**: Xcode command-line tools.
- **Linux**: `pkg-config libxkbcommon-dev libxkbcommon-x11-dev libxcb1-dev libx11-xcb-dev libwayland-dev
  libfontconfig-dev libfreetype-dev`, plus a Wayland or X11 session.
- **Windows**: MSVC build tools (Visual Studio 2022 "Desktop development with C++"). CI builds on Windows; a manual
  run on Windows has not been checked yet.

Try it without touching your own data: `MYXTERM_DEMO=1 cargo run -p myxterm-desktop` loads a synthetic inventory and
saves nothing. More detail, including the developer gate, is in [docs/BUILD_GUIDE.md](docs/BUILD_GUIDE.md).

## How it's built

- **Rust** throughout, UI on [GPUI](https://github.com/zed-industries/zed) (the GPU UI framework of the Zed editor).
- Separate crates, each with typed interfaces: terminal, SSH, SFTP/files, FTP, tunnels, serial, telnet, vault, sessions,
  network tools.
- Explicit state machines, cancellable async, bounded queues. One session's crash never affects another.
- Architecture decisions are recorded as ADRs in [`docs/architecture/adr/`](docs/architecture/adr/). Design rules are in
  [`docs/design/UI_SPEC.md`](docs/design/UI_SPEC.md). The engineering rules are in
  [`docs/ENGINEERING_RULES.md`](docs/ENGINEERING_RULES.md).
- **How development works:** design, architecture, security and performance are reviewed at fixed gates, and the
  decisions are recorded as ADRs. Every change passes `scripts/gate.sh`: fmt, clippy `-D warnings`, tests, `cargo deny` and gitleaks.

## Contributing

Issues, real-world workflow descriptions and reviews are very welcome. See [CONTRIBUTING](CONTRIBUTING.md) (DCO sign-off,
no real hostnames or credentials in issues, ever), the [Code of Conduct](CODE_OF_CONDUCT.md) and
[GOVERNANCE](GOVERNANCE.md).

**Security issues:** please report them privately via GitHub Security Advisories, as described in [SECURITY.md](SECURITY.md).

## Author

Developed by **Pavel Stegnii** · p.s.adramelech@gmail.com · [myxterm.org](https://myxterm.org)

MyXterm is an independent project and is not affiliated with Mobatek or MobaXterm. Third-party licences are listed in
[THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
