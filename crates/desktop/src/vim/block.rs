//! Visual blocks: the same columns of several lines.
use super::*;
use rune::Caret;

/// Replaces each of `rows` in one undo step.
fn rewrite(edit: &mut TextEdit, rows: &[Range<usize>], with: impl Fn(&str) -> String) -> bool {
    let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
        return false;
    };
    let mut out = String::new();
    let mut done = first.start;
    for row in rows {
        out.push_str(&edit.text[done..row.start]);
        out.push_str(&with(&edit.text[row.clone()]));
        done = row.end;
    }
    replace(edit, first.start..last.end, &out)
}

impl Vim {
    /// What is selected of each line; nothing of one that ends before the block.
    fn rows(&self, text: &str) -> Vec<Range<usize>> {
        let to_ends = self.to_line_ends();
        let Range { start: left, end } = self.columns(text);
        let width = end - left;
        let last = self.anchor.max(self.cursor);
        let mut rows = Vec::new();
        let mut line = Some(line_start(text, self.anchor.min(self.cursor)));
        while let Some(start) = line.filter(|start| *start <= last) {
            let from = at_column(text, start, left);
            let end = line_end(text, start);
            let mut to = from;
            for _ in 0..width {
                if to >= end {
                    break;
                }
                to = next(text, to);
            }
            rows.push(from..if to_ends { end } else { to.min(end) });
            line = next_line(text, start);
        }
        rows
    }

    fn columns(&self, text: &str) -> Range<usize> {
        let (anchor, cursor) = (column_of(text, self.anchor), column_of(text, self.cursor));
        if let Some(width) = self.width {
            return anchor..anchor + width;
        }
        let left = if self.to_line_ends() {
            anchor
        } else {
            anchor.min(cursor)
        };
        left..anchor.max(cursor) + 1
    }

    /// Whether the block goes to the end of each line, as after `$`.
    fn to_line_ends(&self) -> bool {
        self.column == Some(usize::MAX)
    }

    pub(super) fn show_block(&self, edit: &mut TextEdit) {
        let rows = self.rows(&edit.text);
        let line = line_start(&edit.text, self.cursor);
        let forward = column_of(&edit.text, self.cursor) >= column_of(&edit.text, self.anchor);
        let caret = |row: &Range<usize>| {
            if forward {
                Caret::selection(row.start, row.end)
            } else {
                Caret::selection(row.end, row.start)
            }
        };
        let here = rows
            .iter()
            .position(|row| line_start(&edit.text, row.start) == line);
        let Some(here) = here else {
            return;
        };
        let others = rows.iter().enumerate();
        let others = others.filter(|(index, row)| *index != here && !row.is_empty());
        let others: Vec<_> = others.map(|(_, row)| caret(row)).collect();
        edit.set_carets(caret(&rows[here]), others);
    }

    fn block_text(text: &str, rows: &[Range<usize>]) -> Register {
        let rows: Vec<&str> = rows.iter().map(|row| &text[row.clone()]).collect();
        Register {
            text: rows.join("\n"),
            lines: false,
            block: true,
        }
    }

    /// Runs `op` on the block, up to the ends of its lines when `rest`.
    pub(super) fn operate_block(
        &mut self,
        memory: &mut Memory,
        edit: &mut TextEdit,
        op: Operator,
        rest: bool,
    ) -> bool {
        if rest {
            if !self.to_line_ends()
                && column_of(&edit.text, self.cursor) < column_of(&edit.text, self.anchor)
            {
                self.swap_columns(&edit.text);
            }
            self.column = Some(usize::MAX);
        }
        let rows = self.rows(&edit.text);
        self.mode = Mode::Normal;
        let start = rows[0].start;
        if matches!(op, Operator::Delete | Operator::Change | Operator::Yank) {
            self.store(memory, Self::block_text(&edit.text, &rows), op);
        }
        let edited = match op {
            Operator::Yank => false,
            Operator::Delete => rewrite(edit, &rows, |_| String::new()),
            Operator::Change => {
                edit.break_history_group();
                let edited = rewrite(edit, &rows, |_| String::new());
                let mut taken = 0;
                let mut places = Vec::new();
                for row in rows {
                    if !row.is_empty() {
                        places.push((row.start - taken, 0));
                    }
                    taken += row.len();
                }
                self.insert_rows(edit, places, start, 1);
                return edited;
            }
            _ => rewrite(edit, &rows, |text| recase(op, text)),
        };
        self.cursor = clamp(&edit.text, start);
        edited
    }

