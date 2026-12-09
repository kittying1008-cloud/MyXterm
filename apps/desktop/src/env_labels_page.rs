//! Settings > Hosts > Environment labels (discussion #86): the user's own environments beside the built-in PROD,
//! STG and LAB. Each has a name, a colour and a "production-like" switch that gives its sessions every PROD guard.
//!
//! Every change is validated, written atomically to `environments.toml` and only then installed, so what is on
//! disk, what is drawn and what is enforced never disagree. A change that takes the PROD guards away from sessions
//! that use the label (switching production-like off, deleting a production-like label, importing over it) waits
//! for a second press within [`ARM`] that names how many sessions it affects.

use super::*;
use myxterm_sessions::env_labels::{self, EnvColour, EnvLabel, EnvLabels};
use std::time::{Duration, Instant};

/// How long a guarded change stays armed after its first press.
const ARM: Duration = Duration::from_secs(5);

/// The editor's own state (the labels themselves are the installed ones).
#[derive(Default)]
pub(crate) struct EnvLabelsState {
    pub name: Option<Entity<TextInput>>,
    pub colour: Option<EnvColour>,
    pub production_like: bool,
    /// The last outcome: (text, is an error).
    pub notice: Option<(String, bool)>,
    /// A change waiting for its confirming second press: (what it is, when it was armed).
    pub armed: Option<(String, Instant)>,
}

