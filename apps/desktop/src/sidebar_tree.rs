//! The Sessions sidebar tree (SESSION_TREE_R1): a virtualized list (`uniform_list`) over the cached index in
//! `session_tree`, rebuilt only when the store, the filter or the collapse state changes; its own keyboard focus
//! with the full navigation table of R1 §1.8; collapse state persisted in `settings.toml`; and the confirmation
//! sheet that guards "Open all" (R1 F7).

use super::*;
use crate::session_tree::{self as st, Group, Index, Key, Row};
use gpui::{ScrollStrategy, UniformListScrollHandle};
use myxterm_sessions::Op;
use std::collections::HashSet;

/// "Open all" never opens more than this at once.
pub(super) const OPEN_ALL_MAX: usize = 50;
/// First run with more sessions than this: top-level folders start collapsed (R1 §4 #1).
const COLLAPSE_DEFAULT_ABOVE: usize = 200;
/// Indentation stops growing after this level; the tooltip carries the full path (R1 §1.2).
const MAX_INDENT_LEVEL: u16 = 6;
/// The address column shows only in a sidebar at least this wide; never per row (ENV_COLOUR_R1 §2.7).
const ADDRESS_MIN_SIDEBAR: f32 = 320.0;
/// The chevron slot before every row's glyph (ENV_COLOUR_R1 §7.2): a chevron for folders, empty for sessions.
const CHEVRON_SLOT: f32 = 14.0;

/// The left edge of a row's chevron slot at `depth` (ENV_COLOUR_R1 §7.2: `x0(d) = 8 + 14·d`). Folders and sessions
/// at one depth share the glyph column at `x0 + 14`; a child's glyph is exactly 14 px right of its parent's.
fn row_x0(depth: u16) -> f32 {
    8.0 + 14.0 * depth.min(MAX_INDENT_LEVEL) as f32
}

/// The chevron slot plus the 16 px glyph: the same 30 px prefix on every tree row, so glyphs form one column.
fn row_prefix(slot: Option<gpui::AnyElement>, glyph: gpui::AnyElement) -> gpui::Div {
    div()
        .flex_none()
        .flex()
        .items_center()
        .child(
            div()
                .w(px(CHEVRON_SLOT))
                .h(px(16.0))
                .flex_none()
                .flex()
                .items_center()
                .children(slot),
        )
        .child(glyph)
}

/// (index key, filter, collapse generation, Local visible, new-folder parent).
type RowsKey = ((u64, u64), String, u64, bool, Option<Vec<String>>);

/// A drag's origin and what it moves: (session id, folder) pairs and top-most folders.
pub(super) type DragPayload = (Key, Vec<(String, Vec<String>)>, Vec<Vec<String>>);

/// What a confirmation sheet does when confirmed.
#[derive(Clone)]
pub(super) enum ConfirmAction {
    /// Open these sessions (ids), at most [`OPEN_ALL_MAX`].
    OpenAll(Vec<String>),
    /// Delete a saved workspace or template (WS-001), by id. Open tabs stay.
    DeleteWorkspace(String),
    /// Delete folders (with everything inside) and sessions, in one undoable write.
    Delete {
        sessions: Vec<String>,
        folders: Vec<Vec<String>>,
        label: String,
    },
    /// Save a parsed import (RC1 S12.01: the summary comes first, nothing is written before Import).
    Import(Box<import_view::PendingImport>),
}

/// A tree confirmation (R1 §1.5 / F7): default focus on Cancel; Enter on Cancel never acts.
pub(super) struct Confirm {
    pub title: String,
    pub lines: Vec<String>,
    pub prod: usize,
    pub button: String,
    pub action: ConfirmAction,
    /// The keyboard is on the confirm button (false = Cancel, the default).
    pub on_confirm: bool,
}

/// Sidebar tree state: the index, the visible rows, cursor, collapse set and focus.
pub(super) struct TreeState {
    pub index: Index,
    pub rows: Vec<Row>,
    /// (store revision, imported generation) the index was built from.
    index_of: Option<(u64, u64)>,
    /// What the rows were built from: index key, filter, collapse generation, local-visible, new-folder parent.
    rows_of: Option<RowsKey>,
    pub collapsed: HashSet<Vec<String>>,
    collapsed_gen: u64,
    /// The collapse set came from settings or a user action (persist it); false = the first-run default.
    collapsed_saved: bool,
    pub focus: FocusHandle,
    pub scroll: UniformListScrollHandle,
    /// The keyboard cursor (a row identity, so it survives rebuilds).
    pub cursor: Option<Key>,
    pub imported_gen: u64,
    pub confirm: Option<Confirm>,
    pub confirm_focus: FocusHandle,
    /// The inline create / rename row.
    pub edit: Option<TreeEdit>,
    /// Undoable tree operations, oldest first.
    pub undo: Vec<UndoItem>,
    undo_seq: u64,
    /// Multi-selection (empty or one row = just the cursor) and the Shift anchor (R1 §2.1).
    pub sel: HashSet<Key>,
    pub anchor: Option<Key>,
    /// Mouse went down on a row of a multi-selection: a click (no drag) makes it the only selected row.
    pending_collapse: Option<Key>,
    /// Rows cut with Cmd/Ctrl+X, waiting for a paste (drawn at 50 %).
    pub cut: Vec<Key>,
    /// Where the current drag would drop (from the last drag move).
    pub drag: Option<DropTarget>,
    /// What the current drag moves, resolved once per drag (not per pointer move).
    pub drag_payload: Option<DragPayload>,
    expand_seq: u64,
    expand_path: Option<Vec<String>>,
    scroll_speed: f32,
    autoscrolling: bool,
    pub picker: Option<MovePicker>,
    /// "Lock arrangement" (settings.toml).
    pub locked: bool,
}

impl TreeState {
    pub fn new(settings: &crate::app_settings::Settings, cx: &mut App) -> TreeState {
        let (collapsed, saved) = match &settings.collapsed_folders {
            Some(list) => (list.iter().cloned().collect(), true),
            None => (HashSet::new(), false),
        };
        TreeState {
            index: Index::default(),
            rows: Vec::new(),
            index_of: None,
            rows_of: None,
            collapsed,
            collapsed_gen: 0,
            collapsed_saved: saved,
            focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            cursor: None,
            imported_gen: 0,
            confirm: None,
            confirm_focus: cx.focus_handle(),
            edit: None,
            undo: Vec::new(),
            undo_seq: 0,
            sel: HashSet::new(),
            anchor: None,
            pending_collapse: None,
            cut: Vec::new(),
            drag: None,
            drag_payload: None,
            expand_seq: 0,
            expand_path: None,
            scroll_speed: 0.0,
            autoscrolling: false,
            picker: None,
            locked: settings.lock_arrangement,
        }
    }

    /// The collapse set to persist (`None` while it is still the untouched first-run default).
    pub fn collapsed_for_settings(&self) -> Option<Vec<Vec<String>>> {
        self.collapsed_saved.then(|| {
            let mut v: Vec<Vec<String>> = self.collapsed.iter().cloned().collect();
            v.sort();
            v
        })
    }
}

/// The secondary modifier: ⌘ on macOS, Ctrl elsewhere.
pub(super) fn secondary(m: &gpui::Modifiers) -> bool {
    if crate::platform::IS_MAC {
        m.platform
    } else {
        m.control
    }
}

impl Workspace {
    pub(super) fn saved_entries(&self) -> &[Entry] {
        self.store.as_ref().map(|s| s.entries()).unwrap_or(&[])
    }

    /// Rebuilds the index and rows if (and only if) something they derive from changed.
    pub(super) fn refresh_tree(&mut self) {
        let index_key = (
            self.store.as_ref().map_or(0, |s| s.revision()),
            self.tree.imported_gen,
        );
        if self.tree.index_of != Some(index_key) {
            let folders = self.store.as_ref().map(|s| s.folders()).unwrap_or_default();
            self.tree.index = Index::build(self.saved_entries(), &folders, &self.imported);
            if !self.tree.collapsed_saved && self.tree.index_of.is_none() {
                // First run: a big inventory starts with its top level collapsed (R1 §4 #1).
                if self.tree.index.saved_count() > COLLAPSE_DEFAULT_ABOVE {
                    self.tree.collapsed = self
                        .tree
                        .index
                        .root_folders
                        .iter()
                        .map(|f| self.tree.index.folders[*f as usize].path.clone())
                        .collect();
                }
            }
            self.tree.index_of = Some(index_key);
        }
        let f = self.filter.trim().to_lowercase();
        let local = f.is_empty() || "本地终端".contains(&f) || shell_name().contains(&f);
        let new_in = match self.tree.edit.as_ref().map(|e| &e.target) {
            Some(EditTarget::NewFolder(p)) => Some(p.clone()),
            _ => None,
        };
        let rows_key = (
            index_key,
            self.filter.clone(),
            self.tree.collapsed_gen,
            local,
            new_in,
        );
        if self.tree.rows_of.as_ref() != Some(&rows_key) {
            self.tree.rows = st::rows(
                &self.tree.index,
                &st::ViewOpts {
                    filter: &self.filter,
                    collapsed: &self.tree.collapsed,
                    local,
                    new_folder_in: rows_key.4.as_deref(),
                },
            );
            self.tree.rows_of = Some(rows_key);
        }
        self.sync_cursor();
    }

    /// The tree cursor follows `selected` when something else (Hosts page, palette, editor) changed it.
    fn sync_cursor(&mut self) {
        let agrees = match (&self.tree.cursor, self.selected.as_deref()) {
            (Some(Key::Folder(_)), None) => true,
            (Some(Key::Local), Some("local")) => true,
            (Some(Key::Session(a) | Key::Favorite(a) | Key::SshConfig(a)), Some(b)) => a == b,
            (None, None) => true,
            _ => false,
        };
        if !agrees {
            self.tree.cursor = self.selected.as_deref().map(|id| self.key_for_id(id));
        }
    }

    fn key_for_id(&self, id: &str) -> Key {
        if id == "local" {
            Key::Local
        } else if self.store.as_ref().is_some_and(|s| s.get(id).is_some()) {
            Key::Session(id.to_string())
        } else {
            Key::SshConfig(id.to_string())
        }
    }

    /// Moves the cursor (and the shared session selection) to `key`.
    pub(super) fn set_cursor(&mut self, key: Option<Key>) {
        self.selected = match &key {
            Some(Key::Local) => Some("local".into()),
            Some(Key::Session(id) | Key::Favorite(id) | Key::SshConfig(id)) => Some(id.clone()),
            Some(Key::Folder(_)) | None => None,
        };
        self.tree.cursor = key;
    }

    pub(super) fn key_at(&self, i: usize) -> Option<Key> {
        let row = self.tree.rows.get(i)?;
        st::key_of(row, &self.tree.index, self.saved_entries(), &self.imported)
    }

    /// The cursor's row index in the visible rows.
    pub(super) fn cursor_row(&self) -> Option<usize> {
        let key = self.tree.cursor.as_ref()?;
        let (ix, entries, imported) = (&self.tree.index, self.saved_entries(), &self.imported);
        self.tree
            .rows
            .iter()
            .position(|r| st::row_is(r, key, ix, entries, imported))
    }

    fn row_selected(&self, i: usize) -> bool {
        let Some(key) = self.tree.cursor.as_ref() else {
            return false;
        };
        self.tree.rows.get(i).is_some_and(|r| {
            st::row_is(
                r,
                key,
                &self.tree.index,
                self.saved_entries(),
                &self.imported,
            )
        })
    }

    /// The first selectable session row (the filter's default selection).
    pub(super) fn first_match(&mut self) -> Option<Key> {
        self.refresh_tree();
        let i = self.tree.rows.iter().position(|r| {
            matches!(
                r,
                Row::Session { .. } | Row::Favorite { .. } | Row::SshConfig { .. } | Row::Local
            )
        })?;
        self.key_at(i)
    }

    /// Whether the cursor is on a visible row.
    pub(super) fn cursor_visible(&mut self) -> bool {
        self.refresh_tree();
        self.cursor_row().is_some()
    }

    pub(super) fn set_collapsed(&mut self, path: &[String], collapsed: bool) {
        let changed = if collapsed {
            self.tree.collapsed.insert(path.to_vec())
        } else {
            self.tree.collapsed.remove(path)
        };
        if changed {
            self.collapsed_changed();
        }
    }

    /// Expands or collapses a folder and every folder below it (Alt+Right / Alt+Left, Alt-click).
    fn set_subtree(&mut self, path: &[String], collapsed: bool) {
        let paths: Vec<Vec<String>> = self
            .tree
            .index
            .folders
            .iter()
            .filter(|f| f.path.starts_with(path))
            .map(|f| f.path.clone())
            .collect();
        for p in paths {
            if collapsed {
                self.tree.collapsed.insert(p);
            } else {
                self.tree.collapsed.remove(&p);
            }
        }
        self.collapsed_changed();
    }

    /// A folder was renamed: its collapse state (and its sub-folders') follows the new path (R1 §1.4).
    pub(super) fn folder_renamed(&mut self, path: &[String], name: &str) {
        let mut to = path.to_vec();
        if let Some(last) = to.last_mut() {
            *last = name.to_string();
        }
        if self.tree.collapsed.iter().any(|p| p.starts_with(path)) {
            st::rekey(&mut self.tree.collapsed, |p| Some(st::rebase(p, path, &to)));
            self.collapsed_changed();
        }
        if let Some(Key::Folder(p)) = &self.tree.cursor
            && p.starts_with(path)
        {
            self.tree.cursor = Some(Key::Folder(st::rebase(p, path, &to)));
        }
    }

