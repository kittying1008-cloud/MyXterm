//! MyXterm desktop app (v0.1, macOS first). GPUI shell around `myxterm-terminal` sessions.

#![forbid(unsafe_code)]
// Windows: a GUI program, so no console window opens beside the app (seen on a lab Windows Server). Debug builds
// keep the console for logs. `--version` still prints when stdout is redirected (CI, `myxterm --version > f`).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod about;
mod app_settings;
mod assets;
mod auth_card;
mod backends;
mod close_sheet;
mod cold;
mod commander;
mod connect;
mod credentials_view;
mod file_conn;
mod file_list;
mod files_auto;
mod files_panel;
mod host_index;
#[cfg(test)]
mod host_index_reference;
mod keys;
mod keys_view;
mod nettools_view;
mod palette;
mod password_change;
mod paste_guard;
mod platform;
mod rdp_files;
mod rdp_view;
mod reconnect;
mod remote_desktop;
mod run_on;
mod run_on_view;
mod secure_input;
mod self_check;
mod session_editor;
mod session_log;
mod session_tree;
mod shell_idle;
mod shells;
mod splits;
mod ssh_tab;
mod tab_menu;
mod tab_overflow;
mod terminal_view;
mod text_input;
mod theme;
mod tunnels_view;
mod updates;
mod vault_io;
mod workspace;

use gpui::{
    App, Bounds, KeyBinding, Menu, MenuItem, SystemMenuType, TitlebarOptions, WindowBounds,
    WindowOptions, actions, point, prelude::*, px, size,
};
use gpui_platform::application;
use workspace::Workspace;

actions!(
    myxterm,
    [
        Quit,
        NewTab,
        CloseTab,
        NextTab,
        PrevTab,
        OpenAbout,
        QuickConnect,
        Copy,
        Paste,
        ClearScrollback,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        Minimize,
        ToggleSidebar,
        ToggleFiles,
        ToggleFilesAuto,
        ImportMobaXterm,
        ImportPutty,
        ImportSecureCrt,
        ShowHosts,
        NewSession,
        EditSession,
        DuplicateSession,
        SessionActions,
        SplitRight,
        SplitDown,
        NextPane,
        PrevPane,
        CycleLayout,
        ResizePaneLeft,
        ResizePaneRight,
        ResizePaneUp,
        ResizePaneDown,
        EqualPaneSizes,
        ToggleMultiInput,
        Find,
        OpenCredentials,
        OpenPalette,
        ShowOpenTabs,
        TabActions,
        RenameTab,
        MoveTabLeft,
        MoveTabRight,
        OpenTunnels,
        SendBreak,
        SendSavedPassword,
        DismissPaneNotes,
        StartXQuartz,
        OpenNetTools,
        OpenSshKeys,
        RunOnHosts,
        OpenCommander,
        FocusNextControl,
        FocusPrevControl,
        ThemeSystem,
        ThemeDark,
        ThemeLight,
        ThemeHighContrast,
        ToggleCommandBar,
        ToggleCommandBarLabels,
        ShowCommandBar,
        ReconnectDropped,
        ToggleLogging,
        SaveOutput,
        SaveOutputHtml,
        SaveScreen,
        OpenSettings,
        FocusSessionFilter,
        NewFolder,
        TreeUndo,
        TreeSelectAll,
        TreeCut,
        TreePaste,
        OpenUpdates,
        CheckForUpdates,
        PrevPrompt,
        NextPrompt,
        CopyLastOutput,
        FocusLinks,
        SaveWorkspace,
        SaveTemplate,
        OpenWorkspaces,
        ConnectColdTabs
    ]
);

// Select tab N (1–8; 9 = last), like Terminal.app and browsers.
actions!(
    myxterm,
    [
        SelectTab1, SelectTab2, SelectTab3, SelectTab4, SelectTab5, SelectTab6, SelectTab7,
        SelectTab8, SelectTab9
    ]
);

fn bindings(cx: &mut App) {
    cx.bind_keys(key_bindings());
}

/// Every app shortcut for this platform (separate from `bindings` so a test can parse them all).
fn key_bindings() -> Vec<KeyBinding> {
    key_bindings_for(platform::IS_MAC)
}

