//! Session > Import from MobaXterm / PuTTY / SecureCRT (REG-025, MOBA-129): read and parse the chosen file or folder,
//! show what would be saved (counts, folders, what is skipped and why), and write only after Import (RC1 S12.01: the
//! import used to be saved as soon as the file was chosen, with the counts only in a toast afterwards). Passwords are
//! never read from the import file; imported log settings can't point outside the app's log folder.

use super::*;
use myxterm_sessions::mobaxterm::Skipped;

/// A parsed import waiting for Import / Cancel. Nothing of it is saved until then.
#[derive(Clone)]
pub(super) struct PendingImport {
    pub source: ImportSource,
    pub entries: Vec<Entry>,
    pub skipped: Vec<Skipped>,
    pub unsupported: Vec<String>,
    pub passwords: usize,
}

/// The summary's lines, before anything is saved. `preview`: what the store would do with the entries.
pub(super) fn summary_lines(
    p: &PendingImport,
    preview: &myxterm_sessions::ImportPreview,
) -> Vec<String> {
    let n = preview.counts.added;
    let mut lines = Vec::new();
    let folders = &preview.folders;
    let mut first = format!("{} new SSH {}", n, plural(n, "session", "sessions"));
    if folders.is_empty() {
        first.push_str(", at the top level.");
    } else {
        let names: Vec<String> = folders.iter().take(3).map(|f| f.join(" / ")).collect();
        let more = folders.len().saturating_sub(3);
        first.push_str(&format!(
            " in {} {}: {}{}.",
            folders.len(),
            plural(folders.len(), "folder", "folders"),
            names.join(", "),
            if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            }
        ));
    }
    lines.push(first);
    let dup = preview.counts.duplicates;
    if dup > 0 {
        lines.push(format!(
            "{dup} already saved: left as {}.",
            if dup == 1 { "it is" } else { "they are" }
        ));
    }
    if !p.skipped.is_empty() {
        // "2 RDP, 1 Telnet, 1 malformed", most first, then by name.
        let mut kinds: std::collections::BTreeMap<&str, usize> = Default::default();
        for s in &p.skipped {
            *kinds.entry(s.kind.as_str()).or_default() += 1;
        }
        let mut kinds: Vec<(&str, usize)> = kinds.into_iter().collect();
        kinds.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        let list: Vec<String> = kinds.iter().map(|(k, c)| format!("{c} {k}")).collect();
        lines.push(format!(
            "{} skipped ({}): only SSH sessions are imported for now.",
            p.skipped.len(),
            list.join(", ")
        ));
    }
    if !p.unsupported.is_empty() {
        let shown: Vec<&str> = p.unsupported.iter().take(3).map(String::as_str).collect();
        let more = p.unsupported.len().saturating_sub(3);
        lines.push(format!(
            "Not applied: {}{}.",
            shown.join("; "),
            if more > 0 {
                format!("; and {more} more")
            } else {
                String::new()
            }
        ));
    }
    let logs = preview.counts.log_reset;
    if logs > 0 {
        lines.push(format!(
            "{logs} log {} outside the app's log folder: reset to it.",
            plural(logs, "setting pointed", "settings pointed")
        ));
    }
    lines.push(if p.passwords > 0 {
        format!(
            "{} saved {} in the file {} not read: add them as credentials.",
            p.passwords,
            plural(p.passwords, "password", "passwords"),
            if p.passwords == 1 { "was" } else { "were" }
        )
    } else {
        "不会导入密码。".to_string()
    });
    lines
}

fn plural(n: usize, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 { one } else { many }
}

