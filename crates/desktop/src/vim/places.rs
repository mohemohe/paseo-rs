//! The places a file remembers: marks, where the cursor jumped from, the last selection and where
//! typing ended. They follow the text as it is edited.
use super::*;
use std::collections::VecDeque;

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
    /// Where the next change starts, if it takes something out.
    pub(super) edited: Option<usize>,
    /// The lines that each running `:g` is still to visit.
    pub(super) lines: Vec<VecDeque<usize>>,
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
        let edited = self.edited.take();
        if self.text == text {
            return None;
        }
        let old = std::mem::replace(&mut self.text, text.to_owned());
        let (mut start, mut tail) = changed(&old, text);
        if start + tail == text.len()
            && let Some(edited) = edited
        {
            // Of lines that are alike, it is known which one was taken out.
            let same = |(a, b): &(u8, u8)| a == b;
            let ends = old.bytes().rev().zip(text.bytes().rev());
            let first = text.len() - ends.take_while(same).count();
            start = text.floor_char_boundary(edited.clamp(first, start));
            tail = text.len() - start;
        }
        self.follow_starts(&old, (start, tail));
        let (old_end, end) = (old.len() - tail, text.len() - tail);
        let breaks = |text: &str| text.matches('\n').count();
        let lines = breaks(&old[start..old_end]) == breaks(&text[start..end]);
        self.each(|at| {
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
        });
        Some(&text[start..end])
    }

    /// Moves the places to where `text` has them after the lines that started at the first of each
    /// of `lines` were put where the second is. The last is the end of what changed.
    pub(super) fn follow_lines(&mut self, text: &str, lines: &[(usize, usize)]) {
        text.clone_into(&mut self.text);
        let moved = |at: &mut usize| {
            let line = lines.partition_point(|(old, _)| old <= at);
            if let Some((old, new)) = line.checked_sub(1).map(|line| lines[line]) {
                // No further than the end of the line, before the next one.
                let end = lines.get(line).map_or(text.len(), |(_, next)| {
                    *next - usize::from(line + 1 < lines.len())
                });
                *at = text.floor_char_boundary((new + *at - old).min(end));
            }
        };
        self.lines.iter_mut().flatten().for_each(moved);
        self.each(moved);
    }

    /// The lines to visit moved with the end of the text, or not at all. Others are gone.
    fn follow_starts(&mut self, old: &str, (start, tail): (usize, usize)) {
        if self.lines.is_empty() {
            return;
        }
        let text = &self.text;
        let end = old.len() - tail;
        let deleted = start + tail == text.len();
        let replaced = !deleted && start + tail != old.len();
        let removes_lines = old[start..end].contains('\n');
        let same = |(a, b): &(u8, u8)| a == b;
        let ends = old.bytes().rev().zip(text.bytes().rev());
        let most = ends.take_while(same).count();
        for lines in &mut self.lines {
            lines.retain_mut(|at| {
                // Something may have been put in front of the line.
                let from_end = if replaced { most } else { tail };
                let left = old.len() - *at;
                let moved = text.len().checked_sub(left).filter(|_| left <= from_end);
                let moved = moved.filter(|at| line_start(text, *at) == *at);
                let stays = *at < start || (*at == start && !(deleted && removes_lines));
                *at = moved.unwrap_or(*at);
                moved.is_some() || stays
            });
        }
    }

    fn each(&mut self, mut moved: impl FnMut(&mut usize)) {
        self.marks.values_mut().for_each(&mut moved);
        self.jumps.iter_mut().for_each(&mut moved);
        self.back.iter_mut().for_each(&mut moved);
        self.inserted.iter_mut().for_each(&mut moved);
        if let Some(visual) = &mut self.visual {
            moved(&mut visual.anchor);
            moved(&mut visual.cursor);
        }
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

    pub(super) fn unmark(&mut self, name: char) {
        self.marks.remove(&name);
    }

    /// The mark after `from`, or the one before; on another line when `lines`.
    pub(super) fn next_mark(
        &self,
        text: &str,
        from: usize,
        forward: bool,
        lines: bool,
    ) -> Option<usize> {
        let place = |at: usize| if lines { line_start(text, at) } else { at };
        let marks = self.marks.iter().filter(|(name, _)| name.is_lowercase());
        let marks = marks.map(|(_, at)| text.floor_char_boundary(*at));
        if forward {
            marks.filter(|at| place(*at) > place(from)).min()
        } else {
            marks.filter(|at| place(*at) < place(from)).max()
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
