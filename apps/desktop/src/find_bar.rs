//! Scrollback find bar (TERM-006): a slim overlay at the top right of a terminal pane.
//!
//! It is an absolutely positioned child of the pane, so it never changes the pane's layout bounds and therefore never
//! changes cols/rows. It owns its own focus handle and text input; while it has focus the terminal registers no input
//! handler and ignores key events (see `TerminalView::key_down`), so nothing typed here can reach the PTY.
//! The field is deliberately minimal: append/backspace at the end, IME composition, paste of one line.

use crate::Paste;
use crate::theme::{self, c, color, size};
use gpui::{
    App, Bounds, ClipboardItem, Context, ElementInputHandler, EntityInputHandler, EventEmitter,
    FocusHandle, Focusable, FontWeight, KeyDownEvent, MouseButton, Pixels, Point, SharedString,
    UTF16Selection, Window, canvas, div, prelude::*, px,
};
use myxterm_terminal::{FindStatus, MAX_QUERY_LEN, SearchError, SearchOptions};

pub enum FindBarEvent {
    /// Query or options changed: search again.
    Changed,
    /// Enter: the next older match.
    Older,
    /// ⇧Enter: the next newer match.
    Newer,
    /// Esc: close and give focus back to the terminal.
    Close,
}

pub struct FindBar {
    focus: FocusHandle,
    query: String,
    /// IME pre-edit text, shown after the query until committed.
    marked: Option<String>,
    case_sensitive: bool,
    regex: bool,
    result: Option<Result<FindStatus, SearchError>>,
}

impl EventEmitter<FindBarEvent> for FindBar {}

impl Focusable for FindBar {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Text after the field: "3 of 41", "1 of 1000+", "No results", "Invalid regex".
pub fn count_label(query: &str, result: Option<&Result<FindStatus, SearchError>>) -> String {
    if query.is_empty() {
        return String::new();
    }
    match result {
        None => String::new(),
        Some(Err(SearchError::InvalidRegex(_))) => "正则表达式无效".into(),
        Some(Err(SearchError::TooLong)) => "内容过长".into(),
        Some(Err(SearchError::Empty)) => String::new(),
        Some(Ok(s)) if s.total == 0 => "无结果".into(),
        Some(Ok(s)) => {
            let total = if s.capped {
                format!("{}+", s.total)
            } else {
                s.total.to_string()
            };
            match s.current {
                Some(i) => format!("第 {i} 项，共 {total} 项"),
                None => format!("{total} 个匹配项"),
            }
        }
    }
}

/// Modifier names in hints: ⌥ on macOS, Alt elsewhere.
fn alt_hint(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("⌥{key}")
    } else {
        format!("Alt+{key}")
    }
}