    /// Types at each of `places`, which may be so many columns past the end of its line.
    fn insert_rows(
        &mut self,
        edit: &mut TextEdit,
        places: Vec<(usize, usize)>,
        otherwise: usize,
        count: usize,
    ) {
        let mut places = places.into_iter();
        let (at, pad) = places.next().unwrap_or((otherwise, 0));
        // Undoing leaves the cursor there.
        if let Some((_, cursor, _)) = &mut self.before {
            *cursor = at;
        }
        let len = edit.text.len();
        let rows = places.map(|(at, pad)| (len - at, pad)).collect();
        edit.set_caret(at);
        if pad > 0 {
            edit.insert(&" ".repeat(pad));
        }
        self.insert_mode(edit, count, false);
        if let Some(insert) = &mut self.insert {
            insert.rows = rows;
        }
    }

    /// `I` and `A`.
    pub(super) fn insert_beside_block(&mut self, edit: &mut TextEdit, after: bool, count: usize) {
        let text = &edit.text;
        let rows = self.rows(text);
        let start = rows[0].start;
        let right = self.columns(text).end;
        let to_ends = self.to_line_ends();
        let places = rows
            .iter()
            .filter(|row| after || !row.is_empty())
            .map(|row| {
                if after {
                    let pad = right.saturating_sub(column_of(text, row.end));
                    (row.end, if to_ends { 0 } else { pad })
                } else {
                    (row.start, 0)
                }
            })
            .collect();
        edit.break_history_group();
        self.insert_rows(edit, places, start, count);
    }

    /// Puts what was typed in the first row into the others.
    pub(super) fn fill_rows(edit: &mut TextEdit, rows: &[(usize, usize)], typed: &str) {
        let len = edit.text.len();
        let place = |(tail, pad): &(usize, usize)| {
            Some((edit.text.floor_char_boundary(len.checked_sub(*tail)?), *pad))
        };
        let places: Vec<_> = rows.iter().filter_map(place).collect();
        let (Some(first), Some(last)) = (places.first(), places.last()) else {
            return;
        };
        let focus = edit.focus;
        let range = first.0..last.0;
        let mut out = String::new();
        let mut done = range.start;
        for (at, pad) in places {
            out.push_str(&edit.text[done..at]);
            out.push_str(&" ".repeat(pad));
            out.push_str(typed);
            done = at;
        }
        replace(edit, range, &out);
        edit.set_caret(focus);
    }

    pub(super) fn replace_block(&mut self, edit: &mut TextEdit, to: char) -> bool {
        let rows = self.rows(&edit.text);
        self.mode = Mode::Normal;
        let edited = rewrite(edit, &rows, |text| map_chars(text, |_| to.to_string()));
        self.cursor = clamp(&edit.text, rows[0].start);
        edited
    }

    /// Takes the block out for something else to be put there.
    pub(super) fn cut_block(&mut self, edit: &mut TextEdit) -> Register {
        let rows = self.rows(&edit.text);
        let cut = Self::block_text(&edit.text, &rows);
        self.mode = Mode::Normal;
        rewrite(edit, &rows, |_| String::new());
        self.cursor = rows[0].start;
        cut
    }

    /// Moves the cursor to the other side of the block, on the same line.
    pub(super) fn swap_columns(&mut self, text: &str) {
        let (anchor, cursor) = (column_of(text, self.anchor), column_of(text, self.cursor));
        self.anchor = at_column(text, line_start(text, self.anchor), cursor);
        self.cursor = at_column(text, line_start(text, self.cursor), anchor);
        self.column = None;
    }

    /// Puts the rows of a block into the lines from `at` on, in the same column.
    pub(super) fn put_block(edit: &mut TextEdit, block: &str, at: usize, times: usize) -> bool {
        let text = &edit.text;
        let column = column_of(text, at);
        let width = |row: &str| column_of(row, row.len());
        let widest = block.split('\n').map(width).max().unwrap_or(0);
        let mut out = String::new();
        let start = line_start(text, at);
        let mut line = Some(start);
        let mut end = start;
        for (index, row) in block.split('\n').enumerate() {
            if index > 0 {
                out.push('\n');
            }
            let range = line.map_or(0..0, |line| line..line_end(text, line));
            let split = at_column(text, range.start, column).min(range.end);
            let short = column - column_of(text, split);
            out.push_str(&text[range.start..split]);
            out.push_str(&" ".repeat(short));
            let filled = format!("{row}{}", " ".repeat(widest - width(row)));
            if split < range.end {
                out.push_str(&filled.repeat(times));
                out.push_str(&text[split..range.end]);
            } else {
                out.push_str(&filled.repeat(times - 1));
                out.push_str(row);
            }
            if let Some(line) = line {
                end = line_end(text, line);
            }
            line = line.and_then(|line| next_line(text, line));
        }
        replace(edit, start..end, &out)
    }
}