/// Whether two tags name the same label (trimmed, case ignored).
fn same(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// The sessions a change of `name` would take PROD guards from: those tagged with it.
pub(crate) fn usage(entries: &[Entry], name: &str) -> usize {
    entries
        .iter()
        .filter(|e| e.environment.as_deref().is_some_and(|t| same(t, name)))
        .count()
}

/// The labels whose PROD guards `next` would take away from sessions that use them, compared with `now`.
pub(crate) fn guards_lost(now: &EnvLabels, next: &EnvLabels) -> Vec<String> {
    now.labels()
        .iter()
        .filter(|l| l.production_like && !next.is_production_like(&l.name))
        .map(|l| l.name.clone())
        .collect()
}

/// The confirmation line for a change that drops PROD guards from `n` sessions labelled `names`.
pub(crate) fn arm_text(names: &[String], n: usize) -> String {
    let what = names
        .iter()
        .map(|n| format!("\u{201c}{n}\u{201d}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{n} session{} labelled {what} would lose the PROD guards. Press again within {} s to confirm.",
        if n == 1 { "" } else { "s" },
        ARM.as_secs()
    )
}

impl Workspace {
    /// Creates the name field the first time Settings opens.
    pub(super) fn env_labels_init(&mut self, cx: &mut Context<Self>) {
        if self.envl.name.is_some() {
            return;
        }
        let input = cx.new(|cx| {
            TextInput::new("New label, e.g. QA or Acme DR", "", cx)
                .first_line_paste()
                .max_len(env_labels::MAX_NAME)
        });
        self._subs.push(
            cx.subscribe(&input, |_, _, _: &crate::text_input::InputEvent, cx| {
                cx.notify()
            }),
        );
        self.envl.name = Some(input);
    }

    fn env_entries(&self) -> Vec<Entry> {
        self.store
            .as_ref()
            .map(|s| s.entries().to_vec())
            .unwrap_or_default()
    }

    /// Writes `next` and installs it; on failure nothing changes. A change that drops PROD guards from sessions in
    /// use goes through only on its second press (`key` names the change).
    fn env_labels_commit(
        &mut self,
        key: String,
        next: EnvLabels,
        done: String,
        cx: &mut Context<Self>,
    ) -> bool {
        let now = env_labels::installed();
        let lost = guards_lost(&now, &next);
        let entries = self.env_entries();
        let affected: usize = lost.iter().map(|n| usage(&entries, n)).sum();
        if affected > 0 {
            let armed = self
                .envl
                .armed
                .as_ref()
                .is_some_and(|(k, at)| *k == key && at.elapsed() <= ARM);
            if !armed {
                self.envl.armed = Some((key, Instant::now()));
                self.envl.notice = Some((arm_text(&lost, affected), true));
                cx.notify();
                return false;
            }
        }
        self.envl.armed = None;
        let result = match (env_labels::path(), myxterm_sessions::data_writable()) {
            (_, Err(why)) => Err(why),
            (None, _) => Err("no data folder".to_string()),
            (Some(p), Ok(())) => next.save(&p).map_err(|e| e.to_string()),
        };
        match result {
            Ok(()) => {
                env_labels::install(next);
                self.envl.notice = Some((done, false));
                // Plates, bands and guards everywhere follow at once; open panes re-read their PROD state (BUG-072).
                self.sync_safety(cx);
                cx.refresh_windows();
                true
            }
            Err(e) => {
                self.envl.notice = Some((
                    format!("The labels couldn't be saved ({e}); nothing changed."),
                    true,
                ));
                cx.notify();
                false
            }
        }
    }

    fn env_label_add(&mut self, cx: &mut Context<Self>) {
        let Some(input) = self.envl.name.clone() else {
            return;
        };
        let name = input.read(cx).text();
        let colour = self.envl.colour.unwrap_or(EnvColour::Blue);
        let mut next = (*env_labels::installed()).clone();
        let label = EnvLabel {
            name,
            colour,
            production_like: self.envl.production_like,
        };
        if let Err(e) = next.add(label) {
            self.envl.notice = Some((format!("Not added: {e}."), true));
            cx.notify();
            return;
        }
        let added = next
            .labels()
            .last()
            .map(|l| l.name.clone())
            .unwrap_or_default();
        let done = format!("Added \u{201c}{added}\u{201d}. Pick it in a session's Environment.");
        if self.env_labels_commit(format!("add {added}"), next, done, cx) {
            input.update(cx, |i, cx| i.set_text("", cx));
            self.envl.production_like = false;
        }
    }

    fn env_label_change(
        &mut self,
        name: String,
        change: impl FnOnce(&mut EnvLabel),
        cx: &mut Context<Self>,
    ) {
        let mut next = (*env_labels::installed()).clone();
        let Some(mut l) = next.get(&name).cloned() else {
            return;
        };
        change(&mut l);
        let done = format!(
            "\u{201c}{}\u{201d}: {}, {}.",
            l.name,
            l.colour.name().to_lowercase(),
            if l.production_like {
                "production-like (PROD guards)"
            } else {
                "not production-like"
            }
        );
        let key = format!("change {name} {} {}", l.colour.name(), l.production_like);
        if let Err(e) = next.update(&name, l) {
            self.envl.notice = Some((format!("Not changed: {e}."), true));
            cx.notify();
            return;
        }
        self.env_labels_commit(key, next, done, cx);
    }

    fn env_label_delete(&mut self, name: String, cx: &mut Context<Self>) {
        let mut next = (*env_labels::installed()).clone();
        if !next.remove(&name) {
            return;
        }
        let n = usage(&self.env_entries(), &name);
        let done = if n == 0 {
            format!("Deleted \u{201c}{name}\u{201d}.")
        } else {
            format!(
                "Deleted \u{201c}{name}\u{201d}. {n} session{} keep the tag as plain text.",
                if n == 1 { "" } else { "s" }
            )
        };
        self.env_labels_commit(format!("delete {name}"), next, done, cx);
    }

    fn env_labels_export(&mut self, cx: &mut Context<Self>) {
        let body = env_labels::installed().to_toml();
        let dir = crate::platform::home_dir().unwrap_or_else(std::env::temp_dir);
        let rx = cx.prompt_for_new_path(&dir, Some("myxterm-environment-labels.toml"));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = rx.await else { return };
            let msg = match myxterm_paths::store::write_atomic(&path, body.as_bytes(), false) {
                Ok(()) => (format!("Exported to {}.", path.display()), false),
                Err(e) => (format!("Couldn't export to {}: {e}.", path.display()), true),
            };
            let _ = this.update(cx, |ws, cx| {
                ws.envl.notice = Some(msg);
                cx.notify();
            });
        })
        .detach();
    }

    fn env_labels_import(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Import labels".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let read = EnvLabels::load(&path);
            let _ = this.update(cx, |ws, cx| ws.env_labels_merge(path, read, cx));
        })
        .detach();
    }

    /// An imported file: merged by name (same name replaced, new ones added), all or nothing.
    fn env_labels_merge(
        &mut self,
        path: std::path::PathBuf,
        read: Result<EnvLabels, env_labels::LabelError>,
        cx: &mut Context<Self>,
    ) {
        let imported = match read {
            Ok(l) if l.is_empty() => {
                self.envl.notice = Some((format!("{} has no labels.", path.display()), true));
                cx.notify();
                return;
            }
            Ok(l) => l,
            Err(e) => {
                self.envl.notice =
                    Some((format!("Not imported from {}: {e}.", path.display()), true));
                cx.notify();
                return;
            }
        };
        let mut next = (*env_labels::installed()).clone();
        match next.merge(&imported) {
            Ok((added, replaced)) => {
                let done = format!(
                    "Imported from {}: {added} added, {replaced} updated.",
                    path.display()
                );
                self.env_labels_commit(format!("import {}", path.display()), next, done, cx);
            }
            Err(e) => {
                self.envl.notice =
                    Some((format!("Not imported from {}: {e}.", path.display()), true));
                cx.notify();
            }
        }
    }

    /// A small on/off switch for one label (the settings rows' switch takes no captures).
    fn env_switch(
        id: impl Into<gpui::ElementId>,
        on: bool,
        cx: &mut Context<Self>,
        toggle: impl Fn(&mut Workspace, &mut Context<Workspace>) + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        focusable(div().id(id))
            .w(px(36.0))
            .h(px(20.0))
            .flex_none()
            .rounded_full()
            .p(px(2.0))
            .flex()
            .cursor_pointer()
            .when(on, |d| d.justify_end().bg(c(color::ACCENT_FILL)))
            .when(!on, |d| {
                d.bg(c(color::HOVER))
                    .border_1()
                    .border_color(c(color::CONTROL_BORDER))
            })
            .on_click(cx.listener(move |ws, _, _, cx| toggle(ws, cx)))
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

    /// The colour swatches; `pick` gets the chosen colour.
    fn env_swatches(
        id: &str,
        current: EnvColour,
        cx: &mut Context<Self>,
        pick: impl Fn(&mut Workspace, EnvColour, &mut Context<Workspace>) + Clone + 'static,
    ) -> gpui::Div {
        let mut row = div().flex().items_center().gap(px(6.0));
        for colour in EnvColour::ALL {
            let on = colour == current;
            let pick = pick.clone();
            row = row.child(
                focusable(div().id(gpui::SharedString::from(format!("{id}-{}", colour.name()))))
                    .size(px(20.0))
                    .flex_none()
                    .rounded_full()
                    .cursor_pointer()
                    .bg(c(label_role(colour)))
                    // The chosen one has a ring in the text colour (not colour alone: UI_SPEC §17).
                    .when(on, |d| d.border_2().border_color(c(color::TEXT)))
                    .on_click(cx.listener(move |ws, _, _, cx| pick(ws, colour, cx)))
                    .tooltip(crate::files_panel::tip(colour.name(), &[])),
            );
        }
        row
    }

    /// The card under the Hosts settings.
    pub(super) fn env_labels_card(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let labels = env_labels::installed();
        let entries = self.env_entries();
        let mut card = div()
            .rounded(px(size::R_LG))
            .bg(c(color::SURFACE))
            .border_1()
            .border_color(c(color::BORDER))
            .shadow(theme::elevation(1))
            .flex()
            .flex_col();
        let row = || {
            div()
                .px_4()
                .py_3()
                .flex()
                .items_center()
                .gap_3()
                .border_b_1()
                .border_color(c(color::SEPARATOR))
        };
        // Built in: shown, not editable.
        card = card.child(
            row()
                .child(env_plate("prod", false))
                .child(env_plate("staging", false))
                .child(env_plate("lab", false))
                .child(
                    div()
                        .flex_1()
                        .text_color(c(color::TEXT_SECONDARY))
                        .child("Built in. PROD always has every production guard."),
                ),
        );
        if env_labels::failed_closed() {
            card = card.child(row().child(div().text_color(c(color::PROD_TEXT)).child(
                "environments.toml couldn't be read: every custom-labelled session is treated as PROD until it is fixed or replaced here.",
            )));
        }
        for (i, l) in labels.labels().iter().enumerate() {
            let name = l.name.clone();
            let n = usage(&entries, &name);
            let (n1, n2, n3) = (name.clone(), name.clone(), name.clone());
            let prod = l.production_like;
            card = card.child(
                row()
                    .child(
                        div()
                            .w(px(150.0))
                            .flex_none()
                            .child(env_plate(&name, false)),
                    )
                    .child(Self::env_swatches(
                        &format!("envl-{i}"),
                        l.colour,
                        cx,
                        move |ws, colour, cx| {
                            ws.env_label_change(n1.clone(), |l| l.colour = colour, cx)
                        },
                    ))
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Self::env_switch(
                                ("envl-prod", i),
                                prod,
                                cx,
                                move |ws, cx| {
                                    ws.env_label_change(
                                        n2.clone(),
                                        |l| l.production_like = !l.production_like,
                                        cx,
                                    )
                                },
                            ))
                            .child(div().text_color(c(color::TEXT_SECONDARY)).child(if prod {
                                "Production-like: PROD guards"
                            } else {
                                "视为生产环境"
                            })),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(c(color::TEXT_SECONDARY))
                            .child(match n {
                                0 => "unused".to_string(),
                                1 => "1 session".to_string(),
                                n => format!("{n} sessions"),
                            }),
                    )
                    .child(
                        Self::button_kind(("envl-del", i), "", "删除", ButtonKind::Ghost).on_click(
                            cx.listener(move |ws, _, _, cx| ws.env_label_delete(n3.clone(), cx)),
                        ),
                    ),
            );
        }
        if labels.is_empty() {
            card = card.child(
                row().child(
                    div()
                        .text_color(c(color::TEXT_SECONDARY))
                        .child("No labels of your own yet. Add DEV, QA, DR, a customer name…"),
                ),
            );
        }
        // The add row.
        let colour = self.envl.colour.unwrap_or(EnvColour::Blue);
        let prod = self.envl.production_like;
        card = card.child(
            row()
                .children(
                    self.envl
                        .name
                        .clone()
                        .map(|i| div().w(px(220.0)).flex_none().child(i)),
                )
                .child(Self::env_swatches(
                    "envl-new",
                    colour,
                    cx,
                    |ws, colour, cx| {
                        ws.envl.colour = Some(colour);
                        cx.notify();
                    },
                ))
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(Self::env_switch("envl-new-prod", prod, cx, |ws, cx| {
                            ws.envl.production_like = !ws.envl.production_like;
                            cx.notify();
                        }))
                        .child(
                            div()
                                .text_color(c(color::TEXT_SECONDARY))
                                .child("视为生产环境"),
                        ),
                )
                .child(
                    Self::button_kind("envl-add", "plus", "Add", ButtonKind::Primary)
                        .on_click(cx.listener(|ws, _, _, cx| ws.env_label_add(cx))),
                ),
        );
        let mut footer = div()
            .px_4()
            .py_3()
            .flex()
            .items_center()
            .gap_3()
            .child(
                Self::button_kind("envl-import", "", "Import…", ButtonKind::Secondary)
                    .on_click(cx.listener(|ws, _, _, cx| ws.env_labels_import(cx))),
            )
            .child(
                Self::button_kind("envl-export", "", "Export…", ButtonKind::Secondary)
                    .on_click(cx.listener(|ws, _, _, cx| ws.env_labels_export(cx))),
            );
        if let Some((text, err)) = &self.envl.notice {
            footer = footer.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_color(c(if *err {
                        color::PROD_TEXT
                    } else {
                        color::TEXT_SECONDARY
                    }))
                    .child(text.clone()),
            );
        }
        card.child(footer).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(name: &str, production_like: bool) -> EnvLabel {
        EnvLabel {
            name: name.into(),
            colour: EnvColour::Slate,
            production_like,
        }
    }

    #[test]
    fn a_change_that_drops_prod_guards_names_the_labels_and_the_sessions() {
        let now = EnvLabels::new(vec![
            label("QA", false),
            label("Acme DR", true),
            label("DR2", true),
        ])
        .unwrap();
        // Switching one off, deleting another: both lose guards; adding or keeping doesn't.
        let mut next = now.clone();
        next.update("acme dr", label("Acme DR", false)).unwrap();
        next.remove("DR2");
        next.add(label("New", true)).unwrap();
        assert_eq!(
            guards_lost(&now, &next),
            vec!["Acme DR".to_string(), "DR2".to_string()]
        );
        assert!(guards_lost(&next, &now).is_empty() || guards_lost(&next, &now) == vec!["New"]);
        assert!(guards_lost(&now, &now).is_empty());

        let mut a = myxterm_sessions::entry("a", "h1", None, None);
        a.environment = Some(" acme dr ".into());
        let mut b = myxterm_sessions::entry("b", "h2", None, None);
        b.environment = Some("ACME DR".into());
        let c = myxterm_sessions::entry("c", "h3", None, None);
        assert_eq!(usage(&[a, b, c], "Acme DR"), 2);
        let t = arm_text(&["Acme DR".into()], 2);
        assert!(
            t.starts_with(
                "2 sessions labelled \u{201c}Acme DR\u{201d} would lose the PROD guards."
            ),
            "{t}"
        );
        assert!(arm_text(&["X".into()], 1).starts_with("1 session labelled"));
    }
}