    pub(super) fn collapsed_changed(&mut self) {
        self.tree.collapsed_gen += 1;
        self.tree.collapsed_saved = true;
        self.save_settings();
    }

    fn toggle_folder(&mut self, path: &[String], subtree: bool, cx: &mut Context<Self>) {
        let collapse = !self.tree.collapsed.contains(path);
        if subtree {
            self.set_subtree(path, collapse);
        } else {
            self.set_collapsed(path, collapse);
        }
        cx.notify();
    }

    fn scroll_to_cursor(&mut self) {
        if let Some(i) = self.cursor_row() {
            self.tree.scroll.scroll_to_item(i, ScrollStrategy::Nearest);
        }
    }

    /// Rows that fit in the list's viewport (PageUp / PageDown step).
    fn page_rows(&self) -> usize {
        let h = f32::from(self.tree.scroll.0.borrow().base_handle.bounds().size.height);
        ((h / ROW_H).floor() as usize).saturating_sub(1).max(1)
    }

    /// The window position of a row's bottom-left corner (keyboard-opened menus anchor there).
    fn row_anchor(&self, i: usize, window: &Window) -> gpui::Point<gpui::Pixels> {
        let state = self.tree.scroll.0.borrow();
        let b = state.base_handle.bounds();
        let off = state.base_handle.offset().y;
        let y = b.origin.y + off + px(ROW_H * (i as f32 + 1.0));
        let y = y.clamp(b.origin.y, b.origin.y + b.size.height);
        gpui::point(px(sidebar_w(window) - 40.0), y)
    }

