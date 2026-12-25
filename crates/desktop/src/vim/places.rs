//! The places a file remembers: marks, where the cursor jumped from, the last selection and where
//! typing ended. They follow the text as it is edited.
use super::*;

#[derive(Default)]
pub(super) struct Places {
    /// The text the places are in.
    text: String,
    marks: HashMap<char, usize>,
    jumps: Vec<usize>,
    /// Where `Ctrl-o` and `Ctrl-i` are in `jumps`; past its end unless they went back.
    at: usize,
    /// Where the last jump came from.
    back: Option<usize>,
    /// The last visual selection.
    pub(super) visual: Option<Visual>,
    pub(super) inserted: Option<usize>,
}

#[derive(Clone, Copy)]
pub(super) struct Visual {
    pub(super) mode: Mode,
    pub(super) anchor: usize,
    pub(super) cursor: usize,
    pub(super) column: Option<usize>,
}

/// Where `after` starts to differ from `before`, and how much the ends of both share after that.
pub(super) fn changed(before: &str, after: &str) -> (usize, usize) {
    let same = |(a, b): &(u8, u8)| a == b;
    let start = before.bytes().zip(after.bytes()).take_while(same).count();
    let start = before.floor_char_boundary(start);
    let ends = before[start..].bytes().rev();
    let mut tail = ends
        .zip(after[start..].bytes().rev())
        .take_while(same)
        .count();
    while !before.is_char_boundary(before.len() - tail) {
        tail -= 1;
    }
    (start, tail)
}

impl Places {
    /// Moves the places to where `text` has them. Returns what was put into it, if it changed.
    pub(super) fn follow<'a>(&mut self, text: &'a str) -> Option<&'a str> {
        if self.text == text {
            return None;
        }
        let old = std::mem::replace(&mut self.text, text.to_owned());
        let (start, tail) = changed(&old, text);
        let (old_end, end) = (old.len() - tail, text.len() - tail);
        let breaks = |text: &str| text.matches('\n').count();
        let lines = breaks(&old[start..old_end]) == breaks(&text[start..end]);
        let moved = |at: &mut usize| {
            *at = if *at >= old_end {
                *at + end - old_end
            } else if *at <= start {
                *at
            } else if lines {
                let line = line_by(text, start, breaks(&old[start..*at]) as isize);
                at_column(text, line, column_of(&old, *at))
            } else {
                start
            };
        };
        self.marks.values_mut().for_each(moved);
        self.jumps.iter_mut().for_each(moved);
        self.back.iter_mut().for_each(moved);
        self.inserted.iter_mut().for_each(moved);
        if let Some(visual) = &mut self.visual {
            moved(&mut visual.anchor);
            moved(&mut visual.cursor);
        }
        Some(&text[start..end])
    }

    /// What was typed right before `caret` to make `text`, if nothing else changed.
    pub(super) fn typed<'a>(&self, text: &'a str, caret: usize) -> Option<&'a str> {
        let from = caret.checked_sub(text.len().checked_sub(self.text.len())?)?;
        let same = text.get(..from)? == self.text.get(..from)?
            && text.get(caret..)? == self.text.get(from..)?;
        same.then(|| &text[from..caret])
    }

    pub(super) fn mark(&mut self, name: char, at: usize) {
        if matches!(name, '\'' | '`') {
            self.back = Some(at);
        } else {
            self.marks.insert(name, at);
        }
    }

    pub(super) fn place(&self, name: char) -> Option<usize> {
        let visual = self.visual.map(|visual| (visual.anchor, visual.cursor));
        match name {
            '\'' | '`' => Some(self.back.unwrap_or(0)),
            '<' => visual.map(|(a, b)| a.min(b)),
            '>' => visual.map(|(a, b)| a.max(b)),
            '^' => self.inserted,
            _ => self.marks.get(&name).copied(),
        }
    }

    /// Notes that the cursor jumps from `at`. The list has one place of each line.
    pub(super) fn jump_from(&mut self, text: &str, at: usize) {
        let line = |at| line_start(text, text.floor_char_boundary(at));
        self.jumps.retain(|jump| line(*jump) != line(at));
        self.jumps.push(at);
        self.at = self.jumps.len();
        self.back = Some(at);
    }

    /// The place `by` jumps after the one `Ctrl-o` and `Ctrl-i` are at, or before.
    pub(super) fn jump(&mut self, text: &str, from: usize, by: isize) -> Option<usize> {
        if self.at >= self.jumps.len() {
            if by > 0 || self.jumps.is_empty() {
                return None;
            }
            self.jump_from(text, from);
            self.at -= 1;
        }
        let to = self.at.checked_add_signed(by)?;
        let at = *self.jumps.get(to)?;
        self.at = to;
        Some(at)
    }
}