/// Keeps one line of printable text (pastes and IME commits), never control characters.
fn clean(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or("")
        .chars()
        .filter(|ch| !ch.is_control())
        .collect()
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Byte offset of a UTF-16 offset in `s` (clamped to a char boundary at or before it).
fn byte_at_utf16(s: &str, offset: usize) -> usize {
    let mut units = 0;
    for (i, ch) in s.char_indices() {
        if units >= offset {
            return i;
        }
        units += ch.len_utf16();
    }
    s.len()
}

impl FindBar {
    pub fn new(cx: &mut Context<Self>) -> FindBar {
        FindBar {
            focus: cx.focus_handle(),
            query: String::new(),
            marked: None,
            case_sensitive: false,
            regex: false,
            result: None,
        }
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn options(&self) -> SearchOptions {
        SearchOptions {
            case_sensitive: self.case_sensitive,
            regex: self.regex,
        }
    }

    pub fn set_result(
        &mut self,
        result: Option<Result<FindStatus, SearchError>>,
        cx: &mut Context<Self>,
    ) {
        self.result = result;
        cx.notify();
    }

    fn set_query(&mut self, query: String, cx: &mut Context<Self>) {
        let mut q = query;
        if q.len() > MAX_QUERY_LEN {
            let mut cut = MAX_QUERY_LEN;
            while !q.is_char_boundary(cut) {
                cut -= 1;
            }
            q.truncate(cut);
        }
        if q != self.query {
            self.query = q;
            cx.emit(FindBarEvent::Changed);
        }
        cx.notify();
    }

    fn toggle_case(&mut self, cx: &mut Context<Self>) {
        self.case_sensitive = !self.case_sensitive;
        cx.emit(FindBarEvent::Changed);
        cx.notify();
    }

    fn toggle_regex(&mut self, cx: &mut Context<Self>) {
        self.regex = !self.regex;
        cx.emit(FindBarEvent::Changed);
        cx.notify();
    }

    fn key_down(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        let m = k.modifiers;
        let mods = crate::keys::Mods {
            ctrl: m.control,
            alt: m.alt,
            shift: m.shift,
        };
        let altgr = crate::keys::is_altgr_text(
            &k.key,
            k.key_char.as_deref(),
            mods,
            crate::platform::CTRL_ALT_IS_ALTGR,
        );
        if m.platform || self.marked.is_some() || altgr {
            // App shortcuts, keys that belong to an IME composition, and AltGr text (BUG-067: Polish AltGr+U is €,
            // not Ctrl+U).
            return;
        }
        match k.key.as_str() {
            "escape" => cx.emit(FindBarEvent::Close),
            "enter" if m.shift => cx.emit(FindBarEvent::Newer),
            "enter" => cx.emit(FindBarEvent::Older),
            "backspace" => {
                let mut q = self.query.clone();
                if m.alt || m.control {
                    // Delete the last word.
                    let trimmed = q.trim_end().len();
                    q.truncate(trimmed);
                    let cut = q.rfind(char::is_whitespace).map_or(0, |i| i + 1);
                    q.truncate(cut);
                } else {
                    q.pop();
                }
                self.set_query(q, cx);
            }
            "c" if m.alt && !m.control => self.toggle_case(cx),
            "r" if m.alt && !m.control => self.toggle_regex(cx),
            "u" if m.control => self.set_query(String::new(), cx),
            // Printable keys go on to the OS text input (EntityInputHandler below), so don't stop them here.
            _ => return,
        }
        cx.stop_propagation();
    }

    fn paste(&mut self, _: &Paste, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
            let q = format!("{}{}", self.query, clean(&text));
            self.set_query(q, cx);
        }
    }

    fn toggle(
        id: &'static str,
        label: &'static str,
        on: bool,
        cx: &mut Context<Self>,
        f: fn(&mut FindBar, &mut Context<FindBar>),
    ) -> impl IntoElement {
        div()
            .id(id)
            .flex_none()
            .h(px(20.0))
            .min_w(px(24.0))
            .px_1()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(size::R_SM))
            .border_1()
            .border_color(c(if on { color::ACCENT } else { color::RAISED }))
            .when(on, |d| d.bg(c(color::HOVER)))
            .hover(|d| d.bg(c(color::HOVER)))
            .text_color(c(if on {
                color::TEXT
            } else {
                color::TEXT_SECONDARY
            }))
            .font_family(theme::MONO_FONT)
            .child(label)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    f(this, cx);
                    window.focus(&this.focus, cx);
                    cx.stop_propagation();
                }),
            )
    }

    fn button(
        id: &'static str,
        label: &'static str,
        cx: &mut Context<Self>,
        event: fn() -> FindBarEvent,
    ) -> impl IntoElement {
        div()
            .id(id)
            .flex_none()
            .size(px(20.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(size::R_SM))
            .hover(|d| d.bg(c(color::HOVER)))
            .text_color(c(color::TEXT_SECONDARY))
            .child(label)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    let ev = event();
                    if !matches!(ev, FindBarEvent::Close) {
                        window.focus(&this.focus, cx);
                    }
                    cx.emit(ev);
                    cx.stop_propagation();
                }),
            )
    }
}

impl Render for FindBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus.is_focused(window);
        let label = count_label(&self.query, self.result.as_ref());
        let error = matches!(self.result, Some(Err(SearchError::InvalidRegex(_))));
        let none = matches!(&self.result, Some(Ok(s)) if s.total == 0);
        let entity = cx.entity();
        let input_focus = self.focus.clone();
        let placeholder = format!(
            "查找   {} 区分大小写   {} 正则表达式",
            alt_hint("C"),
            alt_hint("R")
        );
        let field = div()
            .relative()
            .flex_1()
            .min_w(px(60.0))
            .h_full()
            .flex()
            .items_center()
            .overflow_hidden()
            .font_family(theme::MONO_FONT)
            .text_color(c(color::TEXT))
            .when(self.query.is_empty() && self.marked.is_none(), |d| {
                d.child(
                    div()
                        .text_color(c(color::TEXT_TERTIARY))
                        .font_family(theme::UI_FONT)
                        .child(SharedString::from(placeholder)),
                )
            })
            .when(!self.query.is_empty(), |d| {
                d.child(SharedString::from(self.query.clone()))
            })
            .when_some(self.marked.clone(), |d, m| {
                d.child(div().underline().child(SharedString::from(m)))
            })
            // Static caret (no blink: idle stays at 0 frames).
            .when(focused, |d| {
                d.child(
                    div()
                        .flex_none()
                        .w(px(1.5))
                        .h(px(15.0))
                        .bg(c(color::ACCENT)),
                )
            })
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, (), window, cx| {
                        window.handle_input(
                            &input_focus,
                            ElementInputHandler::new(bounds, entity),
                            cx,
                        );
                    },
                )
                .absolute()
                .size_full(),
            );

        div()
            .id("find-bar")
            .track_focus(&self.focus)
            .key_context("FindBar")
            .on_key_down(cx.listener(Self::key_down))
            .on_action(cx.listener(Self::paste))
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.focus(&this.focus, cx);
                    cx.stop_propagation();
                }),
            )
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .h(px(32.0))
            .w(px(420.0))
            .max_w_full()
            .pl_2()
            .pr_1()
            .flex()
            .items_center()
            .gap_1()
            .bg(c(color::RAISED))
            .border_1()
            .border_color(c(if error {
                color::ERROR
            } else if focused {
                color::ACCENT
            } else {
                color::SEPARATOR_STRONG
            }))
            .rounded(px(6.0))
            .shadow(theme::elevation(2))
            .text_size(px(size::UI_SECONDARY))
            .child(field)
            .child(
                div()
                    .flex_none()
                    .min_w(px(64.0))
                    .flex()
                    .justify_end()
                    .text_color(c(if error {
                        color::ERROR
                    } else if none {
                        color::WARN
                    } else {
                        color::TEXT_SECONDARY
                    }))
                    .when(error, |d| d.font_weight(FontWeight::SEMIBOLD))
                    .child(SharedString::from(label)),
            )
            .child(Self::toggle(
                "find-case",
                "Aa",
                self.case_sensitive,
                cx,
                FindBar::toggle_case,
            ))
            .child(Self::toggle(
                "find-regex",
                ".*",
                self.regex,
                cx,
                FindBar::toggle_regex,
            ))
            .child(Self::button("find-older", "↑", cx, || {
                FindBarEvent::Older
            }))
            .child(Self::button("find-newer", "↓", cx, || {
                FindBarEvent::Newer
            }))
            .child(Self::button("find-close", "✕", cx, || {
                FindBarEvent::Close
            }))
    }
}