/// The shortcuts of macOS (`mac`) or of Windows/Linux, so the tests check both on any host.
fn key_bindings_for(mac: bool) -> Vec<KeyBinding> {
    let k = |mac_keys: &'static str, other: &'static str| if mac { mac_keys } else { other };
    // macOS: ⌘ shortcuts. Windows/Linux: Ctrl+Shift (plain Ctrl+letter belongs to the shell), like Windows Terminal.
    let mut b = vec![
        KeyBinding::new(k("cmd-q", "ctrl-shift-q"), Quit, None),
        KeyBinding::new(k("cmd-t", "ctrl-shift-t"), NewTab, None),
        KeyBinding::new(k("cmd-w", "ctrl-shift-w"), CloseTab, None),
        KeyBinding::new(k("cmd-shift-]", "ctrl-pagedown"), NextTab, None),
        KeyBinding::new(k("cmd-shift-[", "ctrl-pageup"), PrevTab, None),
        KeyBinding::new("ctrl-tab", NextTab, None),
        KeyBinding::new("ctrl-shift-tab", PrevTab, None),
        // UI_SPEC §6: the box is ⌘K / Ctrl+Shift+K; ⌘O and ⌘⇧P stay as aliases (design review R3 P4: one box).
        KeyBinding::new(k("cmd-k", "ctrl-shift-k"), OpenPalette, None),
        KeyBinding::new(k("cmd-o", "ctrl-shift-o"), OpenPalette, None),
        KeyBinding::new(k("cmd-c", "ctrl-shift-c"), Copy, None),
        KeyBinding::new(k("cmd-v", "ctrl-shift-v"), Paste, None),
        KeyBinding::new(k("cmd-shift-k", "ctrl-alt-k"), ClearScrollback, None),
        KeyBinding::new(k("cmd-=", "ctrl-="), ZoomIn, None),
        KeyBinding::new(k("cmd-+", "ctrl-+"), ZoomIn, None),
        KeyBinding::new(k("cmd--", "ctrl--"), ZoomOut, None),
        KeyBinding::new(k("cmd-0", "ctrl-0"), ZoomReset, None),
        KeyBinding::new(k("cmd-b", "ctrl-shift-b"), ToggleSidebar, None),
        KeyBinding::new(k("cmd-shift-l", "ctrl-shift-l"), ToggleFiles, None),
        KeyBinding::new(k("cmd-shift-h", "ctrl-shift-h"), ShowHosts, None),
        KeyBinding::new(k("cmd-n", "ctrl-shift-n"), NewSession, None),
        KeyBinding::new(k("cmd-e", "ctrl-shift-e"), EditSession, None),
        // ⌘D / ⌘⇧D split like iTerm2. Off macOS Ctrl+Shift+D / Ctrl+Shift+S, a pair side by side: no Alt+Shift chord
        // there, because Alt+Shift switches the keyboard layout (BUG-048, see `off_mac_no_alt_shift_chords`).
        KeyBinding::new(k("cmd-d", "ctrl-shift-d"), SplitRight, None),
        KeyBinding::new(k("cmd-shift-d", "ctrl-shift-s"), SplitDown, None),
        KeyBinding::new(k("cmd-]", "alt-]"), NextPane, None),
        KeyBinding::new(k("cmd-[", "alt-["), PrevPane, None),
        KeyBinding::new(k("cmd-alt-i", "ctrl-shift-i"), ToggleMultiInput, None),
        // Not in a terminal: there Shift+F10 is the program's key (ESC [21;2~, S14.02); the tab's menu stays on the tab
        // itself, the tree and "Tab actions…" in the palette.
        KeyBinding::new("shift-f10", SessionActions, Some("!Terminal")),
        // Rename the active tab from anywhere (owner test 2026-12-01: F2 is brightness on a Mac keyboard and belongs to
        // the remote program inside a terminal). Shift-qualified, so a terminal never loses a chord (UI_SPEC §6).
        KeyBinding::new(k("cmd-shift-r", "ctrl-shift-f2"), RenameTab, None),
        // Move the active tab (UI_SPEC §18: the keyboard route of dragging a tab). Not in text fields, where ⌘⇧←/→
        // select to the line's ends, nor in secret fields (no tab moves while a password is typed). Off macOS
        // Ctrl+Alt+PgUp/PgDn: Ctrl+Shift+PgUp/PgDn are the terminal's prompt jumps (TERM-010), Ctrl+Shift+←/→ select
        // words in shells (PSReadLine) and editors, and Alt+Shift switches the layout (BUG-048). PgUp/PgDn type no
        // character, so the chord is no AltGr key either.
        KeyBinding::new(
            k("cmd-shift-left", "ctrl-alt-pageup"),
            MoveTabLeft,
            Some("Workspace && !TextInput && !SecureInput"),
        ),
        KeyBinding::new(
            k("cmd-shift-right", "ctrl-alt-pagedown"),
            MoveTabRight,
            Some("Workspace && !TextInput && !SecureInput"),
        ),
        KeyBinding::new(k("cmd-f", "ctrl-shift-f"), Find, None),
        // The Sessions tree (SESSION_TREE_R1 §1.8): its own keys while it has focus, never in a terminal.
        KeyBinding::new(
            k("cmd-f", "ctrl-shift-f"),
            FocusSessionFilter,
            Some("SessionTree"),
        ),
        KeyBinding::new(
            k("cmd-shift-n", "ctrl-shift-n"),
            NewFolder,
            Some("SessionTree"),
        ),
        KeyBinding::new(k("cmd-z", "ctrl-z"), TreeUndo, Some("SessionTree")),
        KeyBinding::new(k("cmd-a", "ctrl-a"), TreeSelectAll, Some("SessionTree")),
        KeyBinding::new(k("cmd-x", "ctrl-x"), TreeCut, Some("SessionTree")),
        KeyBinding::new(k("cmd-v", "ctrl-v"), TreePaste, Some("SessionTree")),
        KeyBinding::new(k("cmd-shift-p", "ctrl-shift-p"), OpenPalette, None),
        KeyBinding::new(k("cmd-,", "ctrl-shift-,"), OpenSettings, None),
        // Tab moves between controls everywhere except where Tab is input (terminal, text fields, file list). Secret
        // fields count as text fields: Tab there goes to the form around them, as from the field above (BUG-074).
        KeyBinding::new(
            "tab",
            FocusNextControl,
            Some(
                "Workspace && !Terminal && !TextInput && !SecureInput && !FilesList && !FindBar && !UpdateSheet",
            ),
        ),
        KeyBinding::new(
            "shift-tab",
            FocusPrevControl,
            Some(
                "Workspace && !Terminal && !TextInput && !SecureInput && !FilesList && !FindBar && !UpdateSheet",
            ),
        ),
        // Shell-integration prompts (TERM-010): ⌘↑/⌘↓ like Terminal.app and iTerm2; Ctrl+Shift+PgUp/PgDn elsewhere
        // (Ghostty's choice: Ctrl+Shift+↑/↓ scroll by line in Windows Terminal and GNOME Terminal; Ctrl+PgUp/PgDn
        // switch tabs here).
        KeyBinding::new(
            k("cmd-up", "ctrl-shift-pageup"),
            PrevPrompt,
            Some("Terminal"),
        ),
        KeyBinding::new(
            k("cmd-down", "ctrl-shift-pagedown"),
            NextPrompt,
            Some("Terminal"),
        ),
        // Serial BREAK (SER-001). Off macOS a Ctrl+Shift function key: never a shell chord, AltGr text or a key pressed
        // by accident, and no Alt+Shift (BUG-048).
        KeyBinding::new(k("cmd-alt-b", "ctrl-shift-f9"), SendBreak, Some("Terminal")),
        // Telnet / serial "Send saved password" (VAULT_R1 §5): one press, one send; never automatic.
        KeyBinding::new(
            k("cmd-alt-p", "ctrl-shift-f8"),
            SendSavedPassword,
            Some("Terminal"),
        ),
    ];
    if mac {
        b.push(KeyBinding::new("cmd-m", Minimize, None));
        // Keyboard resize of splits (APP_REVIEW_R1 #4): ⌃⌘ arrows move the focused pane's divider 5 %. Windows and Linux
        // have no chord for it (UI_SPEC §6 amendment, BUG-048): Alt+Shift+arrows switch the layout, Ctrl+Shift+arrows
        // select words in shells and editors, Ctrl+Alt+arrows switch workspaces on GNOME and Xfce, Alt+arrows move by
        // word in shells, Super+arrows snap windows. There the divider is dragged, or "Move divider …" in the palette.
        b.extend([
            KeyBinding::new("cmd-ctrl-left", ResizePaneLeft, Some("Terminal")),
            KeyBinding::new("cmd-ctrl-right", ResizePaneRight, Some("Terminal")),
            KeyBinding::new("cmd-ctrl-up", ResizePaneUp, Some("Terminal")),
            KeyBinding::new("cmd-ctrl-down", ResizePaneDown, Some("Terminal")),
        ]);
    } else {
        // Linux/Windows terminal conventions for the clipboard.
        b.push(KeyBinding::new("shift-insert", Paste, None));
        b.push(KeyBinding::new("ctrl-insert", Copy, None));
        // Shift+punctuation as Windows and Linux report it: the shifted character without Shift (Ctrl+Shift+,
        // arrives as `ctrl-<`, see `platform::us_shifted`). Without these the chords above never match there and the
        // key reaches the shell as text (RC4 S14.01). US-layout characters; the test requires one per chord.
        b.push(KeyBinding::new("ctrl-<", OpenSettings, None));
    }
    // ⌘1…⌘9 on macOS; Alt+1…Alt+9 on Windows/Linux (GNOME Terminal, Konsole).
    b.extend([
        KeyBinding::new(k("cmd-1", "alt-1"), SelectTab1, None),
        KeyBinding::new(k("cmd-2", "alt-2"), SelectTab2, None),
        KeyBinding::new(k("cmd-3", "alt-3"), SelectTab3, None),
        KeyBinding::new(k("cmd-4", "alt-4"), SelectTab4, None),
        KeyBinding::new(k("cmd-5", "alt-5"), SelectTab5, None),
        KeyBinding::new(k("cmd-6", "alt-6"), SelectTab6, None),
        KeyBinding::new(k("cmd-7", "alt-7"), SelectTab7, None),
        KeyBinding::new(k("cmd-8", "alt-8"), SelectTab8, None),
        KeyBinding::new(k("cmd-9", "alt-9"), SelectTab9, None),
    ]);
    b
}

