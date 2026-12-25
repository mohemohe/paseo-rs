//! The commands typed after `:`.
use super::*;

/// Whether `name` is `full`, shortened to no less than its first `least` letters.
fn is(name: &str, least: usize, full: &str) -> bool {
    name.len() >= least && full.starts_with(name)
}

/// What `:s` puts in place of a match.
enum Piece {
    Text(String),
    Group(usize),
}

fn pieces(with: &str) -> Vec<Piece> {
    let mut pieces = Vec::new();
    let mut chars = with.chars().peekable();
    let mut text = String::new();
    while let Some(c) = chars.next() {
        let group = match (c, chars.peek()) {
            ('&', _) => Some(0),
            ('$', Some('&')) => {
                chars.next();
                Some(0)
            }
            ('\\' | '$', Some(digit)) if digit.is_ascii_digit() => {
                let digit = digit.to_digit(10);
                chars.next();
                digit
            }
            ('\\', Some(_)) => {
                match chars.next() {
                    Some('n' | 'r') => text.push('\n'),
                    Some('t') => text.push('\t'),
                    Some(c) => text.push(c),
                    None => {}
                }
                continue;
            }
            _ => None,
        };
        match group {
            Some(group) => {
                pieces.push(Piece::Text(std::mem::take(&mut text)));
                pieces.push(Piece::Group(group as usize));
            }
            None => text.push(c),
        }
    }
    pieces.push(Piece::Text(text));
    pieces
}

/// Splits `/pattern/with/flags` at its first character, where a backslash does not hide it.
fn split(arguments: &str) -> Option<[String; 3]> {
    let mut chars = arguments.chars();
    let separator = chars
        .next()
        .filter(|c| !c.is_alphanumeric() && !c.is_whitespace())?;
    let mut parts = [String::new(), String::new(), String::new()];
    let mut at = 0;
    while let Some(c) = chars.next() {
        if c == separator && at < 2 {
            at += 1;
        } else if c == '\\' && at < 2 {
            match chars.next() {
                Some(next) if next == separator => parts[at].push(next),
                next => {
                    parts[at].push(c);
                    parts[at].extend(next);
                }
            }
        } else {
            parts[at].push(c);
        }
    }
    Some(parts)
}

impl Vim {
    /// The line, from 0, of the address `rest` begins with. `Err` when there is no such place.
    fn address(&self, text: &str, rest: &mut &str) -> Result<Option<usize>, ()> {
        let line_of = |at: usize| text[..at].matches('\n').count();
        let number = |rest: &mut &str| {
            let end = rest.find(|c: char| !c.is_ascii_digit());
            let (digits, after) = rest.split_at(end.unwrap_or(rest.len()));
            *rest = after;
            digits.parse::<usize>().ok().map(|line| line.min(1 << 24))
        };
        *rest = rest.trim_start();
        let typed = *rest;
        let mut chars = typed.chars();
        let mut line = match chars.next() {
            Some('.') => Some(line_of(self.cursor)),
            Some('$') => Some(line_of(text.len())),
            Some('\'') => {
                let at = chars.next().and_then(|name| self.places.place(name));
                Some(line_of(at.ok_or(())?))
            }
            Some('+' | '-') => {
                chars = typed.chars();
                Some(line_of(self.cursor))
            }
            Some(c) if c.is_ascii_digit() => {
                let line = number(rest).ok_or(())?;
                let after = *rest;
                chars = after.chars();
                Some(line.saturating_sub(1))
            }
            _ => return Ok(None),
        };
        *rest = chars.as_str();
        while let Some(sign) = rest.chars().next().filter(|c| matches!(c, '+' | '-')) {
            *rest = &rest[1..];
            let by = number(rest).unwrap_or(1);
            line = line.and_then(|line| match sign {
                '+' => Some(line + by),
                _ => line.checked_sub(by),
            });
        }
        line.map(Some).ok_or(())
    }

