//! Find and replace in the source of a file tab (upstream `file-panels/source/find`).

use crate::state::{ActiveTab, State, WorkspaceTab, file_tab::Model};
use crate::view::pane_find;
use regex::RegexBuilder;
use rune::{Key, KeyEvent, TextEdit, Tx};
use std::{cell::RefCell, ops::Range};

/// The key of the widget.
pub(crate) const KEY: &str = "file-find";
const INPUT: &str = "file-find-input";
/// How far the widget is from the edges of the source.
pub(crate) const INSET: f32 = 8.;
/// How many matches are counted.
const MOST: usize = 10_000;
/// A longer selection is not what to look for.
const LONGEST_SELECTION: usize = 100;

/// A workspace and the path of a file open in it.
type FileKey = (String, String);

#[derive(Default)]
struct Found {
    query: String,
    text: String,
    matches: Vec<Range<usize>>,
    /// There are more than `MOST`.
    limited: bool,
}

#[derive(Default)]
pub(crate) struct FileFind {
    /// The file that is searched while the widget is open.
    file: Option<FileKey>,
    pub(crate) input: TextEdit,
    pub(crate) replacement: TextEdit,
    pub(crate) replaces: bool,
    /// The widget is at the bottom, as it would cover the match at the top.
    pub(crate) bottom: bool,
    found: RefCell<Found>,
}

impl FileFind {
    pub(crate) fn open_for(&self, file: &FileKey) -> bool {
        self.file.as_ref() == Some(file)
    }

    /// The matches in `text`.
    pub(crate) fn matches(&self, text: &str) -> Vec<Range<usize>> {
        self.found(text);
        self.found.borrow().matches.clone()
    }

    fn found(&self, text: &str) {
        let query = &self.input.text;
        let mut found = self.found.borrow_mut();
        if found.query == *query && found.text == text {
            return;
        }
        let mut matches = search(query, text, MOST + 1);
        let limited = matches.len() > MOST;
        matches.truncate(MOST);
        *found = Found {
            query: query.clone(),
            text: text.to_owned(),
            matches,
            limited,
        };
    }

    /// Which match is selected, and how many there are.
    pub(crate) fn status(&self, edit: &TextEdit, lang: crate::i18n::Lang) -> String {
        use crate::i18n::{tr, trf};

        self.found(&edit.text);
        let found = self.found.borrow();
        if self.input.text.is_empty() {
            return String::new();
        }
        if found.matches.is_empty() {
            return tr(lang, "一致なし").into();
        }
        let more = if found.limited { "+" } else { "" };
        let total = format!("{}{more}", found.matches.len());
        let selected = (edit.range().0)..(edit.range().1);
        match found.matches.iter().position(|range| *range == selected) {
            Some(index) => format!("{} / {total}", index + 1),
            None => trf(lang, "{0} 件の一致", &[&total]),
        }
    }

    /// How much of the source the widget covers.
    pub(crate) fn clearance(&self) -> f32 {
        INSET + pane_find::height(self.replaces)
    }
}

/// The first `most` places of `query` in `text`, in either case.
fn search(query: &str, text: &str, most: usize) -> Vec<Range<usize>> {
    let regex = RegexBuilder::new(&regex::escape(query))
        .case_insensitive(true)
        .build();
    let regex = regex.iter().filter(|_| !query.is_empty());
    let matches = regex.flat_map(|regex| regex.find_iter(text));
    matches.map(|found| found.range()).take(most).collect()
}

/// The match that starts at `at` or after it, or else the first.
fn next_match(matches: &[Range<usize>], at: usize) -> Option<Range<usize>> {
    let index = matches.partition_point(|range| range.start < at);
    matches.get(index).or(matches.first()).cloned()
}

/// The match that ends at `at` or before it, or else the last.
fn previous_match(matches: &[Range<usize>], at: usize) -> Option<Range<usize>> {
    let index = matches.partition_point(|range| range.end <= at);
    let before = index.checked_sub(1).map(|index| &matches[index]);
    before.or(matches.last()).cloned()
}

impl State {
    /// The file of the active tab, when its source shows.
    fn shown_source(&self) -> Option<FileKey> {
        let ActiveTab::Other(WorkspaceTab::File { path }) = &self.active_tab else {
            return None;
        };
        let file = self.file_tab(path)?;
        let renders = self.file_preview(path).is_some_and(|(_, shown)| shown);
        let source = file.loaded() && file.image.is_none() && !renders;
        let source = source && self.plugin_file_view(path).is_none();
        source.then(|| (self.selected_workspace.clone(), path.clone()))
    }

    pub(crate) fn can_find_in_file(&self) -> bool {
        self.shown_source().is_some()
    }

    fn found_file(&mut self) -> Option<(&mut Model, &mut FileFind)> {
        let file = self.files.get_mut(self.file_find.file.as_ref()?)?;
        Some((file, &mut self.file_find))
    }