fn menus(cx: &mut App) {
    // The macOS menu bar is generated from the same command table as the command bar, the in-window menus and the
    // palette (DES-006 F: one table, so they can never disagree).
    let cmds = palette::commands();
    let mut menus = vec![Menu::new("MyXterm 中文版").items([
        MenuItem::action("关于 MyXterm", OpenAbout),
        MenuItem::action("检查更新…", CheckForUpdates),
        MenuItem::separator(),
        // macOS convention: Settings… (⌘,) lives in the app menu, too (it stays in Tools for the other OSes' menus).
        MenuItem::action("设置…", OpenSettings),
        MenuItem::separator(),
        MenuItem::os_submenu("服务", SystemMenuType::Services),
        MenuItem::separator(),
        MenuItem::action("退出 MyXterm", Quit),
    ])];
    for name in palette::MENUS {
        if name == "帮助" {
            continue; // About is in the app menu on macOS
        }
        let items: Vec<MenuItem> = cmds
            .iter()
            .filter(|c| c.section == name && c.menu)
            .map(|c| MenuItem::Action {
                name: c.label.into(),
                action: (c.action)(),
                os_action: None,
                checked: false,
                disabled: false,
            })
            .collect();
        menus.push(Menu::new(name).items(items));
    }
    menus.push(Menu::new("Window").items(window_menu()));
    cx.set_menus(menus);
}

/// The macOS Window menu: Minimize, then the tab order (S5.02: Move tab left/right were in the palette, the tab menu
/// and on ⌘⇧←/→ only, because Edit is at its 12-row cap; the Window menu is where macOS apps keep tab commands).
fn window_menu() -> Vec<MenuItem> {
    vec![
        MenuItem::action("最小化", Minimize),
        MenuItem::separator(),
        MenuItem::action("标签页向左移动", MoveTabLeft),
        MenuItem::action("标签页向右移动", MoveTabRight),
    ]
}

/// Initial window size in logical px. `MYXTERM_WINDOW=WIDTHxHEIGHT` overrides it (used to check narrow-window layouts);
/// anything unparsable or below the minimum window size falls back to the default.
fn initial_window_size() -> (f32, f32) {
    parse_window_size(std::env::var("MYXTERM_WINDOW").ok().as_deref()).unwrap_or((1180.0, 760.0))
}

fn parse_window_size(v: Option<&str>) -> Option<(f32, f32)> {
    let (w, h) = v?.trim().split_once(['x', 'X'])?;
    let (w, h) = (w.trim().parse::<f32>().ok()?, h.trim().parse::<f32>().ok()?);
    (w.is_finite()
        && h.is_finite()
        && (480.0..=10_000.0).contains(&w)
        && (300.0..=10_000.0).contains(&h))
    .then_some((w, h))
}