    /// Opens the cursor row's context menu (Shift+F10, the Menu key, R1 §1.8).
    pub(super) fn open_cursor_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.refresh_tree();
        let Some(i) = self.cursor_row() else {
            return false;
        };
        let at = self.row_anchor(i, window);
        let target = match self.tree.cursor.clone() {
            Some(Key::Folder(p)) => MenuTarget::Folder(p),
            Some(Key::Session(id) | Key::Favorite(id) | Key::SshConfig(id)) => {
                MenuTarget::Session(id)
            }
            _ => return false,
        };
        self.open_menu(target, at, cx);
        true
    }

    /// Down in the filter field: the tree takes the keyboard with the cursor on the first (or next) row.
    pub(super) fn enter_tree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_tree();
        if self.cursor_row().is_none() {
            let first = if self.filter.trim().is_empty() {
                self.tree.rows.iter().position(st::selectable)
            } else {
                self.tree.rows.iter().position(|r| {
                    matches!(
                        r,
                        Row::Session { .. } | Row::Favorite { .. } | Row::SshConfig { .. }
                    )
                })
            };
            let key = first.and_then(|i| self.key_at(i));
            self.set_cursor(key);
        } else {
            self.move_cursor(1);
        }
        window.focus(&self.tree.focus, cx);
        self.scroll_to_cursor();
        cx.notify();
    }

    /// Moves the cursor `delta` selectable rows (clamped at both ends).
    fn move_cursor(&mut self, delta: isize) {
        let sel: Vec<usize> = (0..self.tree.rows.len())
            .filter(|i| st::selectable(&self.tree.rows[*i]))
            .collect();
        if sel.is_empty() {
            return;
        }
        let at = self
            .cursor_row()
            .and_then(|r| sel.iter().position(|i| *i >= r));
        let next = match at {
            None => 0,
            Some(p) => (p as isize + delta).clamp(0, sel.len() as isize - 1) as usize,
        };
        let key = self.key_at(sel[next]);
        self.set_cursor(key);
    }

    /// Keys while the tree has focus (R1 §1.8). Printable keys go back to the filter (search-first).
    pub(super) fn tree_key(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let k = &ev.keystroke;
        let m = k.modifiers;
        if self.tree.edit.is_some() {
            // The inline name field has the keyboard: Enter commits, Escape cancels, the rest is typing.
            match k.key.as_str() {
                "enter" => self.commit_edit(false, window, cx),
                "escape" => self.end_edit(false, window, cx),
                _ => return,
            }
            cx.stop_propagation();
            return;
        }
        self.refresh_tree();
        if self.menu_access_key(k.key.as_str(), &m, window, cx) {
            cx.stop_propagation();
            return;
        }
        let cur = self.cursor_row();
        let row = cur.and_then(|i| self.tree.rows.get(i).copied());
        let sec = secondary(&m);
        match k.key.as_str() {
            "down" | "up" if !sec => {
                let d = if k.key == "down" { 1 } else { -1 };
                if m.shift {
                    self.extend_selection(d);
                } else {
                    self.tree.sel.clear();
                    self.move_cursor(d);
                    self.tree.anchor = self.tree.cursor.clone();
                }
            }
            "home" => self.move_cursor(isize::MIN / 2),
            "end" => self.move_cursor(isize::MAX / 2),
            "pagedown" => self.move_cursor(self.page_rows() as isize),
            "pageup" => self.move_cursor(-(self.page_rows() as isize)),
            "right" => match row {
                Some(Row::Folder {
                    folder, expanded, ..
                }) => {
                    let path = self.tree.index.folders[folder as usize].path.clone();
                    if m.alt {
                        self.set_subtree(&path, false);
                    } else if !expanded {
                        self.set_collapsed(&path, false);
                    } else if let Some(i) = cur
                        && let Some(Row::Folder { depth, .. }) = self.tree.rows.get(i).copied()
                        && self
                            .tree
                            .rows
                            .get(i + 1)
                            .and_then(st::tree_depth)
                            .is_some_and(|d| d > depth)
                    {
                        let key = self.key_at(i + 1);
                        self.set_cursor(key);
                    }
                }
                _ => return,
            },
            "left" => {
                if let Some(Row::Folder {
                    folder, expanded, ..
                }) = row
                {
                    let path = self.tree.index.folders[folder as usize].path.clone();
                    if m.alt {
                        self.set_subtree(&path, true);
                    } else if expanded && self.filter.trim().is_empty() {
                        self.set_collapsed(&path, true);
                    } else if let Some(p) = cur.and_then(|i| st::parent_row(&self.tree.rows, i)) {
                        let key = self.key_at(p);
                        self.set_cursor(key);
                    }
                } else if let Some(p) = cur.and_then(|i| st::parent_row(&self.tree.rows, i)) {
                    let key = self.key_at(p);
                    self.set_cursor(key);
                } else {
                    return;
                }
            }
            "enter" => match row {
                Some(Row::Folder { folder, .. }) => {
                    let path = self.tree.index.folders[folder as usize].path.clone();
                    self.toggle_folder(&path, false, cx);
                }
                Some(_) if self.tree.sel.len() > 1 => self.open_tree_selection(window, cx),
                Some(_) => self.open_selected(m.shift, window, cx),
                None => return,
            },
            "escape" => {
                // Escape: cancel a drag → clear the cut → clear the multi-selection → clear the filter → back to
                // the active tab (R1 §1.8).
                if self.cancel_tree_drag(window, cx) || self.tree_escape_step() {
                } else if self.filter.is_empty() {
                    self.activate(self.active, window, cx);
                } else {
                    self.set_filter(String::new(), cx);
                }
            }
            "menu" | "contextmenu" | "apps" => {
                self.open_cursor_menu(window, cx);
            }
            "f2" => self.start_rename(window, cx),
            "delete" => {
                let (s, f) = self.selection_payload();
                self.request_delete(s, f, window, cx);
            }
            "backspace" if crate::platform::IS_MAC && m.platform => {
                let (s, f) = self.selection_payload();
                self.request_delete(s, f, window, cx);
            }
            "/" => window.focus(&self.filter_focus, cx),
            _ => {
                // A printable key returns to the filter and types there (R1 §1.8: search-first is kept).
                let printable = k.key_char.as_deref().filter(|c| {
                    !c.is_empty()
                        && !c.chars().any(char::is_control)
                        && !sec
                        && !m.control
                        && !m.alt
                });
                let Some(text) = printable else { return };
                let f = format!("{}{text}", self.filter);
                window.focus(&self.filter_focus, cx);
                self.set_filter(f, cx);
            }
        }
        self.scroll_to_cursor();
        cx.stop_propagation();
        cx.notify();
    }

    /// Access keys of the folder and session menus while the tree has the keyboard (R1 §1.8). True if handled.
    fn menu_access_key(
        &mut self,
        key: &str,
        m: &gpui::Modifiers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(target) = self.menu.as_ref().map(|m| m.target.clone()) else {
            return false;
        };
        if key == "escape" {
            self.menu = None;
            cx.notify();
            return true;
        }
        if secondary(m) || m.alt || m.control {
            return false;
        }
        match target {
            MenuTarget::Folder(path) => self.folder_menu_key(&path, key, window, cx),
            MenuTarget::Session(id) => self.session_menu_key(&id, key, window, cx),
            _ => false,
        }
    }

    /// Folder menu by access key: new **S**ession here, **N**ew subfolder, **O**pen all, **R**ename, **U**ngroup,
    /// **D**elete folder….
    pub(super) fn folder_menu_key(
        &mut self,
        path: &[String],
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match key {
            "o" => {
                self.menu = None;
                self.open_folder_all(path, window, cx);
            }
            "s" => {
                self.menu = None;
                self.open_editor(None, path.to_vec(), window, cx);
            }
            "x" => {
                self.menu = None;
                // S4: the menu acts on this folder, never on an invisible earlier selection.
                let key = Key::Folder(path.to_vec());
                if !self.tree.sel.contains(&key) {
                    self.tree.sel.clear();
                    self.set_cursor(Some(key));
                }
                self.open_run_on(window, cx);
            }
            "n" => {
                self.menu = None;
                self.start_new_folder(Some(path.to_vec()), window, cx);
            }
            "r" => {
                self.menu = None;
                self.set_cursor(Some(Key::Folder(path.to_vec())));
                self.start_rename(window, cx);
            }
            "u" => {
                self.menu = None;
                self.ungroup(path, cx);
            }
            "d" => {
                self.menu = None;
                let key = Key::Folder(path.to_vec());
                if self.tree.sel.len() > 1 && self.tree.sel.contains(&key) {
                    let (s, f) = self.selection_payload();
                    self.request_delete(s, f, window, cx);
                } else {
                    self.request_delete(Vec::new(), vec![path.to_vec()], window, cx);
                }
            }
            "m" => {
                self.menu = None;
                let key = Key::Folder(path.to_vec());
                if !self.tree.sel.contains(&key) {
                    self.tree.sel.clear();
                    self.set_cursor(Some(key));
                }
                self.open_move_picker(window, cx);
            }
            _ => return false,
        }
        cx.notify();
        true
    }

    /// Session menu by access key: **C**onnect, connect in a new **T**ab, **E**dit, **R**ename, **D**elete….
    pub(super) fn session_menu_key(
        &mut self,
        id: &str,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(e) = self.entry_by_id(id).cloned() else {
            return false;
        };
        match key {
            "o" if self.selection_size_with(id).is_some() => {
                self.menu = None;
                self.open_tree_selection(window, cx);
            }
            "c" | "t" => {
                self.menu = None;
                self.open_entry(&e, key == "t", window, cx);
            }
            "e" => {
                self.menu = None;
                self.open_editor(Some(id.to_string()), Vec::new(), window, cx);
            }
            // "Change saved password…": offered only when the menu found a stored login password.
            "p" if self.menu_password.as_deref() == Some(id) => {
                self.open_password_sheet(id, window, cx);
            }
            "r" | "d" | "m" if e.origin == myxterm_sessions::Origin::Saved => {
                self.menu = None;
                if self.store.as_ref().is_some_and(|s| s.get(id).is_none()) {
                    return true;
                }
                if !matches!(&self.tree.cursor, Some(Key::Session(c) | Key::Favorite(c)) if c == id)
                {
                    self.tree.sel.clear();
                    self.set_cursor(Some(Key::Session(id.to_string())));
                }
                let in_sel = self.tree.sel.len() > 1
                    && (self.tree.sel.contains(&Key::Session(id.to_string()))
                        || self.tree.sel.contains(&Key::Favorite(id.to_string())));
                match key {
                    "r" => self.start_rename(window, cx),
                    "m" => self.open_move_picker(window, cx),
                    _ if in_sel => {
                        let (s, f) = self.selection_payload();
                        self.request_delete(s, f, window, cx);
                    }
                    _ => self.request_delete(vec![id.to_string()], Vec::new(), window, cx),
                }
            }
            _ => return false,
        }
        cx.notify();
        true
    }

    /// "Open all" on a folder (SESS-102): every session inside it, sub-folders included, through the one bulk path
    /// (asks above ten; PROD always opens without connecting: WORKSPACES_R1 Q4/S4).
    pub(super) fn open_folder_all(
        &mut self,
        path: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ids = self
            .store
            .as_ref()
            .map(|s| s.in_folder(path))
            .unwrap_or_default();
        self.request_open_many(ids, format!("Folder: {}.", path.join(" / ")), window, cx);
    }

    /// "Open N selected" / Enter on a multi-selection: the selected sessions, and every session inside selected
    /// folders, each once, in that order.
    pub(super) fn open_tree_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (sessions, folders) = self.selection_payload();
        let mut ids = sessions;
        if let Some(store) = self.store.as_ref() {
            for f in &folders {
                ids.extend(store.in_folder(f));
            }
        }
        let mut seen = HashSet::new();
        ids.retain(|id| seen.insert(id.clone()));
        self.request_open_many(ids, "From the selection.".into(), window, cx);
    }

    pub(super) fn ask(&mut self, confirm: Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        self.tree.confirm = Some(confirm);
        window.focus(&self.tree.confirm_focus, cx);
        cx.notify();
    }

    fn close_confirm(&mut self, confirmed: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.tree.confirm.take() else {
            return;
        };
        window.focus(&self.tree.focus, cx);
        if confirmed {
            match c.action {
                ConfirmAction::OpenAll(ids) => self.open_many(&ids, window, cx),
                ConfirmAction::DeleteWorkspace(id) => self.delete_workspace(&id, window, cx),
                a @ ConfirmAction::Delete { .. } => self.run_delete(a, cx),
                ConfirmAction::Import(p) => self.finish_import(*p, cx),
            }
        }
        cx.notify();
    }

    /// The tree's confirmation sheet (Open all; Delete folder in slice 1).
    pub(super) fn tree_confirm_box(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let conf = self.tree.confirm.as_ref()?;
        let prod = conf.prod > 0;
        let on = conf.on_confirm;
        let mut body = div().flex().flex_col().gap_1();
        for l in &conf.lines {
            body = body.child(div().text_color(c(color::TEXT_SECONDARY)).child(l.clone()));
        }
        let button: gpui::SharedString = conf.button.clone().into();
        Some(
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
                        .track_focus(&self.tree.confirm_focus)
                        .on_key_down(cx.listener(|ws, ev: &KeyDownEvent, window, cx| {
                            match ev.keystroke.key.as_str() {
                                "escape" => ws.close_confirm(false, window, cx),
                                "tab" | "left" | "right" => {
                                    if let Some(c) = ws.tree.confirm.as_mut() {
                                        c.on_confirm = !c.on_confirm;
                                    }
                                    cx.notify();
                                }
                                "enter" | "space" => {
                                    let yes =
                                        ws.tree.confirm.as_ref().is_some_and(|c| c.on_confirm);
                                    ws.close_confirm(yes, window, cx);
                                }
                                _ => return,
                            }
                            cx.stop_propagation();
                        }))
                        .w(px(480.0))
                        .max_w(gpui::relative(0.92))
                        .p_4()
                        .bg(c(color::SURFACE))
                        .border_1()
                        .border_color(c(if prod {
                            color::PROD
                        } else {
                            color::SEPARATOR_STRONG
                        }))
                        .rounded(px(size::R_XL))
                        .shadow(theme::elevation(3))
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_size(px(14.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c(color::TEXT))
                                .when(prod, |d| d.child(env_plate("prod", true)))
                                .child(conf.title.clone()),
                        )
                        .child(body)
                        .child(
                            div()
                                .text_size(px(size::CAPTION))
                                .text_color(c(color::TEXT_TERTIARY))
                                .child("tab to the other button, then ↩ · esc cancels"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .justify_end()
                                .items_center()
                                .gap_3()
                                .child(
                                    Self::button("tree-confirm-cancel", "", "取消", false)
                                        .when(!on, |d| d.shadow(theme::focus_ring()))
                                        .on_click(cx.listener(|ws, _, window, cx| {
                                            ws.close_confirm(false, window, cx)
                                        })),
                                )
                                .child(
                                    Self::button_kind(
                                        "tree-confirm-ok",
                                        "",
                                        "",
                                        ButtonKind::Danger,
                                    )
                                    .child(button)
                                    .when(prod, |d| {
                                        d.bg(c(color::PROD)).text_color(c(color::ON_FILL))
                                    })
                                    .when(on, |d| d.shadow(theme::focus_ring()))
                                    .on_click(cx.listener(
                                        |ws, _, window, cx| ws.close_confirm(true, window, cx),
                                    )),
                                ),
                        ),
                ),
        )
    }

    /// The virtualized tree (R1 F3): only the visible rows are built each frame.
    pub(super) fn tree_list(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let n = self.tree.rows.len();
        let can_drop = self.tree.drag.as_ref().is_some_and(|t| t.valid);
        div()
            .id("session-tree")
            .flex_1()
            .min_h_0()
            .track_focus(&self.tree.focus)
            .key_context("SessionTree")
            .on_key_down(cx.listener(Self::tree_key))
            .on_action(cx.listener(|ws, _: &FocusSessionFilter, window, cx| {
                window.focus(&ws.filter_focus, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|ws, _: &TreeUndo, _, cx| ws.tree_undo(None, cx)))
            .on_action(cx.listener(|ws, _: &TreeSelectAll, _, cx| {
                ws.select_all_rows();
                cx.notify();
            }))
            .on_action(cx.listener(|ws, _: &TreeCut, _, cx| ws.tree_cut(cx)))
            .on_action(cx.listener(|ws, _: &TreePaste, _, cx| ws.tree_paste(cx)))
            // One drop target for the whole list (rows, "Saved", the empty area below): the target comes from
            // the last drag move, and `can_drop` uses the same answer, so highlight and drop always agree.
            .on_drag_move(cx.listener(Self::tree_drag_move))
            .can_drop(move |_, _, _| can_drop)
            .on_drop(cx.listener(|ws, d: &DraggedNodes, _, cx| ws.tree_drop(d, cx)))
            .child(
                gpui::uniform_list(
                    "session-tree-rows",
                    n,
                    cx.processor(|ws, range: std::ops::Range<usize>, window, cx| {
                        range
                            .map(|i| ws.tree_row(i, window, cx))
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.tree.scroll)
                // Rows are laid out as roots at the list's width and take `w_full` inside this 6 px inset. A row
                // without a width shrinks to its content: that made the Local row a pill and put every marker
                // right after the name (ENV_COLOUR_R1 §5.1, §2.2).
                .px(px(6.0))
                .size_full(),
            )
    }

    fn tree_row(
        &mut self,
        i: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(row) = self.tree.rows.get(i).copied() else {
            return div().h(px(ROW_H)).into_any_element();
        };
        let tree_focused = self.tree.focus.is_focused(window);
        let wide = sidebar_w(window) >= ADDRESS_MIN_SIDEBAR;
        match row {
            Row::Group(g, count) => self.group_row(i, g, count, cx),
            Row::Folder {
                folder,
                depth,
                expanded,
                count,
            } => self.folder_row(i, folder, depth, expanded, count, tree_focused, cx),
            Row::Local => self.session_row(
                i,
                SessionRowData {
                    id: "local".into(),
                    name: shell_name(),
                    detail: crate::platform::local_label().into(),
                    env: None,
                    depth: 0,
                    kind: Kind::Local,
                    draggable: false,
                },
                tree_focused,
                wide,
                cx,
            ),
            Row::Session { entry, depth } => {
                let Some(e) = self.saved_entries().get(entry as usize) else {
                    return div().h(px(ROW_H)).into_any_element();
                };
                let data = SessionRowData::of(e, depth, true);
                self.session_row(i, data, tree_focused, wide, cx)
            }
            Row::Favorite { entry } => {
                let Some(e) = self.saved_entries().get(entry as usize) else {
                    return div().h(px(ROW_H)).into_any_element();
                };
                // Favorites list a session twice; drag it from its folder (R1 §2.1).
                let data = SessionRowData::of(e, 0, false);
                self.session_row(i, data, tree_focused, wide, cx)
            }
            Row::SshConfig { entry } => {
                let Some(e) = self.imported.get(entry as usize) else {
                    return div().h(px(ROW_H)).into_any_element();
                };
                let data = SessionRowData::of(e, 0, false);
                self.session_row(i, data, tree_focused, wide, cx)
            }
            Row::NewFolder { depth } => self.new_folder_row(i, depth),
        }
    }

    fn group_row(
        &self,
        i: usize,
        g: Group,
        count: u32,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let label = match g {
            Group::Local => "本地",
            Group::Favorites => "收藏",
            Group::Saved => "已保存",
            Group::SshConfig => "~/.ssh/config",
        };
        let _ = cx;
        // ENV_COLOUR_R1 §5.3: caps 11 px secondary with 12 px above, so the labels read as headings and not as two
        // more rows (kept rather than dropped: "Saved" is the top level's drop target). The file path keeps its case.
        let label = if g == Group::SshConfig {
            gpui::SharedString::from(label)
        } else {
            gpui::SharedString::from(label.to_uppercase())
        };
        // The top level is a drop target: "Saved" lights up like a folder row (R1 §2.2).
        let target = g == Group::Saved
            && self
                .tree
                .drag
                .as_ref()
                .and_then(DropTarget::highlight)
                .is_some_and(<[String]>::is_empty);
        div()
            .id(("group-row", i))
            .when(target, |d| {
                d.bg(c(color::SELECTED))
                    .border_1()
                    .border_color(c(color::ACCENT))
                    .rounded(px(size::R_MD))
            })
            .w_full()
            .h(px(ROW_H))
            .flex_none()
            .px(px(8.0))
            .pt(px(if i == 0 { 4.0 } else { 12.0 }))
            .flex()
            .items_center()
            .gap_1()
            .text_size(px(size::TAG))
            .font_weight(FontWeight::MEDIUM)
            .text_color(c(color::TEXT_SECONDARY))
            .child(label)
            .when(g == Group::SshConfig, |d| {
                d.child(icon("lock", 12.0, color::TEXT_TERTIARY))
            })
            .when(count > 0 && g != Group::Saved, |d| {
                d.child(
                    div()
                        .ml_auto()
                        .font_family(theme::MONO_FONT)
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::TEXT_TERTIARY))
                        .child(count.to_string()),
                )
            })
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn folder_row(
        &self,
        i: usize,
        folder: u32,
        depth: u16,
        expanded: bool,
        count: u32,
        tree_focused: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let node = &self.tree.index.folders[folder as usize];
        let path = node.path.clone();
        let selected = self.row_selected(i);
        let renaming = matches!(
            self.tree.edit.as_ref().map(|e| &e.target),
            Some(EditTarget::RenameFolder(p)) if *p == node.path
        );
        let indent = row_x0(depth);
        // "N prod" on a collapsed folder that holds PROD sessions, from the index (ENV_COLOUR_R1 §2.5).
        let prod = st::collapsed_prod(node, expanded);
        let empty = node.total == 0;
        let tip = format!(
            "{} · {} session{}",
            path.join(" / "),
            node.total,
            if node.total == 1 { "" } else { "s" }
        );
        let selected = selected || self.row_in_selection(i);
        let cut = self.row_cut(i);
        let drop_here = self
            .tree
            .drag
            .as_ref()
            .and_then(DropTarget::highlight)
            .is_some_and(|p| p == path.as_slice());
        let draggable = !renaming && self.arrangement_locked().is_none();
        let (p_menu, p_click, p_chev) = (path.clone(), path.clone(), path.clone());
        let k_release = Key::Folder(path.clone());
        let label = if draggable {
            self.drag_label(i)
        } else {
            gpui::SharedString::default()
        };
        let ws_weak = cx.weak_entity();
        let hc = !theme::tints();
        // ENV_COLOUR_R1 §7.2: one filled glyph, closed whether expanded or not (the chevron is the only expansion
        // signal); the open variant in ACCENT only while this row is the drop target (HC: TEXT); 50 % when empty.
        let glyph = if drop_here {
            icon(
                "tree-folder-open",
                16.0,
                if hc { color::TEXT } else { color::ACCENT },
            )
            .into_any_element()
        } else {
            div()
                .flex_none()
                .when(empty, |d| d.opacity(0.5))
                .child(icon("tree-folder", 16.0, color::FOLDER))
                .into_any_element()
        };
        div()
            .id(("folder-row", i))
            .w_full()
            .h(px(ROW_H))
            .flex_none()
            .rounded(px(size::R_MD))
            .when(cut, |d| d.opacity(0.5))
            .when(selected, |d| {
                d.bg(c(color::SELECTED))
                    .when(tree_focused, |d| d.shadow(theme::focus_ring()))
            })
            .when(!selected, |d| d.hover(|s| s.bg(c(color::HOVER))))
            // Drop target: SELECTED + 1 px accent (R1 §2.2); also while hovering any row inside it.
            .when(drop_here && !hc, |d| {
                d.bg(c(color::SELECTED))
                    .border_1()
                    .border_color(c(color::ACCENT))
            })
            .when(drop_here && hc, |d| {
                d.bg(c(color::SELECTED))
                    .border_2()
                    .border_color(c(color::TEXT))
            })
            .tooltip(crate::files_panel::tip(tip, &[]))
            .when(draggable, |d| {
                d.on_drag(
                    DraggedNodes {
                        origin: Key::Folder(path.clone()),
                        label,
                    },
                    move |v, _, _, cx| chip(v, &ws_weak, cx),
                )
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |ws, ev: &MouseDownEvent, window, cx| {
                    let key = Key::Folder(p_menu.clone());
                    if !ws.tree.sel.contains(&key) {
                        ws.tree.sel.clear();
                    }
                    ws.set_cursor(Some(key));
                    window.focus(&ws.tree.focus, cx);
                    ws.open_menu(MenuTarget::Folder(p_menu.clone()), ev.position, cx)
                }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |ws, ev: &MouseDownEvent, window, cx| {
                    ws.click_select(i, &ev.modifiers);
                    window.focus(&ws.tree.focus, cx);
                    if ev.click_count >= 2 && !ev.modifiers.shift && !secondary(&ev.modifiers) {
                        ws.toggle_folder(&p_click, ev.modifiers.alt, cx);
                    }
                    cx.notify();
                }),
            )
            .on_click(cx.listener(move |ws, _, _, cx| {
                ws.click_release(&k_release);
                cx.notify();
            }))
            .pl(px(indent))
            .flex()
            .items_center()
            .gap(px(8.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(c(color::TEXT_SECONDARY))
            .child(row_prefix(
                Some(
                    div()
                        .id(("folder-chevron", i))
                        .w(px(CHEVRON_SLOT))
                        .h(px(16.0))
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .rounded(px(size::R_SM))
                        .cursor_pointer()
                        .hover(|s| s.bg(c(color::HOVER)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |ws, ev: &MouseDownEvent, window, cx| {
                                ws.set_cursor(Some(Key::Folder(p_chev.clone())));
                                window.focus(&ws.tree.focus, cx);
                                ws.toggle_folder(&p_chev, ev.modifiers.alt, cx);
                                cx.stop_propagation();
                            }),
                        )
                        .child(icon(
                            if expanded {
                                "chevron-down"
                            } else {
                                "chevron-right"
                            },
                            12.0,
                            color::TEXT_TERTIARY,
                        ))
                        .into_any_element(),
                ),
                glyph,
            ))
            .when(renaming, |d| d.children(self.edit_field()))
            .when(!renaming, |d| {
                d.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(node.name().to_string()),
                )
            })
            .when_some(prod, |d, n| {
                d.child(
                    div()
                        .flex_none()
                        .text_size(px(size::UI_SECONDARY))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(c(color::PROD_TEXT))
                        .child(format!("{n} prod")),
                )
            })
            .child(
                div()
                    .pr_2()
                    .text_size(px(size::UI_SECONDARY))
                    .font_weight(FontWeight::NORMAL)
                    .text_color(c(color::TEXT_TERTIARY))
                    .child(count.to_string()),
            )
            .into_any_element()
    }
}

/// What a session row shows (owned: only visible rows are built, so this is a handful per frame).
pub(super) struct SessionRowData {
    pub id: String,
    pub name: String,
    pub detail: String,
    pub env: Option<String>,
    pub depth: u16,
    pub kind: Kind,
    /// A saved session in its folder (not its Favorites copy, not `~/.ssh/config`).
    pub draggable: bool,
}

impl SessionRowData {
    fn of(e: &Entry, depth: u16, in_tree: bool) -> SessionRowData {
        SessionRowData {
            id: e.id.clone(),
            name: e.name.clone(),
            detail: e.label(),
            env: e.environment.clone(),
            depth,
            kind: e.kind,
            draggable: in_tree && e.origin == myxterm_sessions::Origin::Saved,
        }
    }
}

impl Workspace {
    pub(super) fn session_row(
        &self,
        i: usize,
        d: SessionRowData,
        tree_focused: bool,
        wide: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let SessionRowData {
            id,
            name,
            detail,
            env,
            depth,
            kind,
            draggable,
        } = d;
        let selected = self.row_selected(i);
        let renaming = selected
            && matches!(
                self.tree.edit.as_ref().map(|e| &e.target),
                Some(EditTarget::RenameSession(r)) if *r == id
            );
        let open = id != "local" && self.is_open(&id);
        let key = self.key_at(i);
        let indent = row_x0(depth);
        // ENV_COLOUR_R1 §2.7: the address is a column decided per sidebar, not per row (a per-row fit made it
        // appear on 3 of 19 rows). Below the width it is in the tooltip, on the card and in the editor.
        let show_detail = wide;
        let tip = match kind_note(kind) {
            Some(note) => format!("{name}  {detail}  ·  {note}"),
            None => format!("{name}  {detail}"),
        };
        let selected = selected || self.row_in_selection(i);
        let cut = self.row_cut(i);
        let draggable = draggable && !renaming && self.arrangement_locked().is_none();
        let label = if draggable {
            self.drag_label(i)
        } else {
            gpui::SharedString::default()
        };
        let ws_weak = cx.weak_entity();
        let (k_menu, k_drag, k_release) = (key.clone(), key.clone(), key);
        let menu_id = id.clone();
        div()
            .id(("session-row", i))
            .relative()
            .w_full()
            .h(px(ROW_H))
            .flex_none()
            .pl(px(indent))
            .pr_2()
            .flex()
            .items_center()
            .gap(px(8.0))
            .rounded(px(size::R_MD))
            .tooltip(crate::files_panel::tip(tip, &[]))
            .when(cut, |d| d.opacity(0.5))
            .when(selected, |d| {
                d.bg(c(color::SELECTED))
                    .when(tree_focused, |d| d.shadow(theme::focus_ring()))
            })
            .when(!selected, |d| d.hover(|s| s.bg(c(color::HOVER))))
            .cursor_pointer()
            .when_some(k_drag.filter(|_| draggable), |d, origin| {
                d.on_drag(DraggedNodes { origin, label }, move |v, _, _, cx| {
                    chip(v, &ws_weak, cx)
                })
            })
            .when(id != "local", |d| {
                d.on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |ws, ev: &MouseDownEvent, window, cx| {
                        if !k_menu.as_ref().is_some_and(|k| ws.tree.sel.contains(k)) {
                            ws.tree.sel.clear();
                        }
                        ws.set_cursor(k_menu.clone());
                        window.focus(&ws.tree.focus, cx);
                        ws.open_menu(MenuTarget::Session(menu_id.clone()), ev.position, cx)
                    }),
                )
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |ws, ev: &MouseDownEvent, window, cx| {
                    ws.click_select(i, &ev.modifiers);
                    window.focus(&ws.tree.focus, cx);
                    if ev.click_count >= 2 && !secondary(&ev.modifiers) {
                        ws.open_selected(ev.modifiers.shift, window, cx);
                        // Opening is the user's act, so the opened tab keeps the keyboard (BUG-078). The list's
                        // `track_focus` runs after this row's handler in the same mouse-down and would take focus
                        // back to the tree, sending the next typed keys to its filter; stop it here. Nothing else
                        // moves: without a tab yet (a keychain read first, a system client) focus stays on the tree,
                        // where it was put above.
                        window.prevent_default();
                    }
                    cx.notify();
                }),
            )
            .on_click(cx.listener(move |ws, _, _, cx| {
                if let Some(k) = &k_release {
                    ws.click_release(k);
                }
                cx.notify();
            }))
            .child(row_prefix(
                None,
                icon(kind_icon(kind), 16.0, color::TEXT_TERTIARY).into_any_element(),
            ))
            .when(renaming, |d| d.children(self.edit_field()))
            .when(!renaming, |d| {
                d.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_color(c(color::TEXT))
                        .when(selected, |d| d.font_weight(FontWeight::MEDIUM))
                        .child(name),
                )
            })
            .when(show_detail && !renaming, |d| {
                d.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .font_family(theme::MONO_FONT)
                        .text_size(px(size::CAPTION))
                        .text_color(c(color::TEXT_TERTIARY))
                        .child(detail),
                )
            })
            // ENV_COLOUR_R1 §2.1 / §2.2: the marker (PROD plate, quiet marker or label) at the row's right edge,
            // so marks form one column; then the open ring, whose slot is always kept so the column stays straight.
            .children(env_marker(env.as_deref()))
            .when(id != "local", |d| {
                d.child(if open {
                    open_mark()
                } else {
                    div().w(px(6.0)).flex_none()
                })
            })
            .into_any_element()
    }
}