    pub(crate) fn open_file_find(&mut self, tx: &mut Tx) -> bool {
        let Some(key) = self.shown_source() else {
            return false;
        };
        if !tx.focus_within(KEY) {
            let edit = &self.files[&key].edit;
            let selected = &edit.text[edit.range().0..edit.range().1];
            let seeds = !selected.is_empty()
                && !selected.contains(['\r', '\n'])
                && selected.chars().count() <= LONGEST_SELECTION;
            if seeds {
                self.file_find.input = TextEdit::new(selected.to_owned());
            }
        }
        if !self.file_find.open_for(&key) {
            self.file_find.replaces = false;
            self.file_find.bottom = false;
            self.file_find.file = Some(key);
        }
        let len = self.file_find.input.text.len();
        self.file_find.input.set_selection(0, len);
        tx.focus(INPUT, false);
        self.uncover_selection(tx);
        true
    }

    /// Keeps what is selected in the source clear of the widget.
    fn uncover_selection(&mut self, tx: &mut Tx) {
        let Some((file, _)) = self.found_file() else {
            return;
        };
        let (start, end) = file.edit.range();
        if start < end {
            file.reveal(start);
            tx.request_poll();
        }
    }

    pub(crate) fn close_file_find(&mut self, tx: &mut Tx) {
        self.file_find.file = None;
        self.file_find.replaces = false;
        self.file_find.bottom = false;
        tx.focus(self.file_editor_key(), false);
    }

    pub(crate) fn toggle_file_replace(&mut self, tx: &mut Tx) {
        self.file_find.replaces = !self.file_find.replaces;
        self.uncover_selection(tx);
    }

    /// Goes on to a match of the new query from where the selection starts.
    pub(crate) fn file_find_changed(&mut self, tx: &mut Tx) {
        self.select_match(tx, |matches, selected| next_match(matches, selected.start));
    }

    pub(crate) fn step_file_find(&mut self, previous: bool, tx: &mut Tx) {
        self.select_match(tx, |matches, selected| {
            if previous {
                previous_match(matches, selected.start)
            } else {
                next_match(matches, selected.end)
            }
        });
    }

    fn select_match(
        &mut self,
        tx: &mut Tx,
        choose: impl FnOnce(&[Range<usize>], Range<usize>) -> Option<Range<usize>>,
    ) {
        let Some((file, find)) = self.found_file() else {
            return;
        };
        let matches = find.matches(&file.edit.text);
        let (start, end) = file.edit.range();
        if let Some(found) = choose(&matches, start..end) {
            file.edit.set_selection(found.start, found.end);
            file.reveal(found.start);
            tx.request_poll();
        }
    }

    /// Replaces the match that is selected and goes on to the next one, or replaces them all.
    pub(crate) fn replace_in_file(&mut self, all: bool, tx: &mut Tx) {
        let Some((file, find)) = self.found_file() else {
            return;
        };
        if file.locked() {
            return;
        }
        let with = find.replacement.text.clone();
        let mut matches = search(&find.input.text, &file.edit.text, usize::MAX);
        if !all {
            let (start, end) = file.edit.range();
            matches.retain(|range| *range == (start..end));
        }
        if let (Some(first), Some(last)) = (matches.first().cloned(), matches.last().cloned()) {
            let text = &file.edit.text;
            let caret = file.edit.range().0;
            let mut out = String::new();
            let mut done = first.start;
            let mut moved = None;
            for range in &matches {
                if caret < range.end {
                    let at = first.start + out.len();
                    moved.get_or_insert(at + caret.clamp(done, range.start) - done);
                }
                out.push_str(&text[done..range.start]);
                out.push_str(&with);
                done = range.end;
            }
            let end = first.start + out.len();
            let caret = if caret < first.start {
                caret
            } else {
                moved.unwrap_or(end + caret.max(last.end) - last.end)
            };
            file.edit.break_history_group();
            file.edit.set_selection(first.start, last.end);
            file.edit.insert(&out);
            file.edit.break_history_group();
            file.edit.set_caret(if all { caret } else { end });
            file.edited = true;
            self.publish_unsaved();
        }
        if !all {
            self.file_find_changed(tx);
        }
    }

    /// Takes a key of the source or of the widget. Returns whether it did.
    pub(crate) fn file_find_key(&mut self, event: &KeyEvent, tx: &mut Tx) -> bool {
        let Some(key) = self.shown_source() else {
            return false;
        };
        let open = self.file_find.open_for(&key);
        let widget = open && tx.focus_within(KEY);
        if !widget && !tx.focus_within(&self.file_editor_key()) {
            return false;
        }
        let composing = self.file_find.input.is_composing()
            || self.file_find.replacement.is_composing()
            || self.files[&key].edit.is_composing();
        if composing {
            return false;
        }
        let plain = !event.mods.cmd && !event.mods.ctrl && !event.mods.alt && !event.mods.logo;
        let again = event.is_command('g') && !event.mods.alt;
        if again || (event.key == Key::Function(3) && plain) {
            if open {
                self.step_file_find(event.mods.shift, tx);
                return true;
            }
            return self.open_file_find(tx);
        }
        let types = tx.focus_within(INPUT) || tx.focus_within("file-find-replacement");
        match event.key {
            Key::Enter if widget && types && plain => self.step_file_find(event.mods.shift, tx),
            // Vim has its own use for it.
            Key::Escape if widget || (open && !self.settings.vim_keybindings) => {
                self.close_file_find(tx);
            }
            _ => return false,
        }
        true
    }
}