/// Process start, for `MYXTERM_TRACE_STARTUP=1` (prints time to the first Workspace render on stderr).
pub static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// The update notice of this start ("Updated to …", a rollback, a failed swap), handed to the window.
pub static EARLY_NOTICE: std::sync::Mutex<Option<myxterm_update::boot::Notice>> =
    std::sync::Mutex::new(None);

/// The report of the last run, if that run ended with a panic on its main thread: handed to the window, which
/// says so once (no network, nothing sent; see `myxterm_paths::crash`).
pub static CRASH_NOTICE: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);

/// Crash reports stay on this computer (`<logs>/crash-reports`). Takes the last run's note first, then installs the
/// panic hook for this run.
fn crash_reports() {
    let Some(dir) = myxterm_paths::crash::dir() else {
        return;
    };
    if let Ok(mut n) = CRASH_NOTICE.lock() {
        *n = myxterm_paths::crash::take_pending(&dir);
    }
    myxterm_paths::crash::install(
        dir,
        myxterm_paths::crash::Build {
            app: about::NAME,
            version: about::version().to_string(),
            commit: about::commit().to_string(),
        },
    );
}

fn main() {
    // The system-OpenSSH engine's askpass helper (VAULT-101): ssh runs `myxterm "<prompt>"` with MYXTERM_ASKPASS_*
    // set. It asks the pane over its private socket, or reads ssh's own terminal; no window, no store, no logging.
    #[cfg(unix)]
    if let Some(code) = myxterm_vault::askpass::helper_main() {
        std::process::exit(code);
    }
    // The system-OpenSSH engine's ProxyCommand helper (SSH-010): `myxterm --proxy-connect <socks5|http> <proxy-host>
    // <proxy-port> <host> <port>` relays stdio through the proxy. No window, no session store, no secrets.
    if std::env::args().nth(1).as_deref() == Some("--proxy-connect") {
        let args: Vec<String> = std::env::args().skip(2).collect();
        std::process::exit(myxterm_ssh::proxy::stdio_main(&args));
    }
    // ... and its ProxyCommand runner: `myxterm --proxy-exec <hex argv> <host> <port>` starts the decoded argv with
    // no shell (SSH_PROXIES_R1 B5).
    if std::env::args().nth(1).as_deref() == Some("--proxy-exec") {
        let args: Vec<String> = std::env::args().skip(2).collect();
        std::process::exit(myxterm_ssh::proxy::exec_main(&args));
    }
    STARTED.get_or_init(std::time::Instant::now);
    // Before any session or thread: lift the inherited open-file limit (macOS apps from Finder get 256, BUG-045).
    platform::raise_open_file_limit();
    // The askpass helper is this executable: remember which file it is, so a replaced binary is never forced on ssh.
    #[cfg(unix)]
    ssh_tab::note_startup_exe();
    // Read a Bitwarden session key from the launch environment once into a wiped buffer (VAULT-102 F10); children
    // never inherit it (see myxterm_vault::external::CHILD_ENV_BLANK).
    myxterm_vault::external::capture_launch_session();
    // Prints and exits before any window or GPU work: CI's launch smoke check (the binary loads and links) on every OS.
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("{} {} ({})", about::NAME, about::version(), about::commit());
        return;
    }
    // Where this copy keeps its files (APP-101): CI checks the portable zip and tarball with it on every OS.
    if std::env::args().nth(1).as_deref() == Some("--paths") {
        let l = myxterm_paths::layout();
        let show =
            |p: Option<&std::path::Path>| p.map_or_else(|| "-".into(), |p| p.display().to_string());
        println!(
            "mode: {}",
            if l.is_portable() {
                "portable"
            } else {
                "installed"
            }
        );
        if let Some(why) = l.read_only() {
            println!("read-only: {why}");
        }
        // macOS (BUG-071): why a copy its user may expect to be portable is not.
        if let Some(note) = l.portable_note() {
            println!("note: {note}");
        }
        println!("package: {}", l.package().unwrap_or("-"));
        println!("store: {}", if l.is_store_build() { "yes" } else { "no" });
        println!(
            "exe: {}",
            std::env::current_exe().map_or_else(|_| "-".into(), |p| p.display().to_string())
        );
        println!("config: {}", show(l.config_dir()));
        println!("logs: {}", show(l.logs_dir()));
        println!("cache: {}", show(l.cache_dir()));
        println!(
            "known_hosts: {}",
            l.known_hosts().map_or_else(
                || show(myxterm_ssh::default_known_hosts().as_deref()),
                |p| p.display().to_string()
            )
        );
        return;
    }
    // Launch diagnostic (ADR-0012): helper paths, data folders, Credential Manager; the MSIX job runs it in the package.
    if std::env::args().nth(1).as_deref() == Some("--self-check") {
        let args: Vec<String> = std::env::args().skip(2).collect();
        std::process::exit(self_check::main(&args));
    }
    // The Windows update helpers (UPD-002): a checked copy of an executable, run after the app exited. No window.
    // Windows only, and each checks that its job lies inside this install's updates folder.
    #[cfg(windows)]
    {
        let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
        if args.len() == 3 && args[1] == "--apply-update" {
            std::process::exit(updates::helper_main(std::path::Path::new(&args[2])));
        }
        if args.len() == 6 && args[1] == "--install-msi" {
            std::process::exit(updates::msi_helper_main(&args[2..]));
        }
    }
    // From here on this is the app itself (not one of its helpers): panics leave a local report.
    crash_reports();
    // Before the session store is read: finish or undo an interrupted update swap, count the new version's starts,
    // roll back after two failed ones (file reads only, no network).
    match updates::early_start() {
        updates::Early::Exit => return,
        updates::Early::Continue(notice) => {
            if let Ok(mut n) = EARLY_NOTICE.lock() {
                *n = notice;
            }
        }
    }
    application()
        .with_assets(assets::Assets)
        .run(|cx: &mut App| {
            // Bundled mono font before the first frame measures any text. A failure only means the per-OS fallback.
            if let Err(e) = cx.text_system().add_fonts(assets::fonts()) {
                eprintln!("myxterm: couldn't load the bundled font, using the system mono: {e}");
            }
            bindings(cx);
            text_input::bind_keys(cx);
            menus(cx);
            cx.on_action(|_: &Quit, cx| cx.quit());
            // One main window: closing it (after the live-session guard) quits, on every OS.
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            let (w, h) = initial_window_size();
            let bounds = Bounds::centered(None, size(px(w), px(h)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("MyXterm 中文版".into()),
                    // macOS: content under a transparent title bar, traffic lights in the command bar row. Windows
                    // and Linux keep the OS title bar (DES-006 B1: a hidden one has no caption buttons and no
                    // drag region unless the app draws them).
                    appears_transparent: platform::IS_MAC,
                    traffic_light_position: Some(point(px(12.0), px(10.0))),
                }),
                // Linux: ask for server-side decorations; compositors without them (GNOME Wayland) fall back to
                // client-side, and the top row then draws the window controls itself.
                window_decorations: (!platform::IS_MAC).then_some(gpui::WindowDecorations::Server),
                window_min_size: Some(size(px(480.0), px(300.0))),
                // Linux: Wayland app_id and X11 WM_CLASS. Must equal the installed desktop file's name
                // (packaging/linux/org.myxterm.MyXterm.desktop) so docks and task switchers group the window under it.
                app_id: Some(about::APP_ID.into()),
                ..Default::default()
            };
            cx.open_window(options, |window, cx| {
                cx.new(|cx| Workspace::new(window, cx))
            })
            .expect("open the main window");
            cx.activate(true);
        });
}