/// What the inline edit row edits (R1 §1.3 / §1.4: one inline row serves create and rename).
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) enum EditTarget {
    /// A new folder under this parent (empty = the top level).
    NewFolder(Vec<String>),
    RenameFolder(Vec<String>),
    RenameSession(String),
}

pub(super) struct TreeEdit {
    pub target: EditTarget,
    pub input: Entity<TextInput>,
    pub error: Option<String>,
    _blur: Subscription,
}

/// One undoable tree operation (the workspace keeps the last [`UNDO_MAX`]).
pub(super) struct UndoItem {
    seq: u64,
    label: String,
    undo: myxterm_sessions::Undo,
    /// The store revision right after the operation: undo only applies while nothing else changed since.
    after: u64,
    collapsed: HashSet<Vec<String>>,
}

pub(super) const UNDO_MAX: usize = 20;

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// A folder path for messages ("the top level" for the root).
fn place(path: &[String]) -> String {
    if path.is_empty() {
        "顶层".into()
    } else {
        path.join(" / ")
    }
}

impl Workspace {
    /// Why the tree can't be changed right now (mutation items show this and stay disabled), or `None`.
    pub(super) fn tree_lock_reason(&self) -> Option<&'static str> {
        match &self.store {
            None => Some("已保存的会话当前不可用"),
            Some(s) if s.read_only() => Some("由更高版本的 MyXterm 保存，当前仅可读取"),
            Some(s) if s.locked().is_some() => Some("便携数据文件夹为只读"),
            Some(_) if self.tree.locked => Some("会话树已锁定，可在“设置 → 主机”中解锁"),
            Some(_) => None,
        }
    }

    /// One tree mutation: one write, one undo entry, and a toast that offers Undo (R1 §1.6).
    /// `Ok(false)`: nothing to do (no write, no toast). `Err`: the refusal in words; nothing changed.
    pub(super) fn tree_apply(
        &mut self,
        op: Op,
        done: String,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        if let Some(why) = self.tree_lock_reason() {
            return Err(format!("{why}."));
        }
        let collapsed = self.tree.collapsed.clone();
        let Some(store) = self.store.as_mut() else {
            return Ok(false);
        };
        match store.apply(op) {
            Ok(None) => Ok(false),
            Ok(Some(undo)) => {
                self.tree.undo_seq += 1;
                let seq = self.tree.undo_seq;
                let after = store.revision();
                self.tree.undo.push(UndoItem {
                    seq,
                    label: done.clone(),
                    undo,
                    after,
                    collapsed,
                });
                if self.tree.undo.len() > UNDO_MAX {
                    self.tree.undo.remove(0);
                }
                self.push_toast_with(done, Some(toasts::ToastAction::Undo(seq)), cx);
                Ok(true)
            }
            Err(e) => Err(e.to_string()),
        }
    }

    /// [`Self::tree_apply`] with a refusal shown as a banner.
    pub(super) fn tree_apply_or_say(
        &mut self,
        op: Op,
        done: String,
        cx: &mut Context<Self>,
    ) -> bool {
        match self.tree_apply(op, done, cx) {
            Ok(changed) => changed,
            Err(why) => {
                self.banner = Some(format!("Couldn't change the saved sessions: {why}"));
                cx.notify();
                false
            }
        }
    }

    /// Undoes the latest tree operation (`seq`: only if it is still the latest; the toast's Undo).
    /// Refused when the store changed in between, so an undo never overwrites a later edit.
    pub(super) fn tree_undo(&mut self, seq: Option<u64>, cx: &mut Context<Self>) {
        let Some(top) = self.tree.undo.last() else {
            self.info = Some("Nothing to undo in the session tree.".into());
            cx.notify();
            return;
        };
        if seq.is_some_and(|s| s != top.seq) {
            self.banner = Some("Can't undo that any more: a later change came after it.".into());
            cx.notify();
            return;
        }
        let Some(store) = self.store.as_mut() else {
            return;
        };
        if store.revision() != top.after {
            self.tree.undo.clear();
            self.banner =
                Some("Can't undo: the saved sessions changed since (nothing was changed).".into());
            cx.notify();
            return;
        }
        let Some(item) = self.tree.undo.pop() else {
            return;
        };
        match store.undo(item.undo) {
            Ok(()) => {
                let rev = store.revision();
                // The state now equals the one right after the previous operation.
                if let Some(prev) = self.tree.undo.last_mut() {
                    prev.after = rev;
                }
                self.tree.collapsed = item.collapsed;
                self.collapsed_changed();
                self.push_toast(format!("Undone: {}", item.label.trim_end_matches('.')), cx);
            }
            Err(e) => self.banner = Some(format!("Couldn't undo: {e}")),
        }
        cx.notify();
    }

    /// Where "New folder" goes: the cursor's folder, the cursor session's folder, or the top level (R1 §1.3).
    fn new_folder_parent(&self) -> Vec<String> {
        match &self.tree.cursor {
            Some(Key::Folder(p)) => p.clone(),
            Some(Key::Session(id)) => self
                .store
                .as_ref()
                .and_then(|s| s.get(id))
                .map(|e| e.folder.clone())
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    /// New folder / New subfolder: an inline edit row under the parent, "New folder" selected.
    pub(super) fn start_new_folder(
        &mut self,
        parent: Option<Vec<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(why) = self.tree_lock_reason() {
            self.banner = Some(format!("Can't add a folder: {why}."));
            cx.notify();
            return;
        }
        let parent = parent.unwrap_or_else(|| self.new_folder_parent());
        if !self.sidebar_open {
            self.sidebar_open = true;
        }
        if !self.filter.is_empty() {
            self.set_filter(String::new(), cx);
        }
        self.begin_edit(EditTarget::NewFolder(parent), "新建文件夹", window, cx);
    }

    /// F2: rename the cursor's folder or saved session inline.
    pub(super) fn start_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(why) = self.tree_lock_reason() {
            self.banner = Some(format!("Can't rename: {why}."));
            cx.notify();
            return;
        }
        match self.tree.cursor.clone() {
            Some(Key::Folder(p)) => {
                let name = p.last().cloned().unwrap_or_default();
                self.begin_edit(EditTarget::RenameFolder(p), &name, window, cx);
            }
            Some(Key::Session(id) | Key::Favorite(id)) => {
                let Some(name) = self
                    .store
                    .as_ref()
                    .and_then(|s| s.get(&id))
                    .map(|e| e.name.clone())
                else {
                    return;
                };
                self.begin_edit(EditTarget::RenameSession(id), &name, window, cx);
            }
            _ => {}
        }
    }

    fn begin_edit(
        &mut self,
        target: EditTarget,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.menu = None;
        let placeholder = match target {
            EditTarget::RenameSession(_) => "会话名称",
            _ => "文件夹名称",
        };
        let max = if matches!(target, EditTarget::RenameSession(_)) {
            128
        } else {
            64
        };
        let input = cx.new(|cx| TextInput::new(placeholder, text, cx).bare().max_len(max));
        input.update(cx, |i, cx| i.select_whole(cx));
        let fh = input.focus_handle(cx);
        window.focus(&fh, cx);
        // Leaving the field commits a valid name and drops an invalid one (R1 §1.3).
        let blur = cx.on_blur(&fh, window, |ws, window, cx| {
            ws.commit_edit(true, window, cx)
        });
        if let EditTarget::NewFolder(p) = &target
            && !p.is_empty()
        {
            self.set_collapsed(p, false);
        }
        self.tree.edit = Some(TreeEdit {
            target,
            input,
            error: None,
            _blur: blur,
        });
        self.refresh_tree();
        if let Some(i) = self.edit_row() {
            self.tree.scroll.scroll_to_item(i, ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    /// The row the inline editor is drawn in.
    fn edit_row(&self) -> Option<usize> {
        let edit = self.tree.edit.as_ref()?;
        match &edit.target {
            EditTarget::NewFolder(_) => self
                .tree
                .rows
                .iter()
                .position(|r| matches!(r, Row::NewFolder { .. })),
            EditTarget::RenameFolder(p) => self.row_of(&Key::Folder(p.clone())),
            EditTarget::RenameSession(id) => self
                .row_of(&Key::Session(id.clone()))
                .or_else(|| self.row_of(&Key::Favorite(id.clone()))),
        }
    }

    pub(super) fn row_of(&self, key: &Key) -> Option<usize> {
        let (ix, entries, imported) = (&self.tree.index, self.saved_entries(), &self.imported);
        self.tree
            .rows
            .iter()
            .position(|r| st::row_is(r, key, ix, entries, imported))
    }

    fn end_edit(&mut self, from_blur: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.tree.edit = None;
        if !from_blur {
            window.focus(&self.tree.focus, cx);
        }
        self.scroll_to_cursor();
        cx.notify();
    }

    /// Enter (or leaving the field): create or rename. An invalid name keeps the field open with the reason, except
    /// on blur, where it is dropped. An empty new folder creates nothing.
    pub(super) fn commit_edit(
        &mut self,
        from_blur: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(edit) = self.tree.edit.as_ref() else {
            return;
        };
        let name = edit.input.read(cx).text().trim().to_string();
        let target = edit.target.clone();
        let fail =
            |ws: &mut Workspace, why: String, window: &mut Window, cx: &mut Context<Self>| {
                if from_blur {
                    ws.end_edit(true, window, cx);
                } else if let Some(e) = ws.tree.edit.as_mut() {
                    e.error = Some(why);
                    cx.notify();
                }
            };
        match target {
            EditTarget::NewFolder(parent) => {
                if name.is_empty() {
                    return self.end_edit(from_blur, window, cx);
                }
                if let Err(why) = myxterm_sessions::validate_folder_name(&name) {
                    return fail(self, why, window, cx);
                }
                let mut path = parent.clone();
                path.push(name);
                let done = format!("Created folder {}.", place(&path));
                match self.tree_apply(Op::CreateFolder(path.clone()), done, cx) {
                    Ok(_) => {
                        self.end_edit(from_blur, window, cx);
                        self.set_cursor(Some(Key::Folder(path)));
                        self.scroll_to_cursor();
                    }
                    Err(why) => fail(self, why, window, cx),
                }
            }
            EditTarget::RenameFolder(path) => {
                if name.is_empty() || path.last() == Some(&name) {
                    return self.end_edit(from_blur, window, cx);
                }
                if let Err(why) = myxterm_sessions::validate_folder_name(&name) {
                    return fail(self, why, window, cx);
                }
                let done = format!(
                    "Renamed {} to {name}.",
                    path.last().map(String::as_str).unwrap_or_default()
                );
                let op = Op::RenameFolder {
                    path: path.clone(),
                    name: name.clone(),
                };
                match self.tree_apply(op, done, cx) {
                    Ok(_) => {
                        self.folder_renamed(&path, &name);
                        self.end_edit(from_blur, window, cx);
                    }
                    Err(why) => fail(self, why, window, cx),
                }
            }
            EditTarget::RenameSession(id) => {
                let Some(old) = self
                    .store
                    .as_ref()
                    .and_then(|s| s.get(&id))
                    .map(|e| e.name.clone())
                else {
                    return self.end_edit(from_blur, window, cx);
                };
                if name.is_empty() || name == old {
                    return self.end_edit(from_blur, window, cx);
                }
                // One undoable operation (RC1 S12.02): ⌘Z right after F2 restores the old name, and the toast
                // offers Undo. A plain `update` here left the history pointing past it ("changed since").
                let done = format!("Renamed {old} to {name}.");
                match self.tree_apply(Op::RenameSession { id, name }, done, cx) {
                    Ok(_) => self.end_edit(from_blur, window, cx),
                    Err(why) => fail(self, why, window, cx),
                }
            }
        }
    }

    /// The inline name field, with the refusal reason when there is one.
    fn edit_field(&self) -> Option<gpui::AnyElement> {
        let edit = self.tree.edit.as_ref()?;
        let err = edit.error.clone();
        Some(
            div()
                .id("tree-edit")
                .flex_1()
                .min_w_0()
                .h(px(22.0))
                .px_1()
                .flex()
                .items_center()
                .gap_1()
                .rounded(px(size::R_SM))
                .bg(c(color::APP))
                .border_1()
                .border_color(c(if err.is_some() {
                    color::ERROR
                } else {
                    color::ACCENT
                }))
                // Clicks in the field place the caret; they must not reach the row (that would commit).
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(div().flex_1().min_w_0().child(edit.input.clone()))
                .when_some(err, |d, err| {
                    d.tooltip(crate::files_panel::tip(err.clone(), &[]))
                        .child(icon("warning", 12.0, color::ERROR))
                        .child(
                            div()
                                .max_w(px(96.0))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(size::CAPTION))
                                .text_color(c(color::ERROR))
                                .child(err),
                        )
                })
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .into_any_element(),
        )
    }

    fn new_folder_row(&self, i: usize, depth: u16) -> gpui::AnyElement {
        div()
            .id(("new-folder-row", i))
            .w_full()
            .h(px(ROW_H))
            .flex_none()
            .pl(px(row_x0(depth)))
            .pr_2()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(row_prefix(
                None,
                icon("tree-folder", 16.0, color::FOLDER).into_any_element(),
            ))
            .children(self.edit_field())
            .into_any_element()
    }

    /// What the Delete key and "Delete…" act on: (session ids, folder paths), descendants of a folder dropped.
    pub(super) fn selection_payload(&self) -> (Vec<String>, Vec<Vec<String>>) {
        self.payload_of(&self.selected_keys())
    }

    pub(super) fn payload_of(&self, keys: &[Key]) -> (Vec<String>, Vec<Vec<String>>) {
        let (sessions, folders) = self.payload(keys);
        (sessions.into_iter().map(|(id, _)| id).collect(), folders)
    }

    /// (session id, its folder) pairs and top-most folders of `keys`, each item once. Linear in the store size:
    /// one id map, not a scan per key.
    pub(super) fn payload(&self, keys: &[Key]) -> st::Payload {
        let by_id: std::collections::HashMap<&str, &Entry> = self
            .saved_entries()
            .iter()
            .map(|e| (e.id.as_str(), e))
            .collect();
        let mut sessions = Vec::new();
        let mut folders = Vec::new();
        for k in keys {
            match k {
                Key::Folder(p) => folders.push(p.clone()),
                Key::Session(id) | Key::Favorite(id) => {
                    if let Some(e) = by_id.get(id.as_str()) {
                        sessions.push((id.clone(), e.folder.clone()));
                    }
                }
                Key::Local | Key::SshConfig(_) => {}
            }
        }
        st::normalize(sessions, folders)
    }

    /// Delete key / "Delete…": the §1.5 sheet for anything that holds sessions; an empty folder goes at once.
    pub(super) fn request_delete(
        &mut self,
        sessions: Vec<String>,
        folders: Vec<Vec<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(why) = self.tree_lock_reason() {
            self.banner = Some(format!("Can't delete: {why}."));
            cx.notify();
            return;
        }
        if sessions.is_empty() && folders.is_empty() {
            return;
        }
        let Some(store) = self.store.as_ref() else {
            return;
        };
        let mut ids: Vec<String> = sessions.clone();
        for f in &folders {
            ids.extend(store.in_folder(f));
        }
        let subfolders: usize = folders
            .iter()
            .filter_map(|f| self.tree.index.folder(f))
            .map(|n| n.subfolders as usize)
            .sum();
        let by_id: std::collections::HashMap<&str, &Entry> =
            store.entries().iter().map(|e| (e.id.as_str(), e)).collect();
        let prod = ids
            .iter()
            .filter(|id| {
                by_id
                    .get(id.as_str())
                    .and_then(|e| e.environment.as_deref())
                    .is_some_and(myxterm_sessions::is_prod_env)
            })
            .count();
        let open = ids.iter().filter(|id| self.is_open(id)).count();
        let n = ids.len();
        let one_folder = folders.len() == 1
            && ids.iter().all(|id| {
                by_id
                    .get(id.as_str())
                    .is_some_and(|e| e.folder.starts_with(&folders[0]))
            });
        let label = match (folders.as_slice(), sessions.as_slice()) {
            ([f], []) => format!(
                "\u{201c}{}\u{201d}",
                f.last().map(String::as_str).unwrap_or_default()
            ),
            ([], [id]) => format!(
                "\u{201c}{}\u{201d}",
                store.get(id).map(|e| e.name.as_str()).unwrap_or_default()
            ),
            (f, s) => {
                let mut parts = Vec::new();
                if !f.is_empty() {
                    parts.push(plural(f.len(), "folder", "folders"));
                }
                if !s.is_empty() {
                    parts.push(plural(s.len(), "session", "sessions"));
                }
                parts.join(" and ")
            }
        };
        let action = ConfirmAction::Delete {
            sessions,
            folders: folders.clone(),
            label: label.clone(),
        };
        if n == 0 {
            // Empty folders destroy nothing: no question, the toast offers Undo (R1 §1.5).
            return self.run_delete(action, cx);
        }
        let title = if one_folder {
            format!("删除 {label} 及其 {}？", plural(n, "session", "sessions"))
        } else {
            format!("删除 {label}？")
        };
        let mut lines = Vec::new();
        if subfolders > 0 {
            lines.push(format!(
                "{}.",
                plural(subfolders, "subfolder", "subfolders")
            ));
        }
        if prod > 0 {
            lines.push(format!(
                "{} PROD.",
                plural(prod, "session is", "sessions are")
            ));
        }
        if open > 0 {
            lines.push(format!(
                "{} open now: {} stay open and become unsaved.",
                if open == 1 {
                    "1 is".to_string()
                } else {
                    format!("{open} are")
                },
                if open == 1 {
                    "its tab stays"
                } else {
                    "their tabs"
                }
            ));
        }
        lines.push(
            "Saved credentials in the keychain are not deleted. Undo brings everything back."
                .into(),
        );
        self.ask(
            Confirm {
                title,
                lines,
                prod,
                button: if n == 1 {
                    "删除 1 个会话".into()
                } else {
                    format!("删除 {n} 个会话")
                },
                action,
                on_confirm: false,
            },
            window,
            cx,
        );
    }

    fn run_delete(&mut self, action: ConfirmAction, cx: &mut Context<Self>) {
        let ConfirmAction::Delete {
            sessions,
            folders,
            label,
        } = action
        else {
            return;
        };
        // Sessions open in a tab keep their identity (PROD strip, paste guard) after the saved copy is gone.
        if let Some(store) = self.store.as_ref() {
            let gone: Vec<Entry> = store
                .entries()
                .iter()
                .filter(|e| {
                    sessions.contains(&e.id) || folders.iter().any(|f| e.folder.starts_with(f))
                })
                .filter(|e| self.is_open(&e.id))
                .cloned()
                .collect();
            self.detached.extend(gone);
        }
        let mut ops: Vec<Op> = folders.iter().cloned().map(Op::DeleteFolder).collect();
        if !sessions.is_empty() {
            ops.push(Op::DeleteSessions(sessions));
        }
        let done = format!("Deleted {label}.");
        if self.tree_apply_or_say(Op::Batch(ops), done, cx) {
            let gone = folders.clone();
            st::rekey(&mut self.tree.collapsed, |p| {
                (!gone.iter().any(|g| p.starts_with(g))).then(|| p.to_vec())
            });
            self.collapsed_changed();
            if !self.cursor_visible() {
                let parent = folders
                    .first()
                    .map(|f| f[..f.len().saturating_sub(1)].to_vec())
                    .filter(|p| !p.is_empty());
                self.set_cursor(parent.map(Key::Folder));
            }
        }
        cx.notify();
    }

    /// "Ungroup": the folder goes, its sessions and sub-folders move up one level. Destroys nothing, so no question.
    pub(super) fn ungroup(&mut self, path: &[String], cx: &mut Context<Self>) {
        let n = self.tree.index.folder(path).map_or(0, |f| f.total as usize);
        let parent = path[..path.len().saturating_sub(1)].to_vec();
        let done = format!(
            "Ungrouped {}: {} moved to {}.",
            path.last().map(String::as_str).unwrap_or_default(),
            plural(n, "session", "sessions"),
            place(&parent)
        );
        if self.tree_apply_or_say(Op::Ungroup(path.to_vec()), done, cx) {
            let at = path.len() - 1;
            st::rekey(&mut self.tree.collapsed, |p| {
                if p == path {
                    None
                } else if p.starts_with(path) {
                    let mut q = p.to_vec();
                    q.remove(at);
                    Some(q)
                } else {
                    Some(p.to_vec())
                }
            });
            self.collapsed_changed();
            self.set_cursor(if parent.is_empty() {
                None
            } else {
                Some(Key::Folder(parent))
            });
        }
        cx.notify();
    }

    /// The folder menu's items (R1 §1.5 verbs; every item has an access key).
    pub(super) fn folder_menu_items(
        &self,
        mut items: gpui::Div,
        path: &[String],
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let n = self.store.as_ref().map_or(0, |s| s.in_folder(path).len());
        let lock = self.tree_lock_reason();
        let sep = || div().h(px(1.0)).my_1().bg(c(color::SEPARATOR));
        let p = path.to_vec();
        items = items.child(
            div()
                .px_3()
                .py_1()
                .text_size(px(size::CAPTION))
                .text_color(c(color::TEXT_TERTIARY))
                .child(format!(
                    "{} · {}",
                    path.join(" / "),
                    plural(n, "session", "sessions")
                )),
        );
        let entry = |id: &'static str,
                     icon_name: &'static str,
                     label: String,
                     key: &'static str,
                     danger: bool,
                     mutation: bool,
                     cx: &mut Context<Self>|
         -> gpui::AnyElement {
            match (mutation, lock) {
                (true, Some(why)) => menu_disabled(id, icon_name, label, why),
                _ => {
                    let p = p.clone();
                    with_access_key(Self::menu_item(id, icon_name, label, danger), key)
                        .on_click(cx.listener(move |ws, _, window, cx| {
                            ws.folder_menu_key(&p, key, window, cx);
                        }))
                        .into_any_element()
                }
            }
        };
        items = items
            .child(entry(
                "f-new",
                "plus",
                "在此新建会话…".into(),
                "s",
                false,
                false,
                cx,
            ))
            .child(entry(
                "f-sub",
                "folder-plus",
                "新建子文件夹".into(),
                "n",
                false,
                true,
                cx,
            ))
            .child(entry(
                "f-open",
                "plug",
                format!("全部打开（{n}）"),
                "o",
                false,
                false,
                cx,
            ))
            // AUTO-002: opens the Run on hosts tab with this folder's sessions (sub-folders included); runs nothing.
            .child(entry(
                "f-run",
                "server",
                format!("在 {n} 台主机上运行命令…"),
                "x",
                false,
                false,
                cx,
            ))
            .child(sep())
            .child(entry(
                "f-move",
                "arrow-right",
                "移动到…".into(),
                "m",
                false,
                true,
                cx,
            ))
            .child(entry(
                "f-rename",
                "gear",
                "重命名".into(),
                "r",
                false,
                true,
                cx,
            ))
            .child(entry(
                "f-ungroup",
                "folder",
                "取消分组".into(),
                "u",
                false,
                true,
                cx,
            ))
            .child(sep())
            .child(entry(
                "f-delete",
                "trash",
                "删除文件夹…".into(),
                "d",
                true,
                true,
                cx,
            ));
        if let Some(why) = lock {
            items = items.child(
                div()
                    .px_3()
                    .py_1()
                    .text_size(px(size::CAPTION))
                    .text_color(c(color::TEXT_TERTIARY))
                    .child(format!("{why}.")),
            );
        }
        items
    }
}

/// A menu row with its access key shown at the right (R1 §1.8).
pub(super) fn with_access_key(
    item: gpui::Stateful<gpui::Div>,
    key: &'static str,
) -> gpui::Stateful<gpui::Div> {
    item.child(
        div()
            .ml_auto()
            .font_family(theme::MONO_FONT)
            .text_size(px(size::CAPTION))
            .text_color(c(color::TEXT_TERTIARY))
            .child(key.to_uppercase()),
    )
}

/// A menu row that can't run now: greyed, no click, the reason in its tooltip.
pub(super) fn menu_disabled(
    id: &'static str,
    icon_name: &'static str,
    label: String,
    why: &'static str,
) -> gpui::AnyElement {
    div()
        .id(id)
        .h(px(28.0))
        .px_2()
        .mx_1()
        .flex()
        .items_center()
        .gap_2()
        .rounded(px(size::R_MD))
        .text_size(px(size::UI_TEXT))
        .text_color(c(color::TEXT_TERTIARY))
        .tooltip(crate::files_panel::tip(format!("{why}."), &[]))
        .child(icon(icon_name, 14.0, color::TEXT_TERTIARY))
        .child(label)
        .into_any_element()
}

/// What is dragged in the tree (R1 §2.1): the row the drag started on; the moved set is resolved at the drop
/// (the whole multi-selection when that row is in it).
#[derive(Clone)]
pub(super) struct DraggedNodes {
    pub origin: Key,
    pub label: gpui::SharedString,
}

/// The chip that follows the pointer: what moves, and (over a valid target) where to.
pub(super) struct NodesChip {
    label: gpui::SharedString,
    ws: gpui::WeakEntity<Workspace>,
}

impl Render for NodesChip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let line = self
            .ws
            .upgrade()
            .and_then(|w| w.read(cx).tree.drag.as_ref().and_then(DropTarget::line));
        div()
            .py_1()
            .px_2()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .rounded(px(size::R_SM))
            .bg(c(color::RAISED))
            .border_1()
            .border_color(c(color::ACCENT))
            .shadow(theme::elevation(2))
            .text_size(px(size::UI_TEXT))
            .text_color(c(color::TEXT))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(icon("folder", 14.0, color::TEXT_SECONDARY))
                    .child(self.label.clone()),
            )
            .when_some(line, |d, line| {
                d.child(
                    div()
                        .text_size(px(size::CAPTION))
                        .text_color(c(color::TEXT_SECONDARY))
                        .child(line),
                )
            })
    }
}

