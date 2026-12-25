//! The keys of the insert and replace modes that do not type.
use super::*;

impl Vim {
    /// Handles a key of the insert mode; `None` leaves it to the editor.
    pub(super) fn insert_key(
        &mut self,
        memory: &mut Memory,
        edit: &mut TextEdit,
        key: char,
    ) -> Option<Outcome> {
        let mut outcome = Outcome {
            consumed: true,
            ..Default::default()
        };
        if !self.keys.is_empty() {
            // The register after `Ctrl-r`.
            self.keys.clear();
            if !names_register(key) {
                return Some(outcome);
            }
            let typed = Typed {
                register: Some(key),
                count: None,
                command: Command::Type,
            };
            if is_clipboard(typed.register) && memory.playing.is_empty() {
                self.waiting = Some(typed);
                outcome.ask = Some(Ask::Clipboard);
            } else {
                self.register = typed.register;
                outcome.edited = self.type_register(memory, edit);
                self.register = None;
            }
            return Some(outcome);
        }
        let (start, at) = edit.range();
        let line = line_start(&edit.text, start);
        match key {
            CTRL_R => self.keys.push(key),
            CTRL_O => {
                let last = at == line_end(&edit.text, at) && at > line;
                let over = self.over;
                outcome.edited = self.leave_insert(edit);
                self.cursor = clamp(&edit.text, edit.focus);
                self.once = Some(Once {
                    last,
                    text: edit.text.clone(),
                    at: self.cursor,
                    over,
                });
                self.column = None;
                self.show(edit);
            }
            CTRL_U | CTRL_W => {
                self.follow_caret(edit);
                let from = if key == CTRL_U {
                    line
                } else if start == line {
                    prev(&edit.text, start)
                } else {
                    word(&edit.text, start, WordTo::Back, false).max(line)
                };
                if self.over && start == at {
                    while edit.focus > from {
                        outcome.edited |= self.take_back(edit);
                    }
                } else {
                    outcome.edited = replace(edit, from..at, "");
                }
            }
            CTRL_T | CTRL_D => {
                self.follow_caret(edit);
                self.replaced.clear();
                let more = key == CTRL_T;
                let row = &edit.text[line..line_end(&edit.text, line)];
                let less = row.len() - shift(row, false, 1).len();
                let (range, with, caret) = if more {
                    (line..line, INDENT, at + INDENT.len())
                } else {
                    (line..line + less, "", at.max(line + less) - less)
                };
                if let Some(insert) = &mut self.insert {
                    insert.tail -= range.end.saturating_sub(at);
                    // The indentation is not what is typed.
                    if insert.at >= line {
                        insert.head = if more {
                            INDENT.to_owned() + &insert.head
                        } else {
                            shift(&insert.head, false, 1)
                        };
                        insert.at = line + insert.head.len();
                        insert.indented &= !more;
                    }
                }
                outcome.edited = replace(edit, range, with);
                edit.set_caret(caret);
            }
            INSERT => {
                self.over = !self.over;
                self.start_over(edit, 0);
            }
            BACKSPACE if self.over && start == at => {
                if start > line || !self.replaced.is_empty() {
                    outcome.edited = self.take_back(edit);
                }
            }
            '\n' if self.over => {
                self.replaced.push(String::new());
                return None;
            }
            c if self.over && !c.is_control() && !named(c) => {
                if start == at {
                    // What is typed takes the place of what is selected.
                    let end = next(&edit.text, at).min(line_end(&edit.text, at));
                    self.replaced.push(edit.text[at..end].to_owned());
                    if let Some(insert) = &mut self.insert {
                        insert.tail -= end - at;
                    }
                    edit.set_selection(at, end);
                } else {
                    self.replaced.clear();
                }
                return None;
            }
            _ => return None,
        }
        Some(outcome)
    }

    /// Goes back over the last character, and puts back what it was typed over.
    fn take_back(&mut self, edit: &mut TextEdit) -> bool {
        let at = edit.focus;
        let from = prev(&edit.text, at);
        let Some(old) = self.replaced.pop() else {
            edit.set_caret(from);
            return false;
        };
        if let Some(insert) = &mut self.insert {
            insert.tail += old.len();
        }
        let edited = replace(edit, from..at, &old);
        edit.set_caret(from);
        edited
    }

    /// Types the register that was chosen.
    pub(super) fn type_register(&mut self, memory: &Memory, edit: &mut TextEdit) -> bool {
        let Some(register) = self.chosen(memory).filter(|taken| !taken.text.is_empty()) else {
            return false;
        };
        self.follow_caret(edit);
        self.insert_over(edit, &register.text);
        true
    }

    /// Inserts `text`, which the replace mode types over what is selected or what comes next.
    pub(super) fn insert_over(&mut self, edit: &mut TextEdit, text: &str) {
        let selects = edit.anchor != edit.focus;
        edit.insert(text);
        if selects {
            self.replaced.clear();
        } else {
            self.type_over(edit, text);
        }
    }

    /// Takes out what `text`, which was put before the caret in the replace mode, is typed over.
    pub(super) fn type_over(&mut self, edit: &mut TextEdit, text: &str) {
        if !self.over {
            return;
        }
        let start = edit.focus;
        let line = line_end(&edit.text, start);
        let mut end = start;
        let mut at = 0;
        while at < text.len() {
            let over = if text[at..].starts_with('\n') {
                end
            } else {
                next(&edit.text, end).min(line)
            };
            at = next(text, at);
            self.replaced.push(edit.text[end..over].to_owned());
            end = over;
        }
        if let Some(insert) = &mut self.insert {
            insert.tail -= end - start;
        }
        replace(edit, start..end, "");
    }

    /// Goes back to typing after the command that followed `Ctrl-o`.
    pub(super) fn resume_insert(&mut self, edit: &mut TextEdit) {
        let waits = self.waiting.is_some() || self.confirm.is_some() || !self.keys.is_empty();
        if waits || self.mode.visual() {
            return;
        }
        let Some(once) = self.once.take().filter(|_| self.mode == Mode::Normal) else {
            return;
        };
        let end = line_end(&edit.text, self.cursor);
        let after = (once.last && self.cursor == once.at && edit.text == once.text)
            || self.column == Some(usize::MAX);
        edit.set_caret(if after { end } else { self.cursor });
        self.over = once.over;
        self.repeat = Some(Repeat {
            command: Command::Insert(self.typing()),
            count: None,
            register: None,
            span: None,
            typed: String::new(),
            deleted: 0,
            after: String::new(),
        });
        self.before = None;
        self.insert_mode(edit, 1, false);
        self.over = once.over;
    }
}