#[cfg(test)]
mod tests {
    /// `KeyBinding::new` panics on an unparsable keystroke, which would crash the app at launch.
    #[test]
    fn tab_rename_and_move_have_their_platform_keys() {
        use gpui::Keystroke;
        let b = super::key_bindings();
        let hits = |action: &str, typed: &'static str| {
            let ks = Keystroke::parse(typed).unwrap();
            b.iter().any(|kb| {
                kb.action().name().ends_with(action)
                    && kb.match_keystrokes(std::slice::from_ref(&ks)) == Some(false)
            })
        };
        let (rename, left, right) = if super::platform::IS_MAC {
            ("cmd-shift-r", "cmd-shift-left", "cmd-shift-right")
        } else {
            ("ctrl-shift-f2", "ctrl-alt-pageup", "ctrl-alt-pagedown")
        };
        assert!(hits("RenameTab", rename));
        assert!(hits("MoveTabLeft", left));
        assert!(hits("MoveTabRight", right));
        // Plain ⌘R / Ctrl+R stays free (Files refresh, the shell's reverse search).
        assert!(!hits(
            "RenameTab",
            if super::platform::IS_MAC {
                "cmd-r"
            } else {
                "ctrl-r"
            }
        ));
    }

    /// S14.02: inside a terminal no app shortcut takes Shift+F10 (or a bare F-key); on a tab or in the tree it opens
    /// the menu. Fails while the binding has no context.
    #[test]
    fn shift_f10_belongs_to_the_terminal() {
        use gpui::{KeyContext, Keystroke};
        let ctx = |names: &[&str]| -> Vec<KeyContext> {
            names
                .iter()
                .map(|n| KeyContext::parse(n).unwrap())
                .collect()
        };
        let in_terminal = ctx(&["Workspace", "Terminal"]);
        let on_tab = ctx(&["Workspace"]);
        fn taken(typed: &'static str, at: &[KeyContext]) -> bool {
            let ks = Keystroke::parse(typed).unwrap();
            super::key_bindings().iter().any(|kb| {
                kb.match_keystrokes(std::slice::from_ref(&ks)) == Some(false)
                    && kb.predicate().is_none_or(|p| p.eval(at))
            })
        }
        assert!(!taken("shift-f10", &in_terminal));
        assert!(taken("shift-f10", &on_tab));
        for f in [
            "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12",
        ] {
            assert!(!taken(f, &in_terminal), "{f}");
        }
    }

    /// Issue #175: Shift+PgUp / Shift+PgDn page the terminal's scrollback (or reach the program on the alternate
    /// screen), so no app shortcut may take them in a terminal on either platform; the prompt jumps and tab switches
    /// keep their Ctrl chords. Shift+Home / Shift+End stay unbound too (shells such as PSReadLine select with them).
    #[test]
    fn shift_page_keys_belong_to_the_terminal() {
        use gpui::{KeyContext, Keystroke};
        let in_terminal: Vec<KeyContext> = ["Workspace", "Terminal"]
            .iter()
            .map(|n| KeyContext::parse(n).unwrap())
            .collect();
        for mac in [true, false] {
            let b = super::key_bindings_for(mac);
            for typed in ["shift-pageup", "shift-pagedown", "shift-home", "shift-end"] {
                let ks = Keystroke::parse(typed).unwrap();
                let taken = b.iter().find(|kb| {
                    kb.match_keystrokes(std::slice::from_ref(&ks)) == Some(false)
                        && kb.predicate().is_none_or(|p| p.eval(&in_terminal))
                });
                assert!(
                    taken.is_none(),
                    "{typed} is bound to {:?} (mac: {mac})",
                    taken.map(|kb| kb.action().name())
                );
            }
            if !mac {
                let ks = Keystroke::parse("ctrl-shift-pageup").unwrap();
                assert!(b.iter().any(|kb| kb.action().name().ends_with("PrevPrompt")
                    && kb.match_keystrokes(std::slice::from_ref(&ks)) == Some(false)));
            }
        }
    }

    /// RC1 S5.02: in a text field ⌘⇧← / ⌘⇧→ (Ctrl+Shift+←/→ off macOS) select to the line's ends and move no tab;
    /// outside a field the macOS chord still moves the tab. Fails while fields have no binding for the chord.
    #[test]
    fn in_a_text_field_cmd_shift_arrows_select_and_move_no_tab() {
        use gpui::{KeyContext, Keymap, Keystroke};
        let mut keymap = Keymap::new(super::key_bindings());
        keymap.add_bindings(super::text_input::key_bindings());
        let stack = |names: &[&str]| -> Vec<KeyContext> {
            names
                .iter()
                .map(|n| KeyContext::parse(n).unwrap())
                .collect()
        };
        let winner = |typed: &'static str, at: &[KeyContext]| -> Option<String> {
            let ks = Keystroke::parse(typed).unwrap();
            keymap
                .bindings_for_input(&[ks], at)
                .0
                .first()
                .map(|b| b.action().name().to_string())
        };
        let (left, right) = if super::platform::IS_MAC {
            ("cmd-shift-left", "cmd-shift-right")
        } else {
            ("ctrl-shift-left", "ctrl-shift-right")
        };
        let field = stack(&["Workspace", "TextInput"]);
        for (typed, want) in [
            (left, "SelectToStart"),
            (right, "SelectToEnd"),
            ("shift-home", "SelectToStart"),
            ("shift-end", "SelectToEnd"),
        ] {
            let got = winner(typed, &field);
            assert!(
                got.as_deref().is_some_and(|n| n.ends_with(want)),
                "{typed} in a field: {got:?}"
            );
        }
        // A secret field (a password being typed) behaves like a text field for the app's chords: no tab moves, and
        // Tab / Shift+Tab stay with the form around it instead of the workspace's control cycle (BUG-074).
        for field in [
            stack(&["Workspace", "SecureInput"]),
            stack(&["Workspace", "TextInput"]),
        ] {
            for typed in [left, right, "tab", "shift-tab"] {
                let got = winner(typed, &field);
                assert!(
                    !got.as_deref().is_some_and(|n| n.contains("MoveTab")
                        || n.contains("FocusNextControl")
                        || n.contains("FocusPrevControl")),
                    "{typed} in a field: {got:?}"
                );
            }
        }
        let on_tab = stack(&["Workspace"]);
        assert!(winner("tab", &on_tab).is_some_and(|n| n.ends_with("FocusNextControl")));
        assert!(winner("shift-tab", &on_tab).is_some_and(|n| n.ends_with("FocusPrevControl")));
        if super::platform::IS_MAC {
            let on_tab = stack(&["Workspace"]);
            assert!(winner(left, &on_tab).is_some_and(|n| n.ends_with("MoveTabLeft")));
            assert!(winner(right, &on_tab).is_some_and(|n| n.ends_with("MoveTabRight")));
        }
    }

    /// S5.02: the menu bar offers Move tab left/right (fails while the Window menu holds only Minimize).
    #[test]
    fn the_window_menu_moves_tabs() {
        let names: Vec<String> = super::window_menu()
            .iter()
            .filter_map(|m| match m {
                gpui::MenuItem::Action { action, .. } => Some(action.name().to_string()),
                _ => None,
            })
            .collect();
        assert!(
            names.iter().any(|n| n.ends_with("MoveTabLeft")),
            "{names:?}"
        );
        assert!(
            names.iter().any(|n| n.ends_with("MoveTabRight")),
            "{names:?}"
        );
    }

    /// RC4 S14.01 / S5.06: Windows and Linux report Shift+punctuation as the shifted character without Shift
    /// (Ctrl+Shift+, → `ctrl-<`), so every off-mac `shift-<punctuation>` binding needs that form next to it, with the
    /// same action and context. Fails while Settings exists only as `ctrl-shift-,`.
    #[test]
    fn off_mac_shift_punctuation_has_the_form_windows_and_linux_report() {
        let b = super::key_bindings_for(false);
        let mut checked = 0;
        for kb in &b {
            let [ks] = kb.keystrokes() else { continue };
            let ks = ks.inner();
            let mut chars = ks.key.chars();
            let (Some(c), None) = (chars.next(), chars.next()) else {
                continue;
            };
            let Some(shifted) = super::platform::us_shifted(c) else {
                continue;
            };
            if !ks.modifiers.shift {
                continue;
            }
            checked += 1;
            let want = gpui::Modifiers {
                shift: false,
                ..ks.modifiers
            };
            let found = b.iter().any(|other| {
                matches!(other.keystrokes(), [o] if o.inner().key == shifted.to_string()
                    && o.inner().modifiers == want)
                    && other.action().name() == kb.action().name()
                    && other.predicate() == kb.predicate()
            });
            assert!(
                found,
                "{} ({}) has no `{}` form",
                ks.unparse(gpui::OperatingSystem::Linux),
                kb.action().name(),
                shifted
            );
        }
        assert!(checked >= 1, "Settings is checked");
    }

    /// The chords of S14.01, S5.02 and BUG-048 exactly as Linux (X11, logged with MYXTERM_DEBUG_KEYS on rc.4) and
    /// Windows report them reach their app action, in a terminal too, so the terminal never sees them as keys. Fails
    /// while `ctrl-<` matches nothing (the key then falls through to the shell as "<"), or while split, Move tab, BREAK
    /// and Send password need Alt+Shift (BUG-048: with grp:alt_shift_toggle that pair switches the layout instead).
    #[test]
    fn off_mac_reported_chords_reach_their_actions() {
        use gpui::{KeyContext, Keymap, Keystroke, Modifiers};
        let mut keymap = Keymap::new(super::key_bindings_for(false));
        keymap.add_bindings(super::text_input::key_bindings());
        let stack = |names: &[&str]| -> Vec<KeyContext> {
            names
                .iter()
                .map(|n| KeyContext::parse(n).unwrap())
                .collect()
        };
        let in_terminal = stack(&["Workspace", "Terminal"]);
        let on_tab = stack(&["Workspace"]);
        let ctrl = Modifiers::control();
        let ctrl_shift = Modifiers::control_shift();
        let ctrl_alt = Modifiers {
            control: true,
            alt: true,
            ..Modifiers::default()
        };
        let typed = |modifiers: Modifiers, key: &str, key_char: Option<&str>| Keystroke {
            modifiers,
            key: key.into(),
            key_char: key_char.map(Into::into),
        };
        let cases = [
            // X11 / Wayland: the shifted character, Shift dropped, key_char set.
            (typed(ctrl, "<", Some("<")), "OpenSettings"),
            // Windows: the same key; a Ctrl/Alt chord may carry no typed character.
            (typed(ctrl, "<", None), "OpenSettings"),
            // Letters and named keys: Shift stays a modifier on every platform.
            (typed(ctrl_shift, "d", None), "SplitRight"),
            (typed(ctrl_shift, "s", None), "SplitDown"),
            (typed(ctrl_alt, "pageup", None), "MoveTabLeft"),
            (typed(ctrl_alt, "pagedown", None), "MoveTabRight"),
        ];
        for (ks, want) in cases {
            for at in [&in_terminal, &on_tab] {
                let got = keymap
                    .bindings_for_input(std::slice::from_ref(&ks), at)
                    .0
                    .first()
                    .map(|b| b.action().name().to_string());
                assert!(
                    got.as_deref().is_some_and(|n| n.ends_with(want)),
                    "{ks:?} at {at:?}: {got:?}, want {want}"
                );
            }
        }
        // The prompt jump keeps Ctrl+Shift+PgUp in a terminal (TERM-010); Move tab needs Alt as well.
        let got = keymap
            .bindings_for_input(
                &[typed(Modifiers::control_shift(), "pageup", None)],
                &in_terminal,
            )
            .0
            .first()
            .map(|b| b.action().name().to_string());
        assert!(got.is_some_and(|n| n.ends_with("PrevPrompt")));
    }

    /// BUG-048 (RC4 S5.02, Ubuntu X11 with `grp:alt_shift_toggle`): where Alt+Shift switches the keyboard layout (a
    /// common XKB option for us,ru and the Windows default) the second of the two to go down sets no modifier, so no
    /// chord with both can be typed. Off macOS no app shortcut has Alt and Shift together, written as `alt-shift-…` or
    /// as the shifted character Windows and Linux report (`alt-+` is Alt+Shift+=). Every action the old Alt+Shift
    /// chords had keeps a shortcut; split resize (TERM-004) has none there and is in the palette instead. Fails while
    /// split, Move tab, BREAK, Send password or split resize need Alt+Shift.
    #[test]
    fn off_mac_no_alt_shift_chords() {
        let shifted: Vec<String> = "`1234567890-=[]\\;',./"
            .chars()
            .filter_map(super::platform::us_shifted)
            .map(String::from)
            .collect();
        let b = super::key_bindings_for(false);
        for kb in &b {
            for ks in kb.keystrokes() {
                let ks = ks.inner();
                let m = ks.modifiers;
                assert!(
                    !(m.alt && (m.shift || shifted.contains(&ks.key))),
                    "{} ({}) needs Alt+Shift",
                    ks.unparse(gpui::OperatingSystem::Linux),
                    kb.action().name()
                );
            }
        }
        for action in [
            "SplitRight",
            "SplitDown",
            "MoveTabLeft",
            "MoveTabRight",
            "SendBreak",
            "SendSavedPassword",
        ] {
            assert!(
                b.iter().any(|kb| kb.action().name().ends_with(action)),
                "{action} has no shortcut off macOS"
            );
        }
        // Split resize (TERM-004) has no safe chord there: ⌃⌘ arrows on macOS only, the palette and the mouse elsewhere.
        let palette: Vec<String> = super::palette::commands()
            .iter()
            .map(|c| (c.action)().name().to_string())
            .collect();
        for action in [
            "ResizePaneLeft",
            "ResizePaneRight",
            "ResizePaneUp",
            "ResizePaneDown",
        ] {
            assert!(
                !b.iter().any(|kb| kb.action().name().ends_with(action)),
                "{action} got an off-mac chord: check it against UI_SPEC §6 first"
            );
            assert!(
                palette.iter().any(|n| n.ends_with(action)),
                "{action} is not in the palette"
            );
            assert!(
                super::key_bindings_for(true)
                    .iter()
                    .any(|kb| kb.action().name().ends_with(action)),
                "{action} lost its macOS chord"
            );
        }
    }

    /// The shortcut text the menus, the palette and the tab menu show is a chord this platform binds to the same
    /// action, so a label can't keep naming a chord that was moved (BUG-048: "Alt+Shift+=" after the split moved).
    #[test]
    fn menu_and_palette_shortcuts_are_bound() {
        fn chord(label: &str) -> String {
            let key = |k: &str| match k {
                "↑" => "up".to_string(),
                "↓" => "down".to_string(),
                "←" => "left".to_string(),
                "→" => "right".to_string(),
                "PgUp" => "pageup".to_string(),
                "PgDn" | "PageDown" => "pagedown".to_string(),
                k => k.to_lowercase(),
            };
            // macOS glyphs (⌘⇧D, also ⇧F10 on every platform), then Windows/Linux words (Ctrl+Shift+D).
            let mut out = String::new();
            let mut rest = label;
            while let Some(c) = rest.chars().next() {
                let m = match c {
                    '⌘' => "cmd-",
                    '⇧' => "shift-",
                    '⌥' => "alt-",
                    '⌃' => "ctrl-",
                    _ => break,
                };
                out.push_str(m);
                rest = &rest[c.len_utf8()..];
            }
            let mut parts: Vec<&str> = rest.split('+').collect();
            let last = parts.pop().unwrap_or_default();
            for m in parts {
                out.push_str(match m {
                    "Ctrl" => "ctrl-",
                    "Shift" => "shift-",
                    "Alt" => "alt-",
                    other => panic!("modifier {other} in {label}"),
                });
            }
            out + &key(last)
        }
        let b = super::key_bindings();
        let mut shown: Vec<(String, &str, String)> = super::palette::commands()
            .iter()
            .filter(|c| !c.shortcut.is_empty())
            .map(|c| {
                (
                    c.id.to_string(),
                    c.shortcut,
                    (c.action)().name().to_string(),
                )
            })
            .collect();
        for (id, label, action) in [
            (
                "tab-move-left",
                super::tab_menu::MOVE_LEFT_SHORTCUT,
                "MoveTabLeft",
            ),
            (
                "tab-move-right",
                super::tab_menu::MOVE_RIGHT_SHORTCUT,
                "MoveTabRight",
            ),
            (
                "tab-split-right",
                super::tab_menu::SPLIT_RIGHT_SHORTCUT,
                "SplitRight",
            ),
            (
                "tab-split-down",
                super::tab_menu::SPLIT_DOWN_SHORTCUT,
                "SplitDown",
            ),
            ("tab-rename", super::tab_menu::RENAME_SHORTCUT, "RenameTab"),
        ] {
            shown.push((id.into(), label, format!("myxterm::{action}")));
        }
        for (id, label, action) in shown {
            let typed: &'static str = chord(label).leak();
            let ks = gpui::Keystroke::parse(typed).unwrap();
            assert!(
                b.iter().any(|kb| kb.action().name() == action
                    && kb.match_keystrokes(std::slice::from_ref(&ks)) == Some(false)),
                "{id}: \"{label}\" ({typed}) is not bound to {action}"
            );
        }
    }

    /// No chord is bound twice in the same context on either platform: the second binding would silently win or lose.
    /// A context-specific binding over a global one (Find / FocusSessionFilter) is an override, not a duplicate.
    #[test]
    fn no_chord_is_bound_twice() {
        for mac in [true, false] {
            let b = super::key_bindings_for(mac);
            let mut seen = std::collections::HashMap::new();
            for kb in &b {
                let chord: Vec<String> = kb
                    .keystrokes()
                    .iter()
                    .map(|k| k.inner().unparse(gpui::OperatingSystem::Linux))
                    .collect();
                let context = kb.predicate().map(|p| p.to_string());
                if let Some(other) =
                    seen.insert((chord.clone(), context.clone()), kb.action().name())
                {
                    panic!(
                        "{chord:?} in {context:?} is bound to {other} and {} (mac: {mac})",
                        kb.action().name()
                    );
                }
            }
        }
    }

    /// BUG-067 (`platform::CTRL_ALT_IS_ALTGR`): Windows reports AltGr as Ctrl+Alt, so an off-mac `ctrl-alt-<key>`
    /// binding is the same keystroke as AltGr+key. On digits and punctuation that is @ { [ ] } \ | ~ on German, French,
    /// Nordic, Swiss … layouts: such bindings are not allowed. A Ctrl+Alt letter binding is listed here on purpose:
    /// GPUI skips it wherever the focused element takes text and the layout types a character for it (a terminal,
    /// a field), so it only acts where nothing is typed. Adding one fails this test until it is reviewed.
    #[test]
    fn off_mac_ctrl_alt_bindings_leave_altgr_keys_alone() {
        const REVIEWED_LETTERS: &[&str] = &["k"]; // Clear scrollback.
        let mut b = super::key_bindings_for(false);
        b.extend(super::text_input::key_bindings());
        for kb in &b {
            for ks in kb.keystrokes() {
                let ks = ks.inner();
                let m = ks.modifiers;
                if !(m.control && m.alt) || m.shift || m.platform {
                    continue;
                }
                let mut chars = ks.key.chars();
                let (Some(c), None) = (chars.next(), chars.next()) else {
                    continue; // A named key (pageup, f5 …): no AltGr character.
                };
                assert!(
                    c.is_ascii_alphabetic() && REVIEWED_LETTERS.contains(&ks.key.as_str()),
                    "ctrl-alt-{} ({}) is an AltGr key on common layouts",
                    ks.key,
                    kb.action().name()
                );
            }
        }
    }

    /// macOS reports ⌘, with the unshifted key: its keymap is unchanged and gets no off-mac alias.
    #[test]
    fn mac_keymap_has_no_shifted_punctuation_aliases() {
        let b = super::key_bindings_for(true);
        for kb in &b {
            for ks in kb.keystrokes() {
                let key = &ks.inner().key;
                assert!(
                    !["<", "+", "_"].contains(&key.as_str()) || ks.inner().modifiers.platform,
                    "{key} ({})",
                    kb.action().name()
                );
            }
        }
        assert!(b.iter().any(|kb| {
            matches!(kb.keystrokes(), [k] if k.inner().key == "," && k.inner().modifiers.platform)
                && kb.action().name().ends_with("OpenSettings")
        }));
    }

    #[test]
    fn every_shortcut_parses_on_this_platform() {
        assert!(super::key_bindings().len() > 20);
        assert!(super::key_bindings_for(!super::platform::IS_MAC).len() > 20);
        assert!(super::text_input::key_bindings().len() > 10);
    }

    #[test]
    fn window_size_override_is_validated() {
        use super::parse_window_size as p;
        assert_eq!(p(Some("820x560")), Some((820.0, 560.0)));
        assert_eq!(p(Some(" 1280 X 800 ")), Some((1280.0, 800.0)));
        assert_eq!(p(Some("100x100")), None, "below the minimum window size");
        assert_eq!(p(Some("NaNx500")), None);
        assert_eq!(p(Some("wide")), None);
        assert_eq!(p(None), None);
    }
}
