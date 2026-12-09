//! About tab (DES-002 §9): program information and the developer credit. Zero network calls;
//! links open in the system browser only on an explicit click.

use crate::theme::{c, color, size};
use gpui::{ClipboardItem, Context, FontWeight, Role, Window, div, img, prelude::*, px};

pub const NAME: &str = "MyXterm 中文版";
pub const DEVELOPER: &str = "Pavel Stegnii";
pub const EMAIL: &str = "p.s.adramelech@gmail.com";
pub const WEBSITE: &str = "https://myxterm.org";
pub const REPOSITORY: &str = "https://github.com/adramelech/MyXterm";
pub const LICENSE: &str = "Apache-2.0";
pub const STATEMENT: &str = "永久免费开源。无需账号，不收集遥测数据。";
/// Desktop id: the Linux desktop file name, the Wayland app_id / X11 WM_CLASS and the macOS bundle id.
pub const APP_ID: &str = "org.myxterm.MyXterm.zhCN";

/// The release workflow sets `MYXTERM_VERSION` from the tag (`v0.4.0` gives `0.4.0`, a branch build
/// `0.0.0-dev+<commit>`) so the binary reports the same version as its package; other builds use the crate version.
pub fn version() -> &'static str {
    option_env!("MYXTERM_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
}

pub fn commit() -> &'static str {
    option_env!("MYXTERM_COMMIT").unwrap_or("dev")
}

/// What portable mode means for saved passwords (APP-101): shown in Settings › Security and on the Credentials page.
pub const PORTABLE_PASSWORDS: &str =
    "已存密码仅保存在本机的系统钥匙串中，不会写入便携目录。未来的加密保险库文件将支持携带密码。";

/// "Installed" / "Microsoft Store" / "Portable" for About and version info.
pub fn install_kind() -> &'static str {
    let l = myxterm_paths::layout();
    match (l.is_portable(), l.read_only().is_some()) {
        (false, _) if l.is_store_build() => "Microsoft Store",
        (false, _) => "已安装",
        (true, false) => "便携模式",
        (true, true) => "便携模式（只读）",
    }
}

/// The About page's Updates row: the Store build is updated by the Store (ADR-0012).
pub fn updates_line() -> &'static str {
    if myxterm_paths::is_store_build() {
        myxterm_update::target::STORE_UPDATES
    } else {
        "本地中文定制版；自动更新已停用，升级时需重新适配汉化。"
    }
}

/// Where settings, sessions and logs are kept, for About and Settings › Security.
pub fn data_location() -> String {
    let l = myxterm_paths::layout();
    l.portable_root().or(l.config_dir()).map_or_else(
        || "不可用（没有用户主目录）".into(),
        |p| p.display().to_string(),
    )
}

/// The colour of [`myxterm_paths::Layout::portable_note`] (macOS, BUG-071): a warning when a marker file was found
/// and ignored (the user asked for portable mode), plain secondary text when it is only information.
pub fn portable_note_color() -> u32 {
    if myxterm_paths::layout().marker_ignored() {
        color::WARN
    } else {
        color::TEXT_SECONDARY
    }
}

/// The status bar PORTABLE plate's tooltip.
pub fn portable_tooltip() -> String {
    let l = myxterm_paths::layout();
    let mut t = format!(
        "Portable mode: settings, sessions, logs and known hosts are kept in {}. Nothing is written to this computer's profile. {PORTABLE_PASSWORDS}",
        data_location()
    );
    if let Some(why) = l.read_only() {
        t = format!("{why} {t}");
    }
    t
}

/// Exactly what "Copy version info" puts on the clipboard: no hostnames, usernames or locale.
pub fn version_info() -> String {
    format!(
        "{NAME} {} ({}, {})\nOS: {} {}\nArch: {}\nRenderer: GPUI (Metal, runtime shaders)\nEngine: alacritty_terminal 0.26 (interim, ADR-0002)",
        version(),
        commit(),
        install_kind(),
        std::env::consts::OS,
        macos_version(),
        std::env::consts::ARCH
    )
}

