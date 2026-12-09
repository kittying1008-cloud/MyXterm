//! The Settings tab (APP-007): every preference in one searchable page, grouped in sections, each with a reset to
//! its default and the "needs reconnect / restart" marker its schema says. Settings live in `settings.toml`
//! (`app_settings`, written atomically). A policy scope can lock a row (padlock, origin, reason); there is no
//! policy file yet (P1), so the lock path is exercised by tests.

use super::*;
use crate::app_settings::{LOG_ROTATE_MB, LogFormat, LogStamps, ThemeChoice};

/// When a change takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Needs {
    Now,
    Reconnect,
    Restart,
}

/// One setting's schema row. `synonyms` make it findable by the words people actually type.
pub(crate) struct SettingDef {
    pub id: &'static str,
    pub section: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub synonyms: &'static [&'static str],
    pub needs: Needs,
}

pub(crate) const SETTINGS: [SettingDef; 31] = [
    SettingDef {
        id: "theme",
        section: "外观",
        label: "主题",
        help: "跟随系统外观，或始终使用深色、浅色或高对比度主题。",
        synonyms: &[
            "color",
            "colour",
            "dark",
            "light",
            "mode",
            "appearance",
            "high contrast",
            "night",
        ],
        needs: Needs::Now,
    },
    SettingDef {
        id: "command_bar_pinned",
        section: "外观",
        label: "固定命令栏",
        help: "取消固定后不占空间，可通过标签栏中的 ☰ 按钮展开。",
        synonyms: &["toolbar", "ribbon", "menu bar", "hide", "buttons"],
        needs: Needs::Now,
    },
    SettingDef {
        id: "command_bar_labels",
        section: "外观",
        label: "显示命令栏按钮文字",
        help: "在图标旁显示文字，窗口较窄时自动隐藏。",
        synonyms: &["toolbar text", "icons only", "captions"],
        needs: Needs::Now,
    },
    SettingDef {
        id: "ui_font",
        section: "外观",
        label: "界面字体",
        help: "使用本机的系统字体。",
        synonyms: &["font", "typeface", "text"],
        needs: Needs::Restart,
    },
    SettingDef {
        id: "terminal_font",
        section: "终端",
        label: "终端字体",
        help: "内置 JetBrains Mono 字体，不使用连字。使用 ⌘+ / ⌘− 缩放（Windows 和 Linux 使用 Ctrl+Shift）。",
        synonyms: &["font", "typeface", "mono", "size", "zoom"],
        needs: Needs::Now,
    },
    // TERM-014 session logging.
    SettingDef {
        id: "log_sessions",
        section: "日志",
        label: "记录会话日志",
        help: "将新建终端窗格接收到的输出写入文件，也可随时通过“窗格 → 开始或停止记录日志”控制。",
        synonyms: &[
            "log",
            "record",
            "transcript",
            "capture",
            "save output",
            "history",
        ],
        needs: Needs::Reconnect,
    },
    SettingDef {
        id: "log_folder",
        section: "日志",
        label: "日志文件夹",
        help: "输入绝对路径，或使用 ~/ 表示用户主目录。留空时使用 MyXterm 数据文件夹。",
        synonyms: &["log", "directory", "path", "location"],
        needs: Needs::Reconnect,
    },
    SettingDef {
        id: "log_template",
        section: "日志",
        label: "日志文件名",
        help: "支持 {folder} {session} {host} {user} {port} {date} {time} {year} {month} {day} {pid}；/ 用于创建子目录。系统不支持的字符替换为 _，文件名以 .log 或 .txt 结尾。可在各会话的“日志”选项卡中单独设置。",
        synonyms: &["log", "template", "file name", "pattern", "naming"],
        needs: Needs::Reconnect,
    },
    SettingDef {
        id: "log_format",
        section: "日志",
        label: "日志格式",
        help: "纯文本：保存显示的文字，移除颜色和控制码。原始数据：逐字节保存接收内容，可用 cat 回放。",
        synonyms: &["log", "plain", "raw", "ansi", "escape", "text"],
        needs: Needs::Reconnect,
    },
    SettingDef {
        id: "log_timestamps",
        section: "日志",
        label: "为每行添加时间戳",
        help: "使用带毫秒的 ISO 8601 格式，支持本地时间或 UTC，仅适用于纯文本日志。",
        synonyms: &["log", "time", "timestamp", "date", "utc", "iso"],
        needs: Needs::Reconnect,
    },
    SettingDef {
        id: "log_if_exists",
        section: "日志",
        label: "日志文件已存在时",
        help: "新建文件：在文件名后追加数字（name-1.log）。追加：续写当前用户的私有文件，每次连接添加标题行；追加模式不按大小拆分日志。",
        synonyms: &["log", "append", "overwrite", "exists", "existing", "putty"],
        needs: Needs::Reconnect,
    },
    SettingDef {
        id: "log_header",
        section: "日志",
        label: "日志开始与结束标记",
        help: "在纯文本日志中记录会话、主机、开始及结束时间。默认开启，追加模式始终开启。远程主机也可能输出类似内容，因此日志记录不构成身份凭证。",
        synonyms: &["log", "header", "footer", "banner", "start", "end"],
        needs: Needs::Reconnect,
    },
    SettingDef {
        id: "log_rotate",
        section: "日志",
        label: "达到指定大小后新建文件",
        help: "轮转不会拆分一行：超过指定大小后，在下一个行尾结束当前文件。",
        synonyms: &["log", "rotate", "rotation", "size", "split", "limit"],
        needs: Needs::Reconnect,
    },
    SettingDef {
        id: "log_lock_input",
        section: "日志",
        label: "日志写入失败时锁定输入",
        help: "日志无法写入（例如磁盘已满或文件夹被移除）时，暂停向会话发送输入，直到重试成功或停止记录日志。",
        synonyms: &["log", "lock", "audit", "compliance", "failure", "block"],
        needs: Needs::Reconnect,
    },
    SettingDef {
        id: "highlight_output",
        section: "终端",
        label: "高亮终端输出",
        help: "高亮错误、警告及连接状态变化，并淡化时间戳。仅处理服务器未着色的文字；全屏程序中停用，复制的文字及日志保持原样。",
        synonyms: &[
            "syntax",
            "keywords",
            "colour",
            "color",
            "errors",
            "warnings",
            "highlighting",
        ],
        needs: Needs::Now,
    },
    SettingDef {
        id: "highlight_rich",
        section: "终端",
        label: "丰富着色",
        help: "类似 MobaXterm，为 IP、MAC 地址、接口名、网址及 ok、running 等状态词着色；网络输出每行可能包含多种颜色。",
        synonyms: &[
            "rich",
            "mobaxterm",
            "addresses",
            "interfaces",
            "urls",
            "colour",
            "color",
        ],
        needs: Needs::Now,
    },
    // TERM-124: PuTTY-style mouse clipboard, opt-in.
    SettingDef {
        id: "copy_on_select",
        section: "终端",
        label: "选中即复制",
        help: "类似 PuTTY，在终端中选中文字并松开鼠标后立即复制，会替换剪贴板内容。关闭时使用 ⌘C（Windows 和 Linux 使用 Ctrl+Shift+C）复制。",
        synonyms: &[
            "putty",
            "copy",
            "select",
            "selection",
            "clipboard",
            "mouse",
            "auto copy",
            "highlight to copy",
        ],
        needs: Needs::Now,
    },
    SettingDef {
        id: "mouse_paste",
        section: "终端",
        label: "鼠标粘贴",
        help: "类似 PuTTY，可使用右键、中键或两者向终端粘贴。多行或包含隐藏字符时仍需按 Enter 确认。生产会话中停用，请使用 ⌘V（Windows 和 Linux 使用 Ctrl+Shift+V）。",
        synonyms: &[
            "putty",
            "paste",
            "right click",
            "middle click",
            "mouse",
            "clipboard",
            "button",
        ],
        needs: Needs::Now,
    },
    SettingDef {
        id: "option_as_meta",
        section: "终端",
        label: crate::platform::key("将 Option 用作 Meta 键", "将 Alt 用作 Meta 键"),
        help: crate::platform::key(
            "按 Option 加其他键时发送 ESC 和对应按键（例如 Option+B 发送 ESC b，在 Shell 中向前移动一个单词）。可只启用一侧，保留另一侧输入 @、€ 等字符。默认关闭。",
            "按 Alt 加其他键时发送 ESC 和对应按键（例如 Alt+B 发送 ESC b，在 Shell 中向前移动一个单词）。默认关闭。",
        ),
        synonyms: &[
            "option", "alt", "meta", "escape", "esc", "emacs", "readline", "word", "modifier",
        ],
        needs: Needs::Now,
    },
    SettingDef {
        id: "files_auto_open",
        section: "文件",
        label: "自动打开文件面板",
        help: "SSH 服务器支持 SFTP 时，文件面板自动连接并展开。",
        synonyms: &["sftp", "browser", "file manager", "auto", "panel", "dock"],
        needs: Needs::Reconnect,
    },
    SettingDef {
        id: "environment_labels",
        section: "主机",
        label: "环境标签",
        help: "除 PROD、STG 和 LAB 外，可自定义环境名称与颜色。标记为生产环境的标签会启用全部生产保护，可在下方编辑。",
        synonyms: &[
            "environment",
            "label",
            "tag",
            "prod",
            "production",
            "colour",
            "color",
            "custom",
            "qa",
            "dev",
            "dr",
        ],
        needs: Needs::Now,
    },
    SettingDef {
        id: "recent",
        section: "主机",
        label: "最近主机",
        help: "在主机列表顶部显示最近打开的会话，仅将会话标识保存在本机。",
        synonyms: &["history", "recent", "last used"],
        needs: Needs::Now,
    },
    SettingDef {
        id: "lock_arrangement",
        section: "主机",
        label: "锁定会话树",
        help: "禁用会话侧栏中的拖动、剪切粘贴、重命名及删除操作，适合共享控制台。",
        synonyms: &[
            "arrangement",
            "drag",
            "drop",
            "freeze",
            "folders",
            "read only",
        ],
        needs: Needs::Now,
    },
    SettingDef {
        id: "rdp_client",
        section: "远程桌面",
        label: "RDP 客户端",
        help: "Built-in: RDP sessions open in a MyXterm tab, with the identity strip and in-pane sign-in; no other app is needed. System app: they open in the RDP app of this computer (Windows App, Remote Desktop Connection, Remmina, FreeRDP). If the chosen one isn't available, the other opens and a note says so. A session's own \u{201c}Open in\u{201d} choice wins. A session that uses an SSH tunnel always opens in the system app. The built-in client has no drives or sound yet.",
        synonyms: &[
            "rdp",
            "remote desktop",
            "windows",
            "windows app",
            "embedded",
            "built-in",
            "mstsc",
            "tab",
        ],
        needs: Needs::Reconnect,
    },
    SettingDef {
        id: "rdp_clipboard",
        section: "远程桌面",
        label: "RDP 标签页剪贴板",
        help: "Copy and paste text between this computer and the remote session. Your text goes to the remote only when it asks while you are working in that tab; text the remote copies reaches your clipboard only right after you used the tab (otherwise \u{201c}Copy remote text\u{201d} appears). PROD hosts get your text only when you paste, and multi-line text needs a second paste press. On macOS, \u{2318}C, \u{2318}X and \u{2318}V are sent as Ctrl. Files (not for PROD hosts): files the remote copies appear as \u{201c}Save N remote files\u{2026}\u{201d} and download only when you choose a folder, never replacing a file; your files go over with \u{201c}Send files\u{2026}\u{201d}, by dropping them on the desktop, or by pasting files copied in Finder or Explorer, and are taken off the remote clipboard when you leave the tab. Folders: not yet.",
        synonyms: &["clipboard", "copy", "paste", "rdp", "remote desktop"],
        needs: Needs::Reconnect,
    },
    // WS-001 / SESS-102 (WORKSPACES_R1): PROD never connects by itself; that is not a setting.
    SettingDef {
        id: "restore_last_session",
        section: "工作区",
        label: "启动时恢复上次会话",
        help: "重新打开上次的标签页，等待手动连接。已打开的标签页（包括未保存的主机和文件夹）记录在 last-session.toml 中，关闭此选项会删除该记录。",
        synonyms: &["reopen", "startup", "tabs", "resume", "session restore"],
        needs: Needs::Now,
    },
    SettingDef {
        id: "connect_restored",
        section: "工作区",
        label: "自动连接恢复的标签页",
        help: "自动连接恢复或批量打开的标签页，每次最多四个。生产会话、含启动命令的会话及未保存主机始终等待手动连接。",
        synonyms: &["auto connect", "reconnect", "cold tabs", "startup"],
        needs: Needs::Now,
    },
    SettingDef {
        id: "open_many_cold",
        section: "工作区",
        label: "打开文件夹或所选会话时暂不连接",
        help: "“全部打开”和“打开所选项”仅添加标签页，等待分别连接。关闭时每次最多连接四个，生产会话始终等待手动连接。",
        synonyms: &["open all", "folder", "bulk", "cold tabs", "many"],
        needs: Needs::Now,
    },
    // APP-101: where everything is kept, and what portable mode means for passwords. Information rows, no control.
    SettingDef {
        id: "data_location",
        section: "安全",
        label: "MyXterm 数据位置",
        help: "保存设置、会话、隧道、日志及已知主机，不保存密码。",
        synonyms: &[
            "portable",
            "usb",
            "data folder",
            "profile",
            "appdata",
            "location",
            "config",
        ],
        needs: Needs::Now,
    },
    SettingDef {
        id: "saved_passwords",
        section: "安全",
        label: "已保存的密码",
        help: "仅保存在本机系统钥匙串中，不写入 MyXterm 文件。",
        synonyms: &[
            "password",
            "keychain",
            "credential manager",
            "secrets",
            "vault",
            "portable",
        ],
        needs: Needs::Now,
    },
    // UPD-001: the full page is Tools → Updates; this row is how Settings finds it.
    SettingDef {
        id: "updates",
        section: "更新",
        label: "检查更新",
        help: "此为本地中文定制版，自动更新已停用。升级官方版本后需重新适配汉化。",
        synonyms: &[
            "update",
            "upgrade",
            "new version",
            "release",
            "preview",
            "beta",
            "auto update",
        ],
        needs: Needs::Now,
    },
];