/// Where a drag would drop right now.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct DropTarget {
    /// The destination folder (empty = top level); `None` over a row that takes no drop.
    pub to: Option<Vec<String>>,
    /// The drop would move something (not into itself, not onto the current parent).
    pub valid: bool,
}

impl DropTarget {
    fn line(&self) -> Option<String> {
        let to = self.to.as_ref().filter(|_| self.valid)?;
        Some(format!("→ {}", place(to)))
    }

    /// The highlighted destination: a folder path, or the empty path for the top level ("Saved" header).
    pub fn highlight(&self) -> Option<&[String]> {
        self.to.as_deref().filter(|_| self.valid)
    }
}

/// The "Move to…" picker (R1 §2.6): a filtered, virtualized list of every folder, "Top level" first.
pub(super) struct MovePicker {
    pub input: Entity<TextInput>,
    pub keys: Vec<Key>,
    pub items: Vec<PickItem>,
    pub cursor: usize,
    pub scroll: UniformListScrollHandle,
    pub at: gpui::Point<gpui::Pixels>,
    _sub: Subscription,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum PickItem {
    Top,
    Folder(Vec<String>),
    /// No folder matches the typed path: create it there and move.
    Create(Vec<String>),
}

/// How far autoscroll reaches into the list from each edge, and its top speed (R1 §2.2).
const AUTOSCROLL_ZONE: f32 = 28.0;
const AUTOSCROLL_ROWS_PER_S: f32 = 20.0;
/// A pointer resting this long on a collapsed folder during a drag expands it (one-shot timer).
const AUTO_EXPAND: std::time::Duration = std::time::Duration::from_millis(700);

impl Workspace {
    /// The rows a selection-wide action acts on: the multi-selection, or the cursor.
    pub(super) fn selected_keys(&self) -> Vec<Key> {
        if self.tree.sel.len() > 1 {
            // In row order (one pass over the rows), then any selected rows a collapse or filter hid.
            let mut out: Vec<Key> = (0..self.tree.rows.len())
                .filter_map(|i| self.key_at(i))
                .filter(|k| self.tree.sel.contains(k))
                .collect();
            if out.len() < self.tree.sel.len() {
                let shown: HashSet<&Key> = out.iter().collect();
                let rest: Vec<Key> = self
                    .tree
                    .sel
                    .iter()
                    .filter(|k| !shown.contains(k))
                    .cloned()
                    .collect();
                out.extend(rest);
            }
            out
        } else {
            self.tree.cursor.iter().cloned().collect()
        }
    }