fn macos_version() -> String {
    std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .env_remove("BW_SESSION")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

pub struct AboutView {
    copied: bool,
}

impl AboutView {
    pub fn new() -> AboutView {
        AboutView { copied: false }
    }
}

/// One row of the details card: label column, value, hairline below (DES-007 page conventions).
fn row(label: &'static str, value: impl IntoElement, last: bool) -> impl IntoElement {
    div()
        .min_h(px(40.0))
        .px_4()
        .py_2()
        .flex()
        .items_center()
        .gap_4()
        .when(!last, |d| d.border_b_1().border_color(c(color::SEPARATOR)))
        .child(
            div()
                .w(px(120.0))
                .flex_none()
                .text_color(c(color::TEXT_TERTIARY))
                .child(label),
        )
        .child(div().flex_1().min_w_0().child(value))
}

fn link(id: &'static str, text: &'static str, url: &'static str) -> impl IntoElement {
    crate::workspace::focusable(div().id(id))
        .rounded(px(size::R_SM))
        .text_color(c(color::ACCENT))
        .cursor_pointer()
        .hover(|s| s.underline())
        .on_click(move |_, _, cx| cx.open_url(url))
        .child(text)
}

impl Render for AboutView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::workspace::{ButtonKind, Workspace};
        div()
            .id("about-page")
            .size_full()
            .overflow_y_scroll()
            .bg(c(color::TERMINAL))
            .flex()
            .justify_center()
            .text_size(px(size::UI_TEXT))
            .text_color(c(color::TEXT))
            .child(
                div()
                    .w(px(600.0))
                    .max_w_full()
                    .px_6()
                    .pt(px(48.0))
                    .pb_8()
                    .flex()
                    .flex_col()
                    .gap_5()
                    // Header: mark, name, tagline, version tag.
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_4()
                            // The app icon (APP-102) as drawn: it has its own rounded tile and shading, so no
                            // background, corners or shadow here. Dark in every theme by design.
                            .child(
                                div()
                                    .id("about-icon")
                                    .role(Role::Image)
                                    .aria_label(NAME)
                                    .size(px(56.0))
                                    .flex_none()
                                    .child(img(crate::assets::APP_ICON).size_full()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_size(px(24.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .child(NAME),
                                            )
                                            .child(crate::workspace::plate(
                                                format!("v{}", version()),
                                                color::ACCENT,
                                                false,
                                            )),
                                    )
                                    .child(
                                        div()
                                            .text_color(c(color::TEXT_SECONDARY))
                                            .child("适用于 macOS、Windows 和 Linux 的远程基础设施工作台"),
                                    ),
                            ),
                    )
                    // The promise.
                    .child(
                        div()
                            .px_4()
                            .py_3()
                            .rounded(px(size::R_LG))
                            .bg(crate::theme::tint(color::OK))
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_color(c(color::OK))
                            .font_weight(FontWeight::MEDIUM)
                            .child(crate::assets::icon("check", 16.0, color::OK))
                            .child(STATEMENT),
                    )
                    // Details card.
                    .child(
                        div()
                            .rounded(px(size::R_LG))
                            .bg(c(color::SURFACE))
                            .border_1()
                            .border_color(c(color::BORDER))
                            .shadow(crate::theme::elevation(1))
                            .flex()
                            .flex_col()
                            .child(row(
                                "版本",
                                div()
                                    .font_family(crate::theme::MONO_FONT)
                                    .child(format!("{} ({})", version(), commit())),
                                false,
                            ))
                            .child(row(
                                "数据",
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(install_kind())
                                            .when(myxterm_paths::is_portable(), |d| {
                                                d.child(crate::workspace::plate(
                                                    "PORTABLE".into(),
                                                    if myxterm_paths::layout().read_only().is_some() {
                                                        color::WARN
                                                    } else {
                                                        color::LOCAL
                                                    },
                                                    false,
                                                ))
                                            }),
                                    )
                                    .child(
                                        div()
                                            .font_family(crate::theme::MONO_FONT)
                                            .text_size(px(size::UI_SECONDARY))
                                            .text_color(c(color::TEXT_SECONDARY))
                                            .child(data_location()),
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
                                                .text_color(c(portable_note_color()))
                                                .child(note.to_string()),
                                        )
                                    }),
                                false,
                            ))
                            .child(row(
                                "更新",
                                div()
                                    .text_color(c(color::TEXT_SECONDARY))
                                    .child(updates_line()),
                                false,
                            ))
                            .child(row("开发者", div().font_weight(FontWeight::MEDIUM).child(DEVELOPER), false))
                            .child(row("联系方式", link("about-mail", EMAIL, "mailto:p.s.adramelech@gmail.com"), false))
                            .child(row("官方网站", link("about-web", WEBSITE, WEBSITE), false))
                            .child(row("源代码", link("about-repo", REPOSITORY, REPOSITORY), false))
                            .child(row("许可证", div().child(LICENSE), true)),
                    )
                    // Actions.
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                Workspace::button_kind(
                                    "copy-version",
                                    if self.copied { "check" } else { "copy" },
                                    if self.copied { "已复制" } else { "复制版本信息" },
                                    ButtonKind::Secondary,
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(version_info()));
                                    this.copied = true;
                                    cx.notify();
                                })),
                            )
                            .child(
                                Workspace::button_kind("about-issues", "status-error", "Report an issue", ButtonKind::Ghost)
                                    .on_click(|_, _, cx| cx.open_url("https://github.com/adramelech/MyXterm/issues")),
                            ),
                    )
                    // What "Copy version info" copied, shown once it has (R2 #17): a plain mono paragraph, no third
                    // container treatment, and no repeat of the table above until it is asked for.
                    .when(self.copied, |d| {
                        d.child(
                            div()
                                .font_family(crate::theme::MONO_FONT)
                                .text_size(px(size::UI_SECONDARY))
                                .text_color(c(color::TEXT_TERTIARY))
                                .child(version_info()),
                        )
                    })
                    .child(
                        div()
                            .text_size(px(size::UI_SECONDARY))
                            .text_color(c(color::TEXT_TERTIARY))
                            .child("Security issues: SECURITY.md (private advisories). Third-party licences: THIRD_PARTY_LICENSES.md (JetBrains Mono, OFL-1.1; russh, Apache-2.0, modified copy in third_party/russh)."),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    /// APP-101: "Copy version info" says installed or portable, but never the data path (it can contain a user name).
    #[test]
    fn version_info_names_the_mode_but_not_the_data_path() {
        let v = super::version_info();
        assert!(v.contains("已安装") || v.contains("便携模式"), "{v}");
        assert!(!v.contains(&super::data_location()), "{v}");
        assert!(super::portable_tooltip().contains(super::PORTABLE_PASSWORDS));
    }
}