    /// Runs the command `line`. Returns whether the text changed.
    pub(super) fn ex(
        &mut self,
        memory: &mut Memory,
        edit: &mut TextEdit,
        line: &str,
        read_only: bool,
        page: usize,
    ) -> bool {
        self.mode = Mode::Normal;
        let mut rest = line.trim_start();
        if rest.is_empty() {
            return false;
        }
        memory.ex = Some(rest.to_owned());
        let unknown = Notice::Unknown(rest.trim_end().to_owned());
        let text = edit.text.clone();
        let last = text.matches('\n').count();
        let mut lines = None;
        if let Some(all) = rest.strip_prefix('%') {
            rest = all;
            lines = Some((0, last));
        } else {
            loop {
                let Ok(address) = self.address(&text, &mut rest) else {
                    self.notice = Some(unknown);
                    return false;
                };
                let Some(address) = address else {
                    break;
                };
                let address = address.min(last);
                lines = Some((lines.map_or(address, |(_, end)| end), address));
                rest = rest.trim_start();
                match rest.strip_prefix(',') {
                    Some(after) => rest = after,
                    None => break,
                }
            }
        }
        rest = rest.trim_start();
        let cursor = text[..self.cursor].matches('\n').count();
        let (from, to) = lines.unwrap_or((cursor, cursor));
        let line = |line: usize| line_by(&text, 0, line as isize);
        let (first, end) = (line(from.min(to)), line(from.max(to)));
        let name = rest.find(|c: char| !c.is_ascii_alphabetic());
        let (name, arguments) = match rest.chars().next() {
            Some('<' | '>') => rest.split_at(1),
            _ => rest.split_at(name.unwrap_or(rest.len())),
        };
        // Spaces may be what `:s` puts in.
        let typed = arguments.trim_start();
        let arguments = arguments.trim();
        let operator = match name {
            ">" => Some(Operator::Indent),
            "<" => Some(Operator::Outdent),
            _ if is(name, 1, "delete") => Some(Operator::Delete),
            _ if is(name, 1, "yank") => Some(Operator::Yank),
            _ => None,
        };
        if let Some(op) = operator {
            let shifts = matches!(op, Operator::Indent | Operator::Outdent);
            let more = arguments.chars().all(|c| name.starts_with(c));
            let mut register = arguments.chars();
            match (register.next(), register.next()) {
                (None, _) => {}
                _ if shifts && more => {}
                (Some(name), None) if !shifts && names_register(name) => {
                    self.register = Some(name);
                }
                _ => {
                    self.notice = Some(unknown);
                    return false;
                }
            }
            if read_only && op != Operator::Yank {
                return false;
            }
            let area = Area {
                range: first..line_end(&text, end),
                lines: true,
                start: self.cursor,
            };
            return self.operate(memory, edit, op, area, 1 + arguments.len());
        }
        match name {
            "" if arguments.is_empty() => {
                self.places.jump_from(&text, self.cursor);
                self.cursor = clamp(&text, first_non_blank(&text, line(to)));
            }
            _ if arguments.is_empty() && (is(name, 1, "write") || is(name, 2, "update")) => {
                self.save = !read_only;
            }
            _ if arguments.is_empty() && is(name, 3, "nohlsearch") => memory.highlight = false,
            _ if arguments.is_empty() && is(name, 1, "undo") => {
                return !read_only && self.history(edit, false, 1);
            }
            _ if arguments.is_empty() && is(name, 3, "redo") => {
                return !read_only && self.history(edit, true, 1);
            }
            _ if arguments.is_empty() && is(name, 1, "join") => {
                if read_only {
                    return false;
                }
                self.mode = Mode::VisualLine;
                (self.anchor, self.cursor) = (first, end);
                return self.execute(memory, edit, None, Command::Join(true), page);
            }
            _ if is(name, 1, "substitute") => {
                let Some([pattern, with, flags]) = split(typed) else {
                    self.notice = Some(unknown);
                    return false;
                };
                let flags = flags.trim();
                if !flags.chars().all(|flag| matches!(flag, 'g' | 'i' | 'I')) {
                    self.notice = Some(unknown);
                    return false;
                }
                let regex = if pattern.is_empty() {
                    let last = memory.search.as_ref().map(|search| search.regex.clone());
                    if flags.contains(['i', 'I']) {
                        last.and_then(|last| compile(last.as_str(), flags.contains('i')))
                    } else {
                        last
                    }
                } else {
                    let small = !pattern.chars().any(char::is_uppercase);
                    let ignore = flags.contains('i') || (small && !flags.contains('I'));
                    compile(&pattern, ignore)
                };
                let Some(regex) = regex.filter(|_| !read_only) else {
                    return false;
                };
                let range = first..line_end(&text, end);
                return self.substitute(edit, memory, regex, range, &with, flags.contains('g'));
            }
            _ => self.notice = Some(unknown),
        }
        false
    }

    fn substitute(
        &mut self,
        edit: &mut TextEdit,
        memory: &mut Memory,
        regex: Regex,
        range: Range<usize>,
        with: &str,
        all: bool,
    ) -> bool {
        let pieces = pieces(with);
        let mut out = String::new();
        // Where the last line that changed starts.
        let mut at = None;
        for (index, line) in edit.text[range.clone()].split('\n').enumerate() {
            if index > 0 {
                out.push('\n');
            }
            let start = out.len();
            let mut done = 0;
            for found in regex
                .captures_iter(line)
                .take(if all { usize::MAX } else { 1 })
            {
                let whole = found.get(0).expect("the whole match");
                out.push_str(&line[done..whole.start()]);
                for piece in &pieces {
                    match piece {
                        Piece::Text(text) => out.push_str(text),
                        Piece::Group(group) => {
                            out.push_str(found.get(*group).map_or("", |group| group.as_str()));
                        }
                    }
                }
                done = whole.end();
                at = Some(start);
            }
            out.push_str(&line[done..]);
        }
        let Some(at) = at else {
            self.notice = Some(Notice::NotFound(regex.as_str().to_owned()));
            return false;
        };
        memory.look_for(regex, false);
        let start = range.start;
        self.places.jump_from(&edit.text, self.cursor);
        let edited = replace(edit, range, &out);
        self.cursor = clamp(&edit.text, first_non_blank(&edit.text, start + at));
        edited
    }
}