    pub(super) fn row_in_selection(&self, i: usize) -> bool {
        if self.tree.sel.len() < 2 {
            return false;
        }
        self.key_at(i).is_some_and(|k| self.tree.sel.contains(&k))
    }

    pub(super) fn row_cut(&self, i: usize) -> bool {
        !self.tree.cut.is_empty() && self.key_at(i).is_some_and(|k| self.tree.cut.contains(&k))
    }

    /// A click on row `i` with modifiers (R1 §1.8 / §2.1): Cmd/Ctrl toggles, Shift extends from the anchor.
    /// A plain mouse-down inside a multi-selection keeps it (it may start a drag); the click collapses it.
    pub(super) fn click_select(&mut self, i: usize, m: &gpui::Modifiers) {
        let Some(key) = self.key_at(i) else {
            return;
        };
        if m.shift {
            let anchor = self
                .tree
                .anchor
                .clone()
                .or_else(|| self.tree.cursor.clone())
                .unwrap_or_else(|| key.clone());
            self.select_range(&anchor, &key);
            self.tree.anchor = Some(anchor);
            self.set_cursor(Some(key));
        } else if secondary(m) {
            if self.tree.sel.is_empty()
                && let Some(c) = self.tree.cursor.clone()
            {
                self.tree.sel.insert(c);
            }
            if !self.tree.sel.remove(&key) {
                self.tree.sel.insert(key.clone());
            }
            self.tree.anchor = Some(key.clone());
            self.set_cursor(Some(key));
        } else if self.tree.sel.len() > 1 && self.tree.sel.contains(&key) {
            self.tree.pending_collapse = Some(key.clone());
            self.set_cursor(Some(key));
        } else {
            self.tree.sel.clear();
            self.tree.anchor = Some(key.clone());
            self.set_cursor(Some(key));
        }
    }

    /// Mouse-up without a drag on a row of a multi-selection: the selection becomes that row.
    pub(super) fn click_release(&mut self, key: &Key) {
        if self.tree.pending_collapse.as_ref() == Some(key) {
            self.tree.sel.clear();
            self.tree.anchor = Some(key.clone());
        }
        self.tree.pending_collapse = None;
    }

    /// Selects every selectable row between two keys (visible rows only: a collapsed folder counts as itself).
    fn select_range(&mut self, a: &Key, b: &Key) {
        let (Some(i), Some(j)) = (self.row_of(a), self.row_of(b)) else {
            return;
        };
        let (lo, hi) = (i.min(j), i.max(j));
        self.tree.sel = (lo..=hi)
            .filter(|r| st::selectable(&self.tree.rows[*r]))
            .filter_map(|r| self.key_at(r))
            .collect();
    }

    /// Shift+Up / Shift+Down.
    pub(super) fn extend_selection(&mut self, delta: isize) {
        let anchor = self
            .tree
            .anchor
            .clone()
            .or_else(|| self.tree.cursor.clone());
        self.move_cursor(delta);
        if let (Some(a), Some(c)) = (anchor.clone(), self.tree.cursor.clone()) {
            self.select_range(&a, &c);
            self.tree.anchor = Some(a);
        }
    }

    /// Cmd/Ctrl+A: every visible row.
    pub(super) fn select_all_rows(&mut self) {
        self.refresh_tree();
        self.tree.sel = (0..self.tree.rows.len())
            .filter(|r| st::selectable(&self.tree.rows[*r]))
            .filter_map(|r| self.key_at(r))
            .collect();
        if self.tree.cursor.is_none() {
            let first = (0..self.tree.rows.len()).find_map(|r| self.key_at(r));
            self.set_cursor(first);
        }
    }

    /// Escape in the tree: clear the cut, then the multi-selection; false when there was nothing to clear.
    pub(super) fn tree_escape_step(&mut self) -> bool {
        if !self.tree.cut.is_empty() {
            self.tree.cut.clear();
            return true;
        }
        if self.tree.sel.len() > 1 {
            self.tree.sel.clear();
            return true;
        }
        false
    }

    /// Why the arrangement can't change (read-only store, or "Lock arrangement").
    pub(super) fn arrangement_locked(&self) -> Option<&'static str> {
        self.tree_lock_reason()
    }

    /// Cmd/Ctrl+X: mark the selection for a move (rows dim until pasted or Escape).
    pub(super) fn tree_cut(&mut self, cx: &mut Context<Self>) {
        if let Some(why) = self.arrangement_locked() {
            self.banner = Some(format!("Can't move: {why}."));
            cx.notify();
            return;
        }
        self.tree.cut = self
            .selected_keys()
            .into_iter()
            .filter(|k| matches!(k, Key::Session(_) | Key::Folder(_)))
            .collect();
        cx.notify();
    }

    /// Cmd/Ctrl+V: move the cut rows into the cursor's folder.
    pub(super) fn tree_paste(&mut self, cx: &mut Context<Self>) {
        if self.tree.cut.is_empty() {
            return;
        }
        let to = self.new_folder_parent();
        let keys = std::mem::take(&mut self.tree.cut);
        self.move_keys(&keys, &to, cx);
        cx.notify();
    }

