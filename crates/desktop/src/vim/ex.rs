//! The commands typed after `:`.
use super::*;
use rune::Mods;
use std::collections::VecDeque;

/// The `:s` that asks about each match.
pub(super) struct Confirm {
    /// Each match that is left, and what to put in its place.
    found: VecDeque<(Range<usize>, String)>,
    /// The text they are in.
    text: String,
    /// The editor before the first.
    start: TextEdit,
    /// The line that changed last.
    line: Option<usize>,
}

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

/// Splits `/pattern/with/flags` at its first character, where a backslash does not hide it. The
/// last part is all the rest.
fn split<const N: usize>(arguments: &str) -> Option<[String; N]> {
    let mut chars = arguments.chars();
    let separator = chars
        .next()
        .filter(|c| !c.is_alphanumeric() && !c.is_whitespace())?;
    let mut parts = std::array::from_fn(|_| String::new());
    let mut at = 0;
    while let Some(c) = chars.next() {
        if c == separator && at < N - 1 {
            at += 1;
        } else if c == '\\' && at < N - 1 {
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

/// `text` from where `found` starts to where it ends, with each match replaced.
fn replaced<'a>(
    text: &str,
    found: impl IntoIterator<Item = &'a (Range<usize>, String)>,
) -> Option<(Range<usize>, String)> {
    let mut out = String::new();
    let mut all: Option<Range<usize>> = None;
    for (range, with) in found {
        let done = all.as_ref().map_or(range.start, |all| all.end);
        out.push_str(&text[done..range.start]);
        out.push_str(with);
        all = Some(all.map_or(range.start, |all| all.start)..range.end);
    }
    all.map(|all| (all, out))
}

/// Where each line of `range` starts and where it goes as `found` is replaced, and then where the
/// range ends. With them where the line of the last match goes.
fn moved_lines<'a>(
    text: &str,
    range: Range<usize>,
    found: impl IntoIterator<Item = &'a (Range<usize>, String)>,
) -> (Vec<(usize, usize)>, usize) {
    let breaks = text[range.clone()].match_indices('\n');
    let starts = breaks.map(|(at, _)| range.start + at + 1);
    let mut found = found.into_iter().peekable();
    let mut lines = vec![(range.start, range.start)];
    let mut moved: usize = 0;
    let mut last = range.start;
    for start in starts.chain([range.end + 1]) {
        while let Some((range, with)) = found.next_if(|(range, _)| range.end < start) {
            // Wrapping, as a line may be shorter than what was taken out before it.
            moved = moved.wrapping_add(with.len()).wrapping_sub(range.len());
            last = lines.last().map_or(0, |(_, new)| *new);
        }
        lines.push((start, start.wrapping_add(moved)));
    }
    if let Some(end) = lines.last_mut() {
        *end = (range.end, end.1 - 1);
    }
    (lines, last)
}

/// The keys written as `:normal` takes them, where `<Esc>` and `<C-a>` are one each.
fn steps(keys: &str) -> Vec<Step> {
    static NAME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^<(c-)?(\w+|.)>").expect("the name of a key"));
    let named = |name: &str, ctrl: bool| {
        Some(match name.to_ascii_lowercase().as_str() {
            letter if ctrl && letter.chars().count() == 1 => Key::Text(letter.to_owned()),
            _ if ctrl => return None,
            "esc" => Key::Escape,
            "cr" | "enter" | "return" => Key::Enter,
            "bs" => Key::Backspace,
            "del" => Key::Delete,
            "ins" => Key::Insert,
            "tab" => Key::Tab,
            "space" => Key::Text(" ".to_owned()),
            "lt" => Key::Text("<".to_owned()),
            "left" => Key::Left,
            "right" => Key::Right,
            "up" => Key::Up,
            "down" => Key::Down,
            "home" => Key::Home,
            "end" => Key::End,
            "pageup" => Key::PageUp,
            "pagedown" => Key::PageDown,
            _ => return None,
        })
    };
    let mut steps = Vec::new();
    let mut rest = keys;
    while let Some(c) = rest.chars().next() {
        let name = NAME.captures(rest);
        let key = name.and_then(|name| {
            let ctrl = name.get(1).is_some();
            Some((named(&name[2], ctrl)?, ctrl, name[0].len()))
        });
        let (key, ctrl, len) = key.unwrap_or((Key::Text(c.to_string()), false, c.len_utf8()));
        let mods = Mods {
            ctrl,
            cmd: ctrl && !cfg!(target_os = "macos"),
            ..Default::default()
        };
        steps.push(Step::Key(KeyEvent { key, mods }));
        rest = &rest[len..];
    }
    steps
}

/// Makes one undo step of what was done since `start`.
fn as_one(edit: &mut TextEdit, start: TextEdit) {
    let (before, after) = (start.history_len().0, edit.history_len().0);
    // One step is what it is, and fewer are an undo.
    if after == before + 1 || after < before {
        return;
    }
    let done = std::mem::replace(edit, start);
    if edit.text != done.text {
        let (from, tail) = changed(&edit.text, &done.text);
        let end = edit.text.len() - tail;
        edit.break_history_group();
        replace(edit, from..end, &done.text[from..done.text.len() - tail]);
        edit.break_history_group();
    }
    edit.set_selection(done.anchor, done.focus);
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
        if !line.trim().is_empty() {
            memory.ex = Some(line.trim_start().to_owned());
        }
        self.ex_line(memory, edit, line, read_only, page)
    }

    fn ex_line(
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
        // What these work on when no line is given.
        let all = if lines.is_some() {
            first..line_end(&text, end)
        } else {
            0..text.len()
        };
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
            _ if is(name, 1, "global") || is(name, 1, "vglobal") => {
                let but = typed.strip_prefix('!').filter(|_| name.starts_with('g'));
                let Some([pattern, line]) = split(but.unwrap_or(typed)) else {
                    self.notice = Some(unknown);
                    return false;
                };
                let regex = if pattern.is_empty() {
                    memory.search.as_ref().map(|search| search.regex.clone())
                } else {
                    smart(&pattern)
                };
                let Some(regex) = regex else {
                    return false;
                };
                let without = but.is_some() || name.starts_with('v');
                let mut at = all.start;
                let mut found = VecDeque::new();
                for line in text[all].split('\n') {
                    if regex.is_match(line) != without {
                        found.push_back(at);
                    }
                    at += line.len() + 1;
                }
                if found.is_empty() {
                    self.notice = Some(Notice::NotFound(regex.as_str().to_owned()));
                    return false;
                }
                memory.look_for(regex, false);
                self.places.jump_from(&text, self.cursor);
                return self.on_lines(memory, edit, found, &line, read_only, page);
            }
            _ if is(name, 4, "normal") && !arguments.is_empty() => {
                let keys = typed.strip_prefix('!').unwrap_or(typed).trim_start();
                if lines.is_none() {
                    return self.type_keys(memory, edit, keys, read_only, page);
                }
                let breaks = text[all.clone()].match_indices('\n');
                let starts = breaks.map(|(at, _)| all.start + at + 1);
                let starts = std::iter::once(all.start).chain(starts).collect();
                let line = format!("normal {keys}");
                return self.on_lines(memory, edit, starts, &line, read_only, page);
            }
            _ if is(name, 3, "sort") => {
                let Some(sorted) = format::sort(&text[all.clone()], arguments) else {
                    self.notice = Some(unknown);
                    return false;
                };
                if read_only {
                    return false;
                }
                self.places.jump_from(&text, self.cursor);
                let start = all.start;
                let edited = replace(edit, all, &sorted);
                self.cursor = clamp(&edit.text, first_non_blank(&edit.text, start));
                return edited;
            }
            _ if is(name, 4, "delmarks") && !arguments.is_empty() => {
                let names = match arguments {
                    "!" => "a-z",
                    names => names,
                };
                let mut chars = names.chars().filter(|c| !c.is_whitespace()).peekable();
                while let Some(first) = chars.next() {
                    let mut last = first;
                    if chars.next_if_eq(&'-').is_some() {
                        last = chars.next().unwrap_or(first);
                    }
                    (first..=last).for_each(|name| self.places.unmark(name));
                }
            }
            _ if matches!(arguments, "" | "!") && is(name, 5, "startinsert") => {
                if read_only {
                    return false;
                }
                let at = if arguments.is_empty() {
                    InsertAt::Cursor
                } else {
                    InsertAt::LineEnd
                };
                return self.run(memory, edit, None, Command::Insert(at), page);
            }
            _ if is(name, 1, "substitute") => {
                let Some([pattern, with, flags]) = split(typed) else {
                    self.notice = Some(unknown);
                    return false;
                };
                let flags = flags.trim();
                let count = flags.find(|c: char| c.is_ascii_digit() || c.is_whitespace());
                let (flags, count) = flags.split_at(count.unwrap_or(flags.len()));
                let count = Some(count.trim()).filter(|count| !count.is_empty());
                let count = count.map(str::parse::<usize>);
                let known = |flag| matches!(flag, 'g' | 'i' | 'I' | 'c');
                if !flags.chars().all(known) || matches!(count, Some(Err(_) | Ok(0))) {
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
                let mut range = first..line_end(&text, end);
                if let Some(Ok(count)) = count {
                    // So many lines from the last one.
                    let more = isize::try_from(count - 1).unwrap_or(isize::MAX);
                    range = end..line_end(&text, line_by(&text, end, more));
                }
                return self.substitute(edit, memory, regex, range, &with, flags);
            }
            _ => self.notice = Some(unknown),
        }
        false
    }

    /// Runs `line` at each of the lines that start at `starts`, as one undo step.
    fn on_lines(
        &mut self,
        memory: &mut Memory,
        edit: &mut TextEdit,
        starts: VecDeque<usize>,
        line: &str,
        read_only: bool,
        page: usize,
    ) -> bool {
        let start = edit.clone();
        let mut edited = false;
        self.places.lines.push(starts);
        while let Some(at) = self.places.lines.last_mut().and_then(VecDeque::pop_front) {
            // What the lines before did may have joined this one to another.
            if at > 0 && edit.text.as_bytes().get(at - 1) != Some(&b'\n') {
                continue;
            }
            self.cursor = at;
            edit.set_caret(at);
            edited |= self.ex_line(memory, edit, line, read_only, page);
            self.places.follow(&edit.text);
        }
        self.places.lines.pop();
        as_one(edit, start);
        edited
    }

    /// Types `keys` as commands, as one undo step.
    fn type_keys(
        &mut self,
        memory: &mut Memory,
        edit: &mut TextEdit,
        keys: &str,
        read_only: bool,
        page: usize,
    ) -> bool {
        let start = edit.clone();
        edit.set_caret(self.cursor);
        let once = self.once.take();
        // Nothing waits for an answer, as in a macro.
        memory.playing.push('\0');
        edit.set_return_inserts_newline(true);
        let mut edited = false;
        for step in steps(keys) {
            let before = edit.history_len();
            edited |= self.step(memory, edit, &step, read_only, page);
            edited |= edit.history_len() != before;
            self.places.follow(&edit.text);
        }
        // What was not finished is given up.
        self.keys.clear();
        self.prompt = None;
        if self.mode == Mode::Insert {
            edited |= self.leave_insert(edit);
        }
        self.once = once;
        self.mode = Mode::Normal;
        self.cursor = clamp(&edit.text, self.cursor);
        memory.playing.pop();
        edit.set_return_inserts_newline(start.return_inserts_newline());
        as_one(edit, start);
        edited
    }

    fn substitute(
        &mut self,
        edit: &mut TextEdit,
        memory: &mut Memory,
        regex: Regex,
        range: Range<usize>,
        with: &str,
        flags: &str,
    ) -> bool {
        let pieces = pieces(with);
        let most = if flags.contains('g') { usize::MAX } else { 1 };
        let mut matches = VecDeque::new();
        let mut at = range.start;
        for line in edit.text[range.clone()].split('\n') {
            for found in regex.captures_iter(line).take(most) {
                let whole = found.get(0).expect("the whole match");
                let mut with = String::new();
                for piece in &pieces {
                    match piece {
                        Piece::Text(text) => with.push_str(text),
                        Piece::Group(group) => {
                            with.push_str(found.get(*group).map_or("", |group| group.as_str()));
                        }
                    }
                }
                matches.push_back((at + whole.start()..at + whole.end(), with));
            }
            at += line.len() + 1;
        }
        let Some((all, out)) = replaced(&edit.text, &matches) else {
            if self.confirm.is_some() {
                self.ask_to_replace(edit);
            } else {
                self.notice = Some(Notice::NotFound(regex.as_str().to_owned()));
            }
            return false;
        };
        memory.look_for(regex, false);
        if flags.contains('c') {
            let confirm = self.confirm.get_or_insert_with(|| Confirm {
                found: VecDeque::new(),
                text: edit.text.clone(),
                start: edit.clone(),
                line: None,
            });
            // With a count, the lines that match may reach over each other.
            let asked = confirm.found.back().map(|(range, _)| range.clone());
            matches.retain(|(range, _)| {
                asked
                    .as_ref()
                    .is_none_or(|asked| range.start > asked.start && range.start >= asked.end)
            });
            confirm.found.append(&mut matches);
            self.places.jump_from(&edit.text, self.cursor);
            self.ask_to_replace(edit);
            return false;
        }
        let (lines, last) = moved_lines(&edit.text, range, &matches);
        self.places.jump_from(&edit.text, self.cursor);
        let edited = replace(edit, all, &out);
        self.places.follow_lines(&edit.text, &lines);
        self.cursor = clamp(&edit.text, first_non_blank(&edit.text, last));
        edited
    }

    /// Asks about the next match, or ends the `:s` that has none left.
    fn ask_to_replace(&mut self, edit: &mut TextEdit) {
        let Some(confirm) = &self.confirm else {
            return;
        };
        if let Some((range, with)) = confirm.found.front() {
            self.cursor = clamp(&edit.text, range.start);
            self.notice = Some(Notice::Replace(with.replace('\n', "\\n")));
        } else if let Some(confirm) = self.confirm.take()
            && let Some(line) = confirm.line
        {
            as_one(edit, confirm.start);
            self.cursor = clamp(&edit.text, first_non_blank(&edit.text, line));
        }
    }

    /// Whether `:s` waits for an answer about the text there still is.
    pub(super) fn confirms(&mut self, edit: &TextEdit, read_only: bool) -> bool {
        let same = |confirm: &Confirm| !read_only && confirm.text == edit.text;
        self.confirm = self.confirm.take().filter(same);
        self.confirm.is_some()
    }

    /// Answers `:s` with `key`. Returns whether the text changed.
    pub(super) fn confirm_key(&mut self, edit: &mut TextEdit, key: char) -> bool {
        let Some(confirm) = &mut self.confirm else {
            return false;
        };
        let found = &mut confirm.found;
        let taken: Vec<_> = match key {
            'y' | 'l' => found.drain(..1).collect(),
            'a' => found.drain(..).collect(),
            _ => Vec::new(),
        };
        match key {
            'n' => {
                found.pop_front();
            }
            'l' | 'q' | ESCAPE => found.clear(),
            _ => {}
        }
        let mut edited = false;
        if let Some((range, out)) = replaced(&edit.text, &taken) {
            let last = taken.last().map_or(0, |(_, with)| with.len());
            let last = range.start + out.len() - last;
            for (left, _) in found {
                *left = left.start + out.len() - range.len()..left.end + out.len() - range.len();
            }
            let end = line_end(&edit.text, range.end);
            let lines = line_start(&edit.text, range.start)..end;
            let (lines, _) = moved_lines(&edit.text, lines, &taken);
            edit.break_history_group();
            edited = replace(edit, range, &out);
            self.places.follow_lines(&edit.text, &lines);
            confirm.line = Some(line_start(&edit.text, last));
            confirm.text.clone_from(&edit.text);
        }
        self.ask_to_replace(edit);
        edited
    }
}