impl Workspace {
    pub(super) fn import_mobaxterm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.import_sessions(ImportSource::MobaXterm, window, cx)
    }

    /// File > Import: MobaXterm (.mxtsessions / MobaXterm.ini), PuTTY (registry export .reg, or the ~/.putty
    /// sessions folder), SecureCRT (XML export, or its Config folder). Parsed off the UI thread, then summarised.
    pub(super) fn import_sessions(
        &mut self,
        source: ImportSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.menu = None;
        let (files, directories, prompt) = match source {
            ImportSource::MobaXterm => (true, false, "导入 MobaXterm 会话"),
            ImportSource::Putty => (true, true, "导入 PuTTY 会话（.reg 文件或会话目录）"),
            ImportSource::SecureCrt => {
                (true, true, "导入 SecureCRT 会话（XML 文件或 Config 目录）")
            }
        };
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files,
            directories,
            multiple: false,
            prompt: Some(prompt.into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            use myxterm_sessions::{mobaxterm, putty, securecrt};
            let parsed: Result<PendingImport, String> = match source {
                ImportSource::MobaXterm => std::fs::read(&path)
                    .map_err(|e| format!("Couldn't read {}: {e}", path.display()))
                    .map(|bytes| {
                        let p = mobaxterm::parse(&mobaxterm::decode_bytes(&bytes));
                        PendingImport {
                            source,
                            entries: p.entries,
                            skipped: p.skipped,
                            unsupported: p.unsupported_fields,
                            passwords: 0,
                        }
                    }),
                ImportSource::Putty | ImportSource::SecureCrt => {
                    let result = if path.is_dir() {
                        match source {
                            ImportSource::Putty => putty::parse_unix_dir(&path),
                            _ => securecrt::parse_ini_dir(&path),
                        }
                    } else {
                        match std::fs::read(&path) {
                            Err(e) => {
                                let _ = this.update(cx, |ws, cx| {
                                    ws.banner =
                                        Some(format!("Couldn't read {}: {e}", path.display()));
                                    cx.notify();
                                });
                                return;
                            }
                            Ok(bytes) => match source {
                                ImportSource::Putty => putty::parse_reg(&bytes),
                                _ => securecrt::parse_xml(&bytes),
                            },
                        }
                    };
                    result
                        .map(|p| PendingImport {
                            source,
                            entries: p.entries,
                            skipped: p.skipped,
                            unsupported: p.unsupported_fields,
                            passwords: p.saved_passwords,
                        })
                        .map_err(|e| format!("Couldn't import {}: {e}", path.display()))
                }
            };
            let _ = this.update_in(cx, |ws, window, cx| match parsed {
                Ok(p) => ws.ask_import(p, window, cx),
                Err(e) => {
                    ws.banner = Some(e);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Shows what the import would save, with Import / Cancel (Cancel has the keyboard). Nothing new to save: says
    /// so and asks nothing.
    fn ask_import(&mut self, p: PendingImport, window: &mut Window, cx: &mut Context<Self>) {
        let Some(store) = self.store.as_ref() else {
            self.banner = Some("已保存的会话当前不可用。".into());
            cx.notify();
            return;
        };
        let preview = store.import_preview(&p.entries);
        let n = preview.counts.added;
        if n == 0 {
            let mut m = format!(
                "{} import: nothing new to save ({} already saved, {} skipped).",
                p.source.name(),
                preview.counts.duplicates,
                p.skipped.len()
            );
            if p.passwords > 0 {
                m.push_str(" 不会导入密码。");
            }
            self.info = Some(m);
            cx.notify();
            return;
        }
        self.ask(
            sidebar_tree::Confirm {
                title: format!(
                    "Import {n} {} from {}?",
                    plural(n, "session", "sessions"),
                    p.source.name()
                ),
                lines: summary_lines(&p, &preview),
                prod: 0,
                button: format!("导入 {n} 项"),
                action: sidebar_tree::ConfirmAction::Import(Box::new(p)),
                on_confirm: false,
            },
            window,
            cx,
        );
    }

    /// Import pressed: one write, then the counts as a toast (or the error as a banner).
    pub(super) fn finish_import(&mut self, p: PendingImport, cx: &mut Context<Self>) {
        let PendingImport {
            source,
            entries,
            skipped,
            unsupported,
            passwords,
        } = p;
        let (skipped, unsupported) = (skipped.len(), unsupported.len());
        let message = match self.store.as_mut().map(|s| s.import(entries)) {
            Some(Ok((added, dup))) => {
                let mut m = format!(
                    "{} import: {added} SSH session{} added, {dup} already present, {skipped} skipped (other session types come later), {unsupported} unsupported setting{} not applied.",
                    source.name(),
                    if added == 1 { "" } else { "s" },
                    if unsupported == 1 { "" } else { "s" }
                );
                if passwords > 0 {
                    m.push_str(&format!(
                        " {passwords} saved password(s) were not imported: add them as credentials."
                    ));
                } else {
                    m.push_str(" 不会导入密码。");
                }
                m
            }
            Some(Err(e)) => format!("无法保存导入的会话：{e}"),
            None => "已保存的会话当前不可用。".to_string(),
        };
        if toasts::is_warning(&message) {
            self.banner = Some(message);
        } else {
            self.info = Some(message);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skipped(kind: &str) -> Skipped {
        Skipped {
            name: "x".into(),
            kind: kind.into(),
            reason: "not SSH".into(),
        }
    }

    /// RC1 S12.01: before anything is saved the user reads what will happen: counts, folders, what is skipped and
    /// why, settings not applied, log folders reset and passwords not read.
    #[test]
    fn the_summary_says_what_will_be_saved_and_what_not() {
        let p = PendingImport {
            source: ImportSource::MobaXterm,
            entries: Vec::new(),
            skipped: vec![skipped("RDP"), skipped("Telnet"), skipped("RDP")],
            unsupported: vec![
                "X11 forwarding (2 sessions)".into(),
                "Compression (1 session)".into(),
                "Keepalive (4 sessions)".into(),
                "Font (5 sessions)".into(),
            ],
            passwords: 2,
        };
        let preview = myxterm_sessions::ImportPreview {
            counts: myxterm_sessions::Imported {
                added: 5,
                duplicates: 1,
                log_reset: 1,
            },
            folders: vec![
                vec!["DC".into(), "Core".into()],
                vec!["Lab".into()],
                vec!["Lab".into(), "Old".into()],
                vec!["Z".into()],
            ],
        };
        assert_eq!(
            summary_lines(&p, &preview),
            [
                "5 new SSH sessions in 4 folders: DC / Core, Lab, Lab / Old and 1 more.",
                "1 already saved: left as it is.",
                "3 skipped (2 RDP, 1 Telnet): only SSH sessions are imported for now.",
                "Not applied: X11 forwarding (2 sessions); Compression (1 session); Keepalive (4 sessions); and 1 more.",
                "1 log setting pointed outside the app's log folder: reset to it.",
                "2 saved passwords in the file were not read: add them as credentials.",
            ]
        );
        let plain = PendingImport {
            skipped: Vec::new(),
            unsupported: Vec::new(),
            passwords: 0,
            ..p
        };
        let one = myxterm_sessions::ImportPreview {
            counts: myxterm_sessions::Imported {
                added: 1,
                ..Default::default()
            },
            folders: Vec::new(),
        };
        assert_eq!(
            summary_lines(&plain, &one),
            ["1 new SSH session, at the top level.", "不会导入密码。",]
        );
    }

    /// The file is only parsed when chosen; the write happens in `finish_import`, run only by the confirmation's
    /// Import button (fails while choosing the file saved the sessions straight away).
    #[test]
    fn choosing_a_file_saves_nothing_until_import_is_pressed() {
        let src = include_str!("import_view.rs");
        let body = |name: &str| {
            let at = src.find(&format!("fn {name}(")).expect(name);
            &src[at..at + src[at..].find("\n    }\n").unwrap()]
        };
        for f in ["import_sessions", "ask_import"] {
            let b = body(f);
            assert!(
                !b.contains(".import(") && !b.contains("import_counting"),
                "{f}"
            );
        }
        assert!(body("ask_import").contains("ConfirmAction::Import(Box::new(p))"));
        assert!(body("finish_import").contains("s.import(entries)"));
        let tree = include_str!("sidebar_tree.rs");
        assert!(tree.contains("ConfirmAction::Import(p) => self.finish_import(*p, cx),"));
    }
}