    /// Moves sessions and folders into `to` in one undoable write. Silent when nothing would change.
    pub(super) fn move_keys(
        &mut self,
        keys: &[Key],
        to: &[String],
        cx: &mut Context<Self>,
    ) -> bool {
        let (sessions, folders) = self.payload(keys);
        if folders.iter().any(|f| to.starts_with(f)) {
            self.banner = Some("不能将文件夹移入自身或其子文件夹。".into());
            cx.notify();
            return false;
        }
        let store = self.store.as_ref();
        let ids: Vec<String> = sessions
            .into_iter()
            .filter(|(_, f)| f != to)
            .map(|(id, _)| id)
            .collect();
        let folders: Vec<Vec<String>> = folders
            .into_iter()
            .filter(|f| f[..f.len() - 1] != *to)
            .collect();
        if ids.is_empty() && folders.is_empty() {
            return false; // onto its own parent: no write, no toast (R1 §2.2)
        }
        let what = match (ids.as_slice(), folders.as_slice()) {
            ([id], []) => store
                .and_then(|s| s.get(id))
                .map(|e| e.name.clone())
                .unwrap_or_default(),
            ([], [f]) => f.last().cloned().unwrap_or_default(),
            (i, f) => {
                let mut parts = Vec::new();
                if !f.is_empty() {
                    parts.push(plural(f.len(), "folder", "folders"));
                }
                if !i.is_empty() {
                    parts.push(plural(i.len(), "session", "sessions"));
                }
                parts.join(" and ")
            }
        };
        let mut ops: Vec<Op> = folders
            .iter()
            .map(|f| Op::MoveFolder {
                path: f.clone(),
                parent: to.to_vec(),
            })
            .collect();
        if !ids.is_empty() {
            ops.push(Op::Move {
                ids,
                folder: to.to_vec(),
            });
        }
        let done = format!("Moved {what} to {}.", place(to));
        if !self.tree_apply_or_say(Op::Batch(ops), done, cx) {
            return false;
        }
        // Collapse state and the cursor follow moved folders.
        for f in &folders {
            let mut dest = to.to_vec();
            dest.push(f[f.len() - 1].clone());
            st::rekey(&mut self.tree.collapsed, |p| Some(st::rebase(p, f, &dest)));
            if let Some(Key::Folder(c)) = &self.tree.cursor
                && c.starts_with(f)
            {
                self.tree.cursor = Some(Key::Folder(st::rebase(c, f, &dest)));
            }
            let sel: HashSet<Key> = self
                .tree
                .sel
                .drain()
                .map(|k| match k {
                    Key::Folder(p) => Key::Folder(st::rebase(&p, f, &dest)),
                    k => k,
                })
                .collect();
            self.tree.sel = sel;
        }
        if !folders.is_empty() {
            self.collapsed_changed();
        }
        if !to.is_empty() {
            self.set_collapsed(to, false);
        }
        true
    }

    /// The keys a drag that started on `origin` moves.
    fn drag_keys(&self, origin: &Key) -> Vec<Key> {
        if self.tree.sel.len() > 1 && self.tree.sel.contains(origin) {
            self.selected_keys()
        } else {
            vec![origin.clone()]
        }
    }

    /// The chip label for a drag from row `i` ("core-sw-1", "Firewalls (42)", "2 folders, 5 sessions").
    pub(super) fn drag_label(&self, i: usize) -> gpui::SharedString {
        if self.row_in_selection(i) {
            return gpui::SharedString::default(); // filled in by `chip_label` when the drag starts
        }
        self.single_label(i)
    }

    /// The chip text, computed once when a drag starts.
    pub(super) fn chip_label(&self, origin: &Key) -> gpui::SharedString {
        if self.tree.sel.len() > 1 && self.tree.sel.contains(origin) {
            let (ids, folders) = self.payload_of(&self.selected_keys());
            let mut parts = Vec::new();
            if !folders.is_empty() {
                parts.push(plural(folders.len(), "folder", "folders"));
            }
            if !ids.is_empty() {
                parts.push(plural(ids.len(), "session", "sessions"));
            }
            return parts.join(", ").into();
        }
        self.row_of(origin)
            .map(|i| self.single_label(i))
            .unwrap_or_default()
    }

    fn single_label(&self, i: usize) -> gpui::SharedString {
        match self.tree.rows.get(i) {
            Some(Row::Folder { folder, .. }) => {
                let f = &self.tree.index.folders[*folder as usize];
                format!("{} ({})", f.name(), f.total).into()
            }
            Some(Row::Session { entry, .. }) => self
                .saved_entries()
                .get(*entry as usize)
                .map(|e| e.name.clone())
                .unwrap_or_default()
                .into(),
            _ => gpui::SharedString::default(),
        }
    }

    /// Where a drop on row `row` (`None` = below the last row) would go, and whether it would move anything.
    fn drop_target(&self, row: Option<usize>, payload: &DragPayload) -> DropTarget {
        let to: Option<Vec<String>> = match row.and_then(|i| self.tree.rows.get(i)) {
            None => Some(Vec::new()),
            Some(Row::Group(Group::Saved, _)) => Some(Vec::new()),
            Some(Row::Folder { folder, .. }) => {
                Some(self.tree.index.folders[*folder as usize].path.clone())
            }
            Some(Row::Session { entry, .. }) => self
                .saved_entries()
                .get(*entry as usize)
                .map(|e| e.folder.clone()),
            // ~/.ssh/config, Local, Favorites and the edit row take no drop in v1 (R1 §2.2).
            Some(_) => None,
        };
        let valid = to.as_ref().is_some_and(|to| {
            let (sessions, folders) = (&payload.1, &payload.2);
            let into_itself = folders.iter().any(|f| to.starts_with(f));
            let moves = sessions.iter().any(|(_, f)| f != to)
                || folders.iter().any(|f| f[..f.len() - 1] != to[..]);
            !into_itself && moves
        });
        DropTarget { to, valid }
    }

    /// Pointer moves during a tree drag: target and highlight, not-allowed cursor, auto-expand, autoscroll.
    pub(super) fn tree_drag_move(
        &mut self,
        ev: &gpui::DragMoveEvent<DraggedNodes>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = ev.dragged_item().downcast_ref::<DraggedNodes>().cloned() else {
            return;
        };
        let b = ev.bounds;
        let pos = ev.event.position;
        if !b.contains(&pos) {
            self.tree.scroll_speed = 0.0;
            self.disarm_expand();
            if self.tree.drag.take().is_some() {
                cx.set_active_drag_cursor_style(gpui::CursorStyle::OperationNotAllowed, window);
                cx.notify();
            }
            return;
        }
        let off = f32::from(self.tree.scroll.0.borrow().base_handle.offset().y);
        let y = f32::from(pos.y - b.origin.y) - off;
        let i = (y / ROW_H).floor().max(0.0) as usize;
        let row = (i < self.tree.rows.len()).then_some(i);
        if self
            .tree
            .drag_payload
            .as_ref()
            .is_none_or(|p| p.0 != drag.origin)
        {
            let (sessions, folders) = self.payload(&self.drag_keys(&drag.origin));
            self.tree.drag_payload = Some((drag.origin.clone(), sessions, folders));
        }
        let Some(payload) = self.tree.drag_payload.as_ref() else {
            return;
        };
        let target = self.drop_target(row, payload);
        // Auto-expand: a collapsed folder under the pointer, keyed by path (indices shift on expand).
        match row.and_then(|i| self.tree.rows.get(i).copied()) {
            Some(Row::Folder {
                folder,
                expanded: false,
                ..
            }) if target.valid => {
                let path = self.tree.index.folders[folder as usize].path.clone();
                self.arm_expand(path, cx);
            }
            _ => self.disarm_expand(),
        }
        // Autoscroll near the edges, faster deeper into the zone.
        let top = f32::from(pos.y - b.origin.y);
        let bottom = f32::from(b.origin.y + b.size.height - pos.y);
        self.tree.scroll_speed = if top < AUTOSCROLL_ZONE {
            -AUTOSCROLL_ROWS_PER_S * (AUTOSCROLL_ZONE - top) / AUTOSCROLL_ZONE
        } else if bottom < AUTOSCROLL_ZONE {
            AUTOSCROLL_ROWS_PER_S * (AUTOSCROLL_ZONE - bottom) / AUTOSCROLL_ZONE
        } else {
            0.0
        };
        if self.tree.scroll_speed != 0.0 {
            self.ensure_autoscroll(cx);
        }
        if self.tree.drag.as_ref() != Some(&target) {
            let style = if target.valid {
                gpui::CursorStyle::Arrow
            } else {
                gpui::CursorStyle::OperationNotAllowed
            };
            cx.set_active_drag_cursor_style(style, window);
            self.tree.drag = Some(target);
            cx.notify();
        }
    }