/// OS text input for the query field: committed text is appended, pre-edit (IME) text is only shown.
impl EntityInputHandler for FindBar {
    fn text_for_range(
        &mut self,
        range: std::ops::Range<usize>,
        adjusted_range: &mut Option<std::ops::Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let full = format!("{}{}", self.query, self.marked.as_deref().unwrap_or(""));
        let units: Vec<u16> = full.encode_utf16().collect();
        let end = range.end.min(units.len());
        let start = range.start.min(end);
        adjusted_range.replace(start..end);
        Some(String::from_utf16_lossy(&units[start..end]))
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let len = utf16_len(&self.query) + self.marked.as_deref().map_or(0, utf16_len);
        Some(UTF16Selection {
            range: len..len,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<std::ops::Range<usize>> {
        let q = utf16_len(&self.query);
        self.marked.as_deref().map(|m| q..q + utf16_len(m))
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(m) = self.marked.take() {
            let q = format!("{}{}", self.query, clean(&m));
            self.set_query(q, cx);
        }
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<std::ops::Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = None;
        let text = clean(text);
        let mut q = self.query.clone();
        // A range inside the committed query (e.g. press-and-hold accent replacing the last letter) is replaced;
        // otherwise the text is appended.
        match range {
            Some(r) if r.start < utf16_len(&q) => {
                let a = byte_at_utf16(&q, r.start);
                let b = byte_at_utf16(&q, r.end).max(a);
                q.replace_range(a..b, &text);
            }
            _ => q.push_str(&text),
        }
        self.set_query(q, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<std::ops::Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<std::ops::Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = (!new_text.is_empty()).then(|| new_text.to_string());
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: std::ops::Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // The IME candidate window goes under the field.
        Some(element_bounds)
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        true
    }

    fn paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = item.text() {
            self.replace_text_in_range(None, &text, window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(current: Option<usize>, total: usize, capped: bool) -> Result<FindStatus, SearchError> {
        Ok(FindStatus {
            current,
            total,
            capped,
        })
    }

    #[test]
    fn count_labels() {
        assert_eq!(count_label("", Some(&ok(Some(1), 3, false))), "");
        assert_eq!(count_label("x", None), "");
        assert_eq!(
            count_label("x", Some(&ok(Some(3), 41, false))),
            "第 3 项，共 41 项"
        );
        assert_eq!(
            count_label("x", Some(&ok(Some(1), 1000, true))),
            "第 1 项，共 1000+ 项"
        );
        assert_eq!(
            count_label("x", Some(&ok(None, 1000, true))),
            "1000+ 个匹配项"
        );
        assert_eq!(count_label("x", Some(&ok(None, 0, false))), "无结果");
        assert_eq!(
            count_label("(", Some(&Err(SearchError::InvalidRegex("x".into())))),
            "正则表达式无效"
        );
    }

    #[test]
    fn pasted_text_is_one_clean_line() {
        assert_eq!(clean("abc\ndef"), "abc");
        assert_eq!(clean("a\u{1b}[31mb\tc"), "a[31mbc");
        assert_eq!(clean(""), "");
    }

    #[test]
    fn utf16_offsets_map_to_char_boundaries() {
        let s = "aé😀b";
        assert_eq!(byte_at_utf16(s, 0), 0);
        assert_eq!(byte_at_utf16(s, 2), 3);
        assert_eq!(byte_at_utf16(s, 4), 7);
        assert_eq!(byte_at_utf16(s, 99), s.len());
    }

    #[test]
    fn hints_name_the_platform_modifier() {
        let h = alt_hint("C");
        if cfg!(target_os = "macos") {
            assert_eq!(h, "⌥C");
        } else {
            assert_eq!(h, "Alt+C");
        }
    }
}