/// Sections in page order.
const SECTIONS: [&str; 9] = [
    "外观",
    "终端",
    "日志",
    "文件",
    "主机",
    "工作区",
    "远程桌面",
    "安全",
    "更新",
];

/// Whether `def` matches the search: every word must appear in its label, section, help or synonyms.
pub(crate) fn matches(def: &SettingDef, query: &str) -> bool {
    let hay = format!(
        "{} {} {} {}",
        def.label,
        def.section,
        def.help,
        def.synonyms.join(" ")
    )
    .to_lowercase();
    query
        .to_lowercase()
        .split_whitespace()
        .all(|w| hay.contains(w))
}

/// Settings locked by an administrator policy: id → reason. Empty until policy files exist (P1).
#[derive(Default)]
pub(crate) struct Policy {
    pub origin: &'static str,
    pub locked: Vec<(&'static str, &'static str)>,
}

impl Policy {
    pub fn lock_of(&self, id: &str) -> Option<&'static str> {
        self.locked.iter().find(|(i, _)| *i == id).map(|(_, r)| *r)
    }
}

impl Workspace {
    pub(super) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        self.env_labels_init(cx);
        if self.settings_search.is_none() {
            let input = cx.new(|cx| TextInput::new("搜索设置", "", cx).max_len(80));
            self._subs.push(
                cx.subscribe(&input, |_, _, _: &crate::text_input::InputEvent, cx| {
                    cx.notify()
                }),
            );
            self.settings_search = Some(input);
        }
        if self.log_inputs.is_none() {
            let placeholder = crate::app_settings::default_log_folder()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "日志文件夹的完整路径".into());
            let folder = cx.new(|cx| {
                TextInput::new(&placeholder, &self.log_settings.folder, cx)
                    .mono()
                    .first_line_paste()
                    .max_len(1024)
            });
            let template = cx.new(|cx| {
                TextInput::new(
                    myxterm_sessionlog::DEFAULT_TEMPLATE,
                    &self.log_settings.template,
                    cx,
                )
                .mono()
                .first_line_paste()
                .max_len(256)
            });
            self._subs.push(cx.subscribe(
                &folder,
                |ws, input, _: &crate::text_input::InputEvent, cx| {
                    ws.log_settings.folder = input.read(cx).text();
                    ws.save_settings();
                    cx.notify();
                },
            ));
            self._subs.push(cx.subscribe(
                &template,
                |ws, input, _: &crate::text_input::InputEvent, cx| {
                    // Only a valid template is saved; the row shows why another isn't.
                    let t = input.read(cx).text();
                    if myxterm_sessionlog::validate(&t).is_ok() {
                        ws.log_settings.template = t;
                        ws.save_settings();
                    }
                    cx.notify();
                },
            ));
            self.log_inputs = Some((folder, template));
        }
        let i = match self.tabs.iter().position(|t| matches!(t, Tab::Settings)) {
            Some(i) => i,
            None => {
                self.tabs.push(Tab::Settings);
                self.tabs.len() - 1
            }
        };
        self.activate(i, window, cx);
        if let Some(s) = &self.settings_search {
            window.focus(&s.focus_handle(cx), cx);
        }
    }

    /// Whether a setting differs from its default (shows the Reset button).
    fn setting_changed(&self, id: &str) -> bool {
        let d = crate::app_settings::Settings::default();
        match id {
            "theme" => self.theme_choice != d.theme,
            "command_bar_pinned" => self.bar_pinned != d.command_bar_pinned,
            "command_bar_labels" => self.bar_labels != d.command_bar_labels,
            "files_auto_open" => self.files_auto != d.files_auto_open,
            "highlight_output" => self.highlight != d.highlight_output,
            "highlight_rich" => self.highlight_rich != d.highlight_rich,
            "copy_on_select" => self.copy_on_select != d.copy_on_select,
            "mouse_paste" => self.mouse_paste != d.mouse_paste,
            "recent" => !self.recent.is_empty(),
            "log_sessions" => self.log_settings.enabled != d.logging.enabled,
            "log_folder" => self.log_settings.folder != d.logging.folder,
            "log_template" => self.log_settings.template != d.logging.template,
            "log_format" => self.log_settings.format != d.logging.format,
            "log_timestamps" => self.log_settings.timestamps != d.logging.timestamps,
            "log_rotate" => self.log_settings.rotate_mb != d.logging.rotate_mb,
            "log_if_exists" => self.log_settings.if_exists != d.logging.if_exists,
            "log_header" => self.log_settings.header != d.logging.header,
            "log_lock_input" => self.log_settings.lock_input != d.logging.lock_input,
            "lock_arrangement" => self.tree.locked != d.lock_arrangement,
            "rdp_client" => self.rdp_client != d.rdp_client,
            "rdp_clipboard" => self.rdp_clipboard != d.rdp_clipboard,
            "restore_last_session" => self.restore_last != d.restore_last_session,
            "option_as_meta" => self.option_as_meta != d.option_as_meta,
            "connect_restored" => self.connect_restored != d.connect_restored,
            "open_many_cold" => self.open_many_cold != d.open_many_cold,
            _ => false,
        }
    }

    fn reset_setting(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let d = crate::app_settings::Settings::default();
        match id {
            "theme" => return self.set_theme_choice(d.theme, window, cx),
            "command_bar_pinned" => self.bar_pinned = d.command_bar_pinned,
            "command_bar_labels" => self.bar_labels = d.command_bar_labels,
            "files_auto_open" => self.files_auto = d.files_auto_open,
            "rdp_client" => self.rdp_client = d.rdp_client,
            "copy_on_select" => {
                self.copy_on_select = d.copy_on_select;
                crate::terminal_view::set_copy_on_select(self.copy_on_select);
            }
            "mouse_paste" => {
                self.mouse_paste = d.mouse_paste;
                crate::terminal_view::set_mouse_paste(self.mouse_paste);
            }
            "rdp_clipboard" => {
                self.rdp_clipboard = d.rdp_clipboard;
                crate::rdp_view::set_clipboard_allowed(self.rdp_clipboard);
            }
            "restore_last_session" => self.set_restore_last(d.restore_last_session),
            "option_as_meta" => {
                self.option_as_meta = d.option_as_meta;
                crate::terminal_view::set_option_as_meta(self.option_as_meta);
            }
            "connect_restored" => self.connect_restored = d.connect_restored,
            "open_many_cold" => self.open_many_cold = d.open_many_cold,
            "highlight_output" => {
                self.highlight = d.highlight_output;
                crate::terminal_view::set_highlight(self.highlight);
                window.refresh();
            }
            "highlight_rich" => {
                self.highlight_rich = d.highlight_rich;
                crate::terminal_view::set_highlight_rich(self.highlight_rich);
                window.refresh();
            }
            "recent" => self.recent.clear(),
            "log_sessions" => self.log_settings.enabled = d.logging.enabled,
            "log_folder" | "log_template" => {
                let folder = id == "log_folder";
                let value = if folder {
                    d.logging.folder.clone()
                } else {
                    d.logging.template.clone()
                };
                if let Some((f, t)) = self.log_inputs.clone() {
                    let input = if folder { f } else { t };
                    input.update(cx, |i, cx| i.set_text(&value, cx));
                }
                if folder {
                    self.log_settings.folder = value;
                } else {
                    self.log_settings.template = value;
                }
            }
            "log_format" => self.log_settings.format = d.logging.format,
            "log_timestamps" => self.log_settings.timestamps = d.logging.timestamps,
            "log_rotate" => self.log_settings.rotate_mb = d.logging.rotate_mb,
            "log_if_exists" => self.log_settings.if_exists = d.logging.if_exists,
            "log_header" => self.log_settings.header = d.logging.header,
            "log_lock_input" => self.log_settings.lock_input = d.logging.lock_input,
            "lock_arrangement" => {
                if self.tree.locked != d.lock_arrangement {
                    self.toggle_tree_lock(cx);
                }
                return;
            }
            _ => return,
        }
        self.save_settings();
        cx.notify();
    }

    pub(super) fn settings_page(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let query = self
            .settings_search
            .as_ref()
            .map(|s| s.read(cx).text())
            .unwrap_or_default();
        let policy = Policy::default();
        let mut page = div()
            .w(px(size::TOOL_PAGE))
            .max_w_full()
            .px_6()
            .pt_8()
            .pb_8()
            .flex()
            .flex_col()
            .gap_5()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(20.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c(color::TEXT))
                            .child("设置"),
                    )
                    .child(
                        div()
                            .text_color(c(color::TEXT_SECONDARY))
                            .child("设置保存在本机的 settings.toml 中，无需账号，不进行同步。"),
                    ),
            )
            .children(
                self.settings_search
                    .clone()
                    .map(|s| div().max_w(px(420.0)).child(s)),
            );
        let mut any = false;
        for section in SECTIONS {
            let rows: Vec<&SettingDef> = SETTINGS
                .iter()
                .filter(|d| d.section == section && matches(d, &query))
                .collect();
            if rows.is_empty() {
                continue;
            }
            any = true;
            let n = rows.len();
            let mut card = div()
                .rounded(px(size::R_LG))
                .bg(c(color::SURFACE))
                .border_1()
                .border_color(c(color::BORDER))
                .shadow(theme::elevation(1))
                .flex()
                .flex_col();
            let labels_row = rows.iter().any(|d| d.id == "environment_labels");
            for (i, def) in rows.into_iter().enumerate() {
                card = card.child(self.setting_row(def, i + 1 == n, &policy, cx));
            }
            page = page.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(size::UI_TEXT))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c(color::TEXT))
                            .child(section),
                    )
                    .child(card)
                    .when(labels_row, |d| {
                        d.child(
                            div()
                                .pt_2()
                                .text_size(px(size::UI_TEXT))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c(color::TEXT))
                                .child("环境标签"),
                        )
                        .child(self.env_labels_card(cx))
                    }),
            );
        }
        if !any {
            page = page.child(
                div()
                    .pt_8()
                    .flex()
                    .justify_center()
                    .text_color(c(color::TEXT_SECONDARY))
                    .child(format!("没有与“{}”匹配的设置。", query.trim())),
            );
        }
        div()
            .id("settings-page")
            .size_full()
            .overflow_y_scroll()
            .bg(c(color::TERMINAL))
            .flex()
            .justify_center()
            .text_size(px(size::UI_TEXT))
            .child(page)
            .into_any_element()
    }

    fn setting_row(
        &self,
        def: &SettingDef,
        last: bool,
        policy: &Policy,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = def.id;
        let locked = policy.lock_of(id);
        let changed = self.setting_changed(id);
        let control: gpui::AnyElement = match id {
            "theme" => self.theme_segments(locked.is_none(), cx).into_any_element(),
            "command_bar_pinned" => self
                .switch(
                    "set-pin",
                    self.bar_pinned,
                    locked.is_none(),
                    cx,
                    |ws, w, cx| {
                        w.dispatch_action(Box::new(ToggleCommandBar), cx);
                        let _ = ws;
                    },
                )
                .into_any_element(),
            "command_bar_labels" => self
                .switch(
                    "set-labels",
                    self.bar_labels,
                    locked.is_none(),
                    cx,
                    |ws, w, cx| {
                        w.dispatch_action(Box::new(ToggleCommandBarLabels), cx);
                        let _ = ws;
                    },
                )
                .into_any_element(),
            "highlight_output" => self
                .switch(
                    "set-highlight",
                    self.highlight,
                    locked.is_none(),
                    cx,
                    |ws, w, cx| {
                        ws.highlight = !ws.highlight;
                        crate::terminal_view::set_highlight(ws.highlight);
                        ws.save_settings();
                        w.refresh();
                        cx.notify();
                    },
                )
                .into_any_element(),
            "highlight_rich" => self
                .switch(
                    "set-highlight-rich",
                    self.highlight_rich,
                    locked.is_none() && self.highlight,
                    cx,
                    |ws, w, cx| {
                        ws.highlight_rich = !ws.highlight_rich;
                        crate::terminal_view::set_highlight_rich(ws.highlight_rich);
                        ws.save_settings();
                        w.refresh();
                        cx.notify();
                    },
                )
                .into_any_element(),
            "copy_on_select" => self
                .switch(
                    "set-copy-on-select",
                    self.copy_on_select,
                    locked.is_none(),
                    cx,
                    |ws, _, cx| {
                        ws.copy_on_select = !ws.copy_on_select;
                        crate::terminal_view::set_copy_on_select(ws.copy_on_select);
                        ws.save_settings();
                        cx.notify();
                    },
                )
                .into_any_element(),
            "mouse_paste" => self
                .segments(
                    "set-mouse-paste",
                    &["关闭", "鼠标右键", "鼠标中键", "两者"],
                    crate::app_settings::MousePaste::ALL
                        .iter()
                        .position(|c| *c == self.mouse_paste)
                        .unwrap_or(0),
                    locked.is_none(),
                    cx,
                    |ws, i| {
                        ws.mouse_paste = crate::app_settings::MousePaste::ALL
                            .get(i)
                            .copied()
                            .unwrap_or_default();
                        crate::terminal_view::set_mouse_paste(ws.mouse_paste);
                    },
                )
                .into_any_element(),
            "files_auto_open" => self
                .switch(
                    "set-files",
                    self.files_auto,
                    locked.is_none(),
                    cx,
                    |ws, _, cx| {
                        ws.files_auto = !ws.files_auto;
                        ws.save_settings();
                        cx.notify();
                    },
                )
                .into_any_element(),
            "option_as_meta" => {
                use crate::app_settings::OptionAsMeta as O;
                // Left and Right only where the sides can be told apart (macOS); elsewhere Off or On (both Alts).
                if crate::platform::IS_MAC {
                    let at = [O::Off, O::Left, O::Right, O::Both]
                        .iter()
                        .position(|o| *o == self.option_as_meta)
                        .unwrap_or(0);
                    self.segments(
                        "set-option-meta",
                        &["关闭", "左侧", "右侧", "两者"],
                        at,
                        locked.is_none(),
                        cx,
                        |ws, i| {
                            ws.option_as_meta = [O::Off, O::Left, O::Right, O::Both][i.min(3)];
                            crate::terminal_view::set_option_as_meta(ws.option_as_meta);
                        },
                    )
                    .into_any_element()
                } else {
                    self.segments(
                        "set-option-meta",
                        &["关闭", "开启"],
                        usize::from(self.option_as_meta != O::Off),
                        locked.is_none(),
                        cx,
                        |ws, i| {
                            ws.option_as_meta = if i == 1 { O::Both } else { O::Off };
                            crate::terminal_view::set_option_as_meta(ws.option_as_meta);
                        },
                    )
                    .into_any_element()
                }
            }
            "rdp_client" => self
                .segments(
                    "set-rdp-client",
                    &["内置", "系统应用"],
                    usize::from(self.rdp_client == crate::app_settings::RdpClient::System),
                    locked.is_none(),
                    cx,
                    |ws, i| {
                        ws.rdp_client = if i == 1 {
                            crate::app_settings::RdpClient::System
                        } else {
                            crate::app_settings::RdpClient::Builtin
                        };
                    },
                )
                .into_any_element(),
            "rdp_clipboard" => self
                .switch(
                    "set-rdp-clipboard",
                    self.rdp_clipboard,
                    locked.is_none(),
                    cx,
                    |ws, _, cx| {
                        ws.rdp_clipboard = !ws.rdp_clipboard;
                        crate::rdp_view::set_clipboard_allowed(ws.rdp_clipboard);
                        ws.save_settings();
                        cx.notify();
                    },
                )
                .into_any_element(),
            "restore_last_session" => self
                .switch(
                    "set-restore-last",
                    self.restore_last,
                    locked.is_none(),
                    cx,
                    |ws, _, cx| {
                        let on = !ws.restore_last;
                        ws.set_restore_last(on);
                        ws.save_settings();
                        cx.notify();
                    },
                )
                .into_any_element(),
            "connect_restored" => self
                .switch(
                    "set-connect-restored",
                    self.connect_restored,
                    locked.is_none(),
                    cx,
                    |ws, _, cx| {
                        ws.connect_restored = !ws.connect_restored;
                        ws.save_settings();
                        cx.notify();
                    },
                )
                .into_any_element(),
            "open_many_cold" => self
                .switch(
                    "set-open-cold",
                    self.open_many_cold,
                    locked.is_none(),
                    cx,
                    |ws, _, cx| {
                        ws.open_many_cold = !ws.open_many_cold;
                        ws.save_settings();
                        cx.notify();
                    },
                )
                .into_any_element(),
            "lock_arrangement" => self
                .switch(
                    "set-tree-lock",
                    self.tree.locked,
                    locked.is_none(),
                    cx,
                    |ws, _, cx| ws.toggle_tree_lock(cx),
                )
                .into_any_element(),
            "recent" => div()
                .text_color(c(color::TEXT_SECONDARY))
                .child(format!("已保存：{}", self.recent.len()))
                .into_any_element(),
            "log_sessions" => self
                .switch(
                    "set-log",
                    self.log_settings.enabled,
                    locked.is_none(),
                    cx,
                    |ws, _, cx| {
                        ws.log_settings.enabled = !ws.log_settings.enabled;
                        ws.save_settings();
                        cx.notify();
                    },
                )
                .into_any_element(),
            "log_lock_input" => self
                .switch(
                    "set-log-lock",
                    self.log_settings.lock_input,
                    locked.is_none(),
                    cx,
                    |ws, _, cx| {
                        ws.log_settings.lock_input = !ws.log_settings.lock_input;
                        ws.save_settings();
                        cx.notify();
                    },
                )
                .into_any_element(),
            "log_folder" | "log_template" => {
                let input = self.log_inputs.as_ref().map(|(f, t)| {
                    if id == "log_folder" {
                        f.clone()
                    } else {
                        t.clone()
                    }
                });
                let error = match (id, &input) {
                    ("log_template", Some(t)) => myxterm_sessionlog::validate(&t.read(cx).text())
                        .err()
                        .map(|e| e.to_string()),
                    ("log_folder", _) => self.log_settings.root().err(),
                    _ => None,
                };
                div()
                    .w(px(300.0))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(input)
                    .when_some(error, |d, e| {
                        d.child(
                            div()
                                .text_size(px(size::UI_SECONDARY))
                                .text_color(c(color::ERROR))
                                .child(e),
                        )
                    })
                    .into_any_element()
            }
            "log_format" => self
                .segments(
                    "set-log-format",
                    &["纯文本", "原始数据"],
                    usize::from(self.log_settings.format == LogFormat::Raw),
                    locked.is_none(),
                    cx,
                    |ws, i| {
                        ws.log_settings.format = if i == 1 {
                            LogFormat::Raw
                        } else {
                            LogFormat::Plain
                        };
                    },
                )
                .into_any_element(),
            "log_timestamps" => self
                .segments(
                    "set-log-time",
                    &["关闭", "本地", "UTC"],
                    match self.log_settings.timestamps {
                        LogStamps::Off => 0,
                        LogStamps::Local => 1,
                        LogStamps::Utc => 2,
                    },
                    locked.is_none(),
                    cx,
                    |ws, i| {
                        ws.log_settings.timestamps = match i {
                            1 => LogStamps::Local,
                            2 => LogStamps::Utc,
                            _ => LogStamps::Off,
                        };
                    },
                )
                .into_any_element(),
            "log_if_exists" => self
                .segments(
                    "set-log-exists",
                    &["新建文件", "追加"],
                    usize::from(
                        self.log_settings.if_exists == myxterm_sessions::LogIfExists::Append,
                    ),
                    locked.is_none(),
                    cx,
                    |ws, i| {
                        ws.log_settings.if_exists = if i == 1 {
                            myxterm_sessions::LogIfExists::Append
                        } else {
                            myxterm_sessions::LogIfExists::New
                        };
                    },
                )
                .into_any_element(),
            "log_header" => self
                .switch(
                    "set-log-header",
                    self.log_settings.header,
                    locked.is_none(),
                    cx,
                    |ws, _, cx| {
                        ws.log_settings.header = !ws.log_settings.header;
                        ws.save_settings();
                        cx.notify();
                    },
                )
                .into_any_element(),
            "log_rotate" => self
                .segments(
                    "set-log-rotate",
                    &["从不", "10 MB", "100 MB", "1 GB"],
                    LOG_ROTATE_MB
                        .iter()
                        .position(|m| *m == self.log_settings.rotate_mb)
                        .unwrap_or(0),
                    locked.is_none(),
                    cx,
                    |ws, i| {
                        ws.log_settings.rotate_mb = LOG_ROTATE_MB[i.min(LOG_ROTATE_MB.len() - 1)]
                    },
                )
                .into_any_element(),
            "data_location" => div()
                .w(px(300.0))
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .items_center()
                        .text_color(c(color::TEXT))
                        .child(crate::about::install_kind()),
                )
                .child(
                    div()
                        .font_family(theme::MONO_FONT)
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::TEXT_SECONDARY))
                        .child(crate::about::data_location()),
                )
                .when_some(myxterm_paths::layout().read_only(), |d, why| {
                    d.child(
                        div()
                            .text_size(px(size::UI_SECONDARY))
                            .text_color(c(color::WARN))
                            .child(why.to_string()),
                    )
                })
                .when_some(myxterm_paths::layout().portable_note(), |d, note| {
                    d.child(
                        div()
                            .text_size(px(size::UI_SECONDARY))
                            .text_color(c(crate::about::portable_note_color()))
                            .child(note.to_string()),
                    )
                })
                .into_any_element(),
            "saved_passwords" => div()
                .w(px(300.0))
                .text_size(px(size::UI_SECONDARY))
                .when(myxterm_paths::is_portable(), |d| {
                    d.text_color(c(color::WARN))
                        .child(crate::about::PORTABLE_PASSWORDS)
                })
                .when(!myxterm_paths::is_portable(), |d| {
                    d.text_color(c(color::TEXT_SECONDARY))
                        .child(crate::credentials_view::store_name_title())
                })
                .into_any_element(),
            "updates" => div()
                .flex()
                .items_center()
                .gap_3()
                .child(div().text_color(c(color::TEXT_SECONDARY)).child(
                    match self.upd.state.consent {
                        myxterm_update::schedule::Consent::Undecided => "尚未选择".to_string(),
                        myxterm_update::schedule::Consent::Off => "关闭".to_string(),
                        myxterm_update::schedule::Consent::On => {
                            self.upd.state.frequency.label().to_string()
                        }
                    },
                ))
                .child(
                    Self::button_kind("set-updates", "", "打开更新页面", ButtonKind::Secondary)
                        .on_click(cx.listener(|ws, _, window, cx| ws.open_updates(window, cx))),
                )
                .into_any_element(),
            "environment_labels" => div()
                .text_color(c(color::TEXT_SECONDARY))
                .child(
                    match myxterm_sessions::env_labels::installed().labels().len() {
                        0 => "尚无自定义项".to_string(),
                        1 => "1 个标签".to_string(),
                        n => format!("{n} 个标签"),
                    },
                )
                .into_any_element(),
            "terminal_font" => div()
                .font_family(theme::MONO_FONT)
                .text_color(c(color::TEXT_SECONDARY))
                .child("JetBrains Mono")
                .into_any_element(),
            _ => div()
                .text_color(c(color::TEXT_SECONDARY))
                .child("跟随系统")
                .into_any_element(),
        };
        let marker = match def.needs {
            Needs::Now => None,
            Needs::Reconnect => Some("对新建会话生效"),
            Needs::Restart => Some("需要重启"),
        };
        div()
            .min_h(px(56.0))
            .px_4()
            .py_3()
            .flex()
            .items_center()
            .gap_4()
            .when(!last, |d| d.border_b_1().border_color(c(color::SEPARATOR)))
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
                            .items_center()
                            .gap_2()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(c(color::TEXT))
                            .child(def.label)
                            .when_some(marker, |d, m| {
                                d.child(
                                    div()
                                        .text_size(px(size::UI_SECONDARY))
                                        .font_weight(FontWeight::NORMAL)
                                        .text_color(c(color::TEXT_TERTIARY))
                                        .child(m),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(size::UI_SECONDARY))
                            .text_color(c(color::TEXT_SECONDARY))
                            .child(def.help),
                    )
                    .when_some(locked, |d, why| {
                        d.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .text_size(px(size::UI_SECONDARY))
                                .text_color(c(color::WARN))
                                .child(icon("lock", 12.0, color::WARN))
                                .child(format!("已由 {} 锁定：{why}", policy.origin)),
                        )
                    }),
            )
            .when(changed && locked.is_none(), |d| {
                d.child(
                    Self::button_kind(
                        SETTING_RESET_IDS[SETTINGS.iter().position(|s| s.id == id).unwrap_or(0)],
                        "refresh",
                        if id == "recent" { "清空" } else { "重置" },
                        ButtonKind::Ghost,
                    )
                    .on_click(
                        cx.listener(move |ws, _, window, cx| ws.reset_setting(id, window, cx)),
                    ),
                )
            })
            .child(div().flex_none().child(control))
    }

    fn theme_segments(&self, enabled: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let mut track = div()
            .flex()
            .p(px(2.0))
            .gap(px(2.0))
            .rounded(px(size::R_LG))
            .bg(c(theme::segment_track()))
            .when(!enabled, |d| d.opacity(0.45));
        for (sid, choice, ic, label) in [
            (
                "set-theme-system",
                ThemeChoice::System,
                "monitor",
                "跟随系统",
            ),
            ("set-theme-dark", ThemeChoice::Dark, "moon", "深色"),
            ("set-theme-light", ThemeChoice::Light, "sun", "浅色"),
            (
                "set-theme-hc",
                ThemeChoice::HighContrast,
                "contrast",
                "高对比度",
            ),
        ] {
            let on = self.theme_choice == choice;
            track = track.child(
                focusable(div().id(sid))
                    .h(px(26.0))
                    .px(px(10.0))
                    .flex()
                    .items_center()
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
                    .when(enabled, |d| {
                        d.on_click(cx.listener(move |ws, _, window, cx| {
                            ws.set_theme_choice(choice, window, cx)
                        }))
                    })
                    .child(icon(
                        ic,
                        14.0,
                        if on {
                            color::ACCENT
                        } else {
                            color::TEXT_TERTIARY
                        },
                    ))
                    .child(label),
            );
        }
        track
    }

    /// A segmented choice (like the theme picker); `pick` sets the setting, which is then saved.
    pub(super) fn segments(
        &self,
        group: &'static str,
        labels: &[&'static str],
        selected: usize,
        enabled: bool,
        cx: &mut Context<Self>,
        pick: fn(&mut Workspace, usize),
    ) -> impl IntoElement {
        // Wraps instead of running past its card in narrow windows (five update frequencies, owner report).
        let mut track = div()
            .flex()
            .flex_wrap()
            .p(px(2.0))
            .gap(px(2.0))
            .rounded(px(size::R_LG))
            .bg(c(theme::segment_track()))
            .when(!enabled, |d| d.opacity(0.45));
        for (i, label) in labels.iter().enumerate() {
            let on = i == selected;
            track = track.child(
                focusable(div().id((group, i)))
                    .h(px(26.0))
                    .px(px(10.0))
                    .flex()
                    .items_center()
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
                    .when(enabled, |d| {
                        d.on_click(cx.listener(move |ws, _, _, cx| {
                            pick(ws, i);
                            ws.save_settings();
                            cx.notify();
                        }))
                    })
                    .child(*label),
            );
        }
        track
    }

    /// An on/off switch: 36 × 20 track, accent fill when on (DES-007 accent discipline: checked = accent).
    pub(super) fn switch(
        &self,
        id: &'static str,
        on: bool,
        enabled: bool,
        cx: &mut Context<Self>,
        toggle: fn(&mut Workspace, &mut Window, &mut Context<Workspace>),
    ) -> impl IntoElement {
        focusable(div().id(id))
            .w(px(36.0))
            .h(px(20.0))
            .flex_none()
            .rounded_full()
            .p(px(2.0))
            .flex()
            .when(on, |d| d.justify_end().bg(c(color::ACCENT_FILL)))
            .when(!on, |d| {
                d.bg(c(color::HOVER))
                    .border_1()
                    .border_color(c(color::CONTROL_BORDER))
            })
            .when(!enabled, |d| d.opacity(0.45))
            .when(enabled, |d| {
                d.cursor_pointer()
                    .on_click(cx.listener(move |ws, _, window, cx| toggle(ws, window, cx)))
            })
            .child(
                div()
                    .size(px(if on { 16.0 } else { 14.0 }))
                    .rounded_full()
                    .bg(c(if on {
                        color::ON_ACCENT
                    } else {
                        color::TEXT_SECONDARY
                    })),
            )
    }
}