    fn arm_expand(&mut self, path: Vec<String>, cx: &mut Context<Self>) {
        if self.tree.expand_path.as_ref() == Some(&path) {
            return;
        }
        self.tree.expand_seq += 1;
        let seq = self.tree.expand_seq;
        self.tree.expand_path = Some(path.clone());
        cx.spawn(async move |ws, cx| {
            cx.background_executor().timer(AUTO_EXPAND).await;
            let _ = ws.update(cx, |ws, cx| {
                if ws.tree.expand_seq == seq && cx.has_active_drag() {
                    ws.tree.expand_path = None;
                    ws.set_collapsed(&path, false);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn disarm_expand(&mut self) {
        if self.tree.expand_path.take().is_some() {
            self.tree.expand_seq += 1;
        }
    }

    /// Runs only while a drag is active and the pointer is in an edge zone; then it ends (idle stays at 0 %).
    fn ensure_autoscroll(&mut self, cx: &mut Context<Self>) {
        if self.tree.autoscrolling {
            return;
        }
        self.tree.autoscrolling = true;
        cx.spawn(async move |ws, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(16))
                    .await;
                let go = ws
                    .update(cx, |ws, cx| {
                        let v = ws.tree.scroll_speed;
                        if v == 0.0 || !cx.has_active_drag() {
                            ws.tree.autoscrolling = false;
                            ws.tree.scroll_speed = 0.0;
                            return false;
                        }
                        {
                            let state = ws.tree.scroll.0.borrow();
                            let h = &state.base_handle;
                            let off = h.offset();
                            let max = f32::from(h.max_offset().y);
                            let y = (f32::from(off.y) - v * ROW_H * 0.016).clamp(-max, 0.0);
                            h.set_offset(gpui::point(off.x, px(y)));
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !go {
                    break;
                }
            }
        })
        .detach();
    }

    /// Drop on the tree: the target recorded by the last drag move (so highlight and drop always agree).
    pub(super) fn tree_drop(&mut self, d: &DraggedNodes, cx: &mut Context<Self>) {
        let target = self.tree.drag.take();
        self.tree.drag_payload = None;
        self.disarm_expand();
        self.tree.scroll_speed = 0.0;
        if let Some(DropTarget {
            to: Some(to),
            valid: true,
        }) = target
        {
            let keys = self.drag_keys(&d.origin);
            self.move_keys(&keys, &to, cx);
        }
        cx.notify();
    }

    /// Escape during a drag: nothing changes.
    pub(super) fn cancel_tree_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !cx.has_active_drag() {
            return false;
        }
        cx.stop_active_drag(window);
        self.tree.drag = None;
        self.tree.drag_payload = None;
        self.disarm_expand();
        self.tree.scroll_speed = 0.0;
        cx.notify();
        true
    }

    /// "Move to…": the keyboard and accessibility route for moves (R1 §2.6).
    pub(super) fn open_move_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(why) = self.arrangement_locked() {
            self.banner = Some(format!("Can't move: {why}."));
            cx.notify();
            return;
        }
        let keys: Vec<Key> = self
            .selected_keys()
            .into_iter()
            .filter(|k| matches!(k, Key::Session(_) | Key::Favorite(_) | Key::Folder(_)))
            .collect();
        if keys.is_empty() {
            return;
        }
        self.menu = None;
        let at = self
            .cursor_row()
            .map(|i| self.row_anchor(i, window))
            .unwrap_or_else(|| gpui::point(px(sidebar_w(window) - 40.0), px(120.0)));
        let input = cx.new(|cx| {
            TextInput::new("文件夹（输入新路径可创建文件夹）", "", cx)
                .bare()
                .max_len(256)
        });
        let sub = cx.subscribe(&input, |ws, _, _: &crate::text_input::InputEvent, cx| {
            ws.refresh_picker(cx);
            cx.notify();
        });
        window.focus(&input.focus_handle(cx), cx);
        self.tree.picker = Some(MovePicker {
            input,
            keys,
            items: Vec::new(),
            cursor: 0,
            scroll: UniformListScrollHandle::new(),
            at,
            _sub: sub,
        });
        self.refresh_picker(cx);
        cx.notify();
    }

    fn refresh_picker(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.tree.picker.as_ref() else {
            return;
        };
        let text = p.input.read(cx).text();
        let (_, moving) = self.payload_of(&p.keys);
        let w: Vec<String> = text
            .to_lowercase()
            .split_whitespace()
            .filter(|w| *w != "/")
            .map(str::to_string)
            .collect();
        let mut items = Vec::new();
        if w.is_empty() || "顶层".contains(&text.trim().to_lowercase()) {
            items.push(PickItem::Top);
        }
        let mut folders: Vec<&st::Folder> = self
            .tree
            .index
            .folders
            .iter()
            .filter(|f| !moving.iter().any(|m| f.path.starts_with(m)))
            .collect();
        folders.sort_by(|a, b| {
            let (x, y) = (a.path.join("\u{1}"), b.path.join("\u{1}"));
            st::natural_cmp(&x, &y)
        });
        for f in folders {
            let hay = f.path.join(" / ").to_lowercase();
            if w.iter().all(|w| hay.contains(w.as_str())) {
                items.push(PickItem::Folder(f.path.clone()));
            }
        }
        let typed: Vec<String> = text
            .split('/')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let exact = items
            .iter()
            .any(|i| matches!(i, PickItem::Folder(p) if *p == typed));
        if !typed.is_empty()
            && !exact
            && typed
                .iter()
                .all(|n| myxterm_sessions::validate_folder_name(n).is_ok())
            && items.iter().all(|i| !matches!(i, PickItem::Folder(_)))
        {
            items.push(PickItem::Create(typed));
        }
        if let Some(p) = self.tree.picker.as_mut() {
            p.cursor = p.cursor.min(items.len().saturating_sub(1));
            p.items = items;
        }
    }

    fn close_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tree.picker = None;
        window.focus(&self.tree.focus, cx);
        cx.notify();
    }

    fn pick(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.tree.picker.as_ref() else {
            return;
        };
        let Some(item) = p.items.get(i).cloned() else {
            return;
        };
        let keys = p.keys.clone();
        self.close_picker(window, cx);
        match item {
            PickItem::Top => {
                self.move_keys(&keys, &[], cx);
            }
            PickItem::Folder(to) => {
                self.move_keys(&keys, &to, cx);
            }
            PickItem::Create(to) => {
                // Create the missing levels and move, in one undoable write.
                let (ids, folders) = self.payload_of(&keys);
                let index = &self.tree.index;
                let mut ops: Vec<Op> = (1..=to.len())
                    .map(|n| to[..n].to_vec())
                    .filter(|p| index.folder(p).is_none())
                    .map(Op::CreateFolder)
                    .collect();
                ops.extend(folders.iter().map(|f| Op::MoveFolder {
                    path: f.clone(),
                    parent: to.clone(),
                }));
                if !ids.is_empty() {
                    ops.push(Op::Move {
                        ids,
                        folder: to.clone(),
                    });
                }
                let done = format!("Moved to the new folder {}.", place(&to));
                self.tree_apply_or_say(Op::Batch(ops), done, cx);
            }
        }
        cx.notify();
    }

    fn picker_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.tree.picker.as_mut() else {
            return;
        };
        let n = p.items.len();
        match ev.keystroke.key.as_str() {
            "down" => p.cursor = (p.cursor + 1).min(n.saturating_sub(1)),
            "up" => p.cursor = p.cursor.saturating_sub(1),
            "enter" => {
                let i = p.cursor;
                self.pick(i, window, cx);
                cx.stop_propagation();
                return;
            }
            "escape" => {
                self.close_picker(window, cx);
                cx.stop_propagation();
                return;
            }
            _ => return,
        }
        p.scroll.scroll_to_item(p.cursor, ScrollStrategy::Nearest);
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn move_picker_box(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let p = self.tree.picker.as_ref()?;
        let n = p.items.len();
        let what = {
            let (ids, folders) = self.payload_of(&p.keys);
            let mut parts = Vec::new();
            if !folders.is_empty() {
                parts.push(plural(folders.len(), "folder", "folders"));
            }
            if !ids.is_empty() {
                parts.push(plural(ids.len(), "session", "sessions"));
            }
            parts.join(" and ")
        };
        let list_h = (n.clamp(1, 10) as f32) * ROW_H;
        Some(
            gpui::deferred(
                gpui::anchored().position(p.at).snap_to_window().child(
                    div()
                        .id("move-picker")
                        .occlude()
                        .w(px(320.0))
                        .p_1()
                        .bg(c(color::RAISED))
                        .border_1()
                        .border_color(c(color::BORDER))
                        .rounded(px(size::R_LG))
                        .shadow(theme::elevation(2))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .on_key_down(cx.listener(Self::picker_key))
                        .on_mouse_down_out(
                            cx.listener(|ws, _, window, cx| ws.close_picker(window, cx)),
                        )
                        .child(
                            div()
                                .px_2()
                                .pt_1()
                                .text_size(px(size::CAPTION))
                                .text_color(c(color::TEXT_TERTIARY))
                                .child(format!("将 {what} 移动到…")),
                        )
                        .child(
                            div()
                                .h(px(ROW_H))
                                .mx_1()
                                .px_2()
                                .flex()
                                .items_center()
                                .gap_2()
                                .rounded(px(size::R_SM))
                                .bg(c(color::APP))
                                .border_1()
                                .border_color(c(color::ACCENT))
                                .child(icon("search", 14.0, color::TEXT_TERTIARY))
                                .child(div().flex_1().min_w_0().child(p.input.clone())),
                        )
                        .child(
                            div().h(px(list_h)).child(
                                gpui::uniform_list(
                                    "move-picker-rows",
                                    n,
                                    cx.processor(|ws, range: std::ops::Range<usize>, _, cx| {
                                        range.map(|i| ws.picker_row(i, cx)).collect::<Vec<_>>()
                                    }),
                                )
                                .track_scroll(&p.scroll)
                                .size_full(),
                            ),
                        )
                        .child(
                            div()
                                .px_2()
                                .pb_1()
                                .text_size(px(size::CAPTION))
                                .text_color(c(color::TEXT_TERTIARY))
                                .child("↑↓ choose · ↩ move · esc cancel"),
                        ),
                ),
            )
            .with_priority(2),
        )
    }

    fn picker_row(&self, i: usize, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(p) = self.tree.picker.as_ref() else {
            return div().into_any_element();
        };
        let Some(item) = p.items.get(i) else {
            return div().h(px(ROW_H)).into_any_element();
        };
        let on = p.cursor == i;
        let (icon_name, label, count) = match item {
            PickItem::Top => ("home", "顶层".to_string(), None),
            PickItem::Folder(path) => (
                "folder",
                path.join(" / "),
                self.tree.index.folder(path).map(|f| f.total),
            ),
            PickItem::Create(path) => (
                "folder-plus",
                format!("在此创建文件夹“{}”", path.join(" / ")),
                None,
            ),
        };
        div()
            .id(("pick-row", i))
            .h(px(ROW_H))
            .mx_1()
            .px_2()
            .flex()
            .items_center()
            .gap_2()
            .rounded(px(size::R_SM))
            .cursor_pointer()
            .when(on, |d| d.bg(c(color::SELECTED)))
            .when(!on, |d| d.hover(|s| s.bg(c(color::HOVER))))
            .on_click(cx.listener(move |ws, _, window, cx| ws.pick(i, window, cx)))
            .child(icon(icon_name, 14.0, color::TEXT_TERTIARY))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_color(c(color::TEXT))
                    .child(label),
            )
            .when_some(count, |d, n| {
                d.child(
                    div()
                        .text_size(px(size::UI_SECONDARY))
                        .text_color(c(color::TEXT_TERTIARY))
                        .child(n.to_string()),
                )
            })
            .into_any_element()
    }

    /// "Lock arrangement" (R1 §2.3): no drag, cut/paste, rename or delete in the tree.
    pub(super) fn toggle_tree_lock(&mut self, cx: &mut Context<Self>) {
        self.tree.locked = !self.tree.locked;
        self.tree.cut.clear();
        self.save_settings();
        self.info = Some(if self.tree.locked {
            "会话树已锁定，禁止拖动、重命名和删除。".into()
        } else {
            "会话树已解锁。".into()
        });
        cx.notify();
    }
}

/// The drag chip; a multi-selection's label is computed here, once, when the drag starts.
fn chip(v: &DraggedNodes, ws: &gpui::WeakEntity<Workspace>, cx: &mut App) -> Entity<NodesChip> {
    let label = if v.label.is_empty() {
        ws.upgrade()
            .map(|w| w.read(cx).chip_label(&v.origin))
            .unwrap_or_default()
    } else {
        v.label.clone()
    };
    let ws = ws.clone();
    cx.new(|_| NodesChip { label, ws })
}

#[cfg(test)]
mod tests {
    /// RC1 S12.02: F2 on a session goes through the tree's undo history (one `Op::RenameSession`), so ⌘Z right after
    /// it restores the old name instead of "Can't undo: the saved sessions changed since". Fails while the rename
    /// wrote with `Store::update`. The store side: myxterm-sessions `renaming_a_session_is_one_undoable_operation`.
    #[test]
    fn renaming_a_session_in_the_tree_is_undoable() {
        let src = include_str!("sidebar_tree.rs");
        let start = src
            .find("EditTarget::RenameSession(id) => {\n                let Some(old)")
            .expect("the session rename arm");
        let arm = &src[start..start + src[start..].find("\n            }\n").unwrap()];
        assert!(arm.contains("self.tree_apply(Op::RenameSession { id, name }, done, cx)"));
        assert!(
            !arm.contains(".update("),
            "a rename outside the undo history"
        );
    }

    /// BUG-078: a double-click on a session row opens it and stops the event there, so the session list's
    /// `track_focus` (which runs after the row's handler in the same mouse-down) can't take the keyboard back from the
    /// tab that just opened. Single clicks, folder rows and Enter are unchanged.
    #[test]
    fn opening_a_session_row_by_double_click_keeps_focus_on_the_opened_tab() {
        let src = include_str!("sidebar_tree.rs");
        let list = src
            .split("fn tree_list(")
            .nth(1)
            .and_then(|b| b.split("\n    pub(super) fn ").next())
            .expect("fn tree_list");
        assert!(
            list.contains(".track_focus(&self.tree.focus)"),
            "the rule below exists because the list tracks focus"
        );
        // Built from parts so this test's own text never matches.
        let open = &["ws.open_selected(", "ev.modifiers.shift, window, cx);"].concat();
        assert_eq!(
            src.matches(open.as_str()).count(),
            1,
            "one double-click open path in the tree"
        );
        let after = src.split(open.as_str()).nth(1).expect("the open call");
        let block = &after[..after
            .find("\n                    }")
            .expect("end of the if")];
        assert!(
            block.contains("window.prevent_default();"),
            "the list would take focus back from the opened tab"
        );
        // The handler still puts focus on the tree first (single click, or an open that made no tab yet).
        let before = src.split(open.as_str()).next().expect("the handler");
        let handler = &before[before.rfind(".on_mouse_down(").expect("the row's handler")..];
        assert!(handler.contains("window.focus(&ws.tree.focus, cx);"));
        // Enter goes to the same opener; key handling never moves focus back afterwards.
        let key = src
            .split("fn tree_key(")
            .nth(1)
            .and_then(|b| b.split("\n    fn ").next())
            .expect("fn tree_key");
        assert!(key.contains("Some(_) => self.open_selected(m.shift, window, cx),"));
    }
}

/// BUG-078 on GPUI's test platform: the mechanism, with the tree's shape (a focus-tracking list, a row whose
/// double-click opens a tab and focuses its pane). Fails if GPUI stops letting a child keep focus with
/// `prevent_default`, or if a parent stops taking focus on mouse-down (then the rule above is moot).
#[cfg(test)]
mod focus_tests {
    use gpui::{
        Context, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent, Modifiers,
        MouseButton, MouseDownEvent, MouseUpEvent, ParentElement, Render, Styled, TestAppContext,
        VisualTestContext, Window, div, point, px,
    };

    struct Tree {
        list: FocusHandle,
        pane: FocusHandle,
        /// What the fix does: the row's open path stops the list's focus-on-mouse-down.
        guard: bool,
        filter: String,
        shell: String,
    }

    impl Render for Tree {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .flex()
                .child(
                    div()
                        .id("list")
                        .w(px(200.0))
                        .h_full()
                        .track_focus(&self.list)
                        // "A printable key returns to the filter and types there."
                        .on_key_down(cx.listener(|t, ev: &KeyDownEvent, _, _| {
                            t.filter.push_str(&ev.keystroke.key);
                        }))
                        .child(div().id("row").w_full().h(px(24.0)).on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|t, ev: &MouseDownEvent, window, cx| {
                                window.focus(&t.list, cx);
                                if ev.click_count >= 2 {
                                    // open_selected → activate(): the new tab's pane gets the keyboard.
                                    window.focus(&t.pane, cx);
                                    if t.guard {
                                        window.prevent_default();
                                    }
                                }
                            }),
                        )),
                )
                .child(
                    div()
                        .id("pane")
                        .flex_1()
                        .h_full()
                        .track_focus(&self.pane)
                        .on_key_down(cx.listener(|t, ev: &KeyDownEvent, _, _| {
                            t.shell.push_str(&ev.keystroke.key);
                        })),
                )
        }
    }

    fn double_click(cx: &mut VisualTestContext) {
        let at = point(px(20.0), px(10.0));
        for n in 1..=2 {
            cx.simulate_event(MouseDownEvent {
                button: MouseButton::Left,
                position: at,
                modifiers: Modifiers::default(),
                click_count: n,
                first_mouse: false,
            });
            cx.simulate_event(MouseUpEvent {
                button: MouseButton::Left,
                position: at,
                modifiers: Modifiers::default(),
                click_count: n,
            });
        }
        cx.run_until_parked();
    }

    fn typed_after_double_click(cx: &mut TestAppContext, guard: bool) -> (String, String, bool) {
        let (view, cx) = cx.add_window_view(|_, cx| Tree {
            list: cx.focus_handle(),
            pane: cx.focus_handle(),
            guard,
            filter: String::new(),
            shell: String::new(),
        });
        cx.run_until_parked();
        double_click(cx);
        cx.simulate_keystrokes("l s");
        let pane_focused = cx.update(|window, cx| view.read(cx).pane.is_focused(window));
        view.read_with(cx, |t, _| (t.filter.clone(), t.shell.clone(), pane_focused))
    }

    #[gpui::test]
    fn the_list_takes_focus_back_unless_the_open_path_stops_it(cx: &mut TestAppContext) {
        // Before the fix: the keys typed after the double-click went to the tree's filter.
        assert_eq!(
            typed_after_double_click(cx, false),
            ("ls".to_string(), String::new(), false)
        );
    }

    #[gpui::test]
    fn after_a_double_click_open_typing_goes_to_the_opened_pane(cx: &mut TestAppContext) {
        assert_eq!(
            typed_after_double_click(cx, true),
            (String::new(), "ls".to_string(), true)
        );
    }
}