/// Element ids of the per-row Reset buttons, in [`SETTINGS`] order.
const SETTING_RESET_IDS: [&str; 31] = [
    "reset-theme",
    "reset-pin",
    "reset-labels",
    "reset-ui-font",
    "reset-term-font",
    "reset-log",
    "reset-log-folder",
    "reset-log-template",
    "reset-log-format",
    "reset-log-time",
    "reset-log-exists",
    "reset-log-header",
    "reset-log-rotate",
    "reset-log-lock",
    "reset-highlight",
    "reset-highlight-rich",
    "reset-copy-on-select",
    "reset-mouse-paste",
    "reset-option-meta",
    "reset-files",
    "reset-env-labels",
    "reset-recent",
    "reset-tree-lock",
    "reset-rdp-tab",
    "reset-rdp-clipboard",
    "reset-restore-last",
    "reset-connect-restored",
    "reset-open-cold",
    "reset-data-location",
    "reset-saved-passwords",
    "reset-updates",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_setting_is_findable_by_its_label_and_each_synonym() {
        for d in &SETTINGS {
            assert!(matches(d, d.label), "{} by its label", d.id);
            for s in d.synonyms {
                assert!(matches(d, s), "{} by synonym {s}", d.id);
            }
        }
    }

    #[test]
    fn font_finds_both_the_interface_and_the_terminal_font() {
        let hits: Vec<&str> = SETTINGS
            .iter()
            .filter(|d| matches(d, "font"))
            .map(|d| d.id)
            .collect();
        assert!(
            hits.contains(&"ui_font") && hits.contains(&"terminal_font"),
            "{hits:?}"
        );
    }

    #[test]
    fn search_is_word_wise_and_case_insensitive() {
        let d = SETTINGS
            .iter()
            .find(|d| d.id == "files_auto_open")
            .expect("row");
        assert!(matches(d, "SFTP auto"));
        assert!(!matches(d, "sftp zzz"));
        assert!(matches(d, ""), "empty query shows everything");
    }

    #[test]
    fn ids_are_unique_and_every_section_is_listed() {
        let mut ids: Vec<&str> = SETTINGS.iter().map(|d| d.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), SETTINGS.len());
        for d in &SETTINGS {
            assert!(
                SECTIONS.contains(&d.section),
                "{} in unknown section {}",
                d.id,
                d.section
            );
        }
        assert_eq!(SETTING_RESET_IDS.len(), SETTINGS.len());
    }

    #[test]
    fn a_policy_lock_names_its_setting_and_reason() {
        let p = Policy {
            origin: "policy test",
            locked: vec![("files_auto_open", "set by your administrator")],
        };
        assert_eq!(
            p.lock_of("files_auto_open"),
            Some("set by your administrator")
        );
        assert_eq!(p.lock_of("theme"), None);
    }

    /// TERM-014: every logging option has a row in its own section, findable by "log".
    #[test]
    fn logging_rows_are_in_the_logging_section_and_found_by_log() {
        let rows: Vec<&str> = SETTINGS
            .iter()
            .filter(|d| d.section == "日志")
            .map(|d| d.id)
            .collect();
        assert_eq!(
            rows,
            [
                "log_sessions",
                "log_folder",
                "log_template",
                "log_format",
                "log_timestamps",
                "log_if_exists",
                "log_header",
                "log_rotate",
                "log_lock_input"
            ]
        );
        for id in rows {
            let d = SETTINGS.iter().find(|d| d.id == id).expect("row");
            assert!(matches(d, "log"), "{id}");
            assert_eq!(d.needs, Needs::Reconnect, "{id} applies to new logs");
        }
    }

    #[test]
    fn only_rows_whose_change_waits_say_so() {
        let restart: Vec<&str> = SETTINGS
            .iter()
            .filter(|d| d.needs == Needs::Restart)
            .map(|d| d.id)
            .collect();
        assert_eq!(restart, ["ui_font"]);
    }

    /// APP-101: where the data is and what happens to passwords are found by what people type.
    #[test]
    fn portable_and_password_questions_find_the_security_rows() {
        let hits = |q: &str| -> Vec<&str> {
            SETTINGS
                .iter()
                .filter(|d| matches(d, q))
                .map(|d| d.id)
                .collect()
        };
        assert_eq!(hits("portable"), ["data_location", "saved_passwords"]);
        assert!(hits("usb").contains(&"data_location"));
        assert!(hits("password").contains(&"saved_passwords"));
        assert!(hits("keychain").contains(&"saved_passwords"));
    }
}
