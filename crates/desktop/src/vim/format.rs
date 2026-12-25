//! What commands turn text into.
use super::*;

/// How wide a tab is.
const TAB: usize = 4;
/// Where `gq` breaks lines.
const WIDTH: usize = 80;

/// Where to break a line of more than `WIDTH` characters: the space there or beside it.
fn space(line: &[char]) -> Option<Range<usize>> {
    let (before, after) = line.split_at_checked(WIDTH)?;
    let run = |chars: &[char], spaces: bool| {
        chars
            .iter()
            .take_while(|c| c.is_whitespace() == spaces)
            .count()
    };
    let back = |chars: &[char], spaces: bool| {
        let chars = chars.iter().rev();
        chars.take_while(|c| c.is_whitespace() == spaces).count()
    };
    let (left, right) = (back(before, true), run(after, true));
    if left + right > 0 {
        return Some(WIDTH - left..WIDTH + right);
    }
    let word = WIDTH - back(before, false);
    let start = word - back(&before[..word], true);
    // The indentation is no place to break.
    if start < word && start > 5 && before[..start].iter().any(|c| !c.is_whitespace()) {
        return Some(start..word);
    }
    let start = WIDTH + run(after, false);
    let spaces = run(&line[start..], true);
    (spaces > 0).then_some(start..start + spaces)
}

/// Joins and breaks the lines of `text`, leaving the empty ones.
pub(super) fn wrap(text: &str) -> String {
    let mut lines = text
        .split('\n')
        .map(|line| line.chars().collect::<Vec<_>>())
        .collect::<std::collections::VecDeque<_>>();
    let mut out: Vec<String> = Vec::new();
    while let Some(mut line) = lines.pop_front() {
        let filled = |line: &[char]| line.iter().any(|c| !c.is_whitespace());
        if line.len() > WIDTH {
            if let Some(space) =
                space(&line).filter(|space| space.end < line.len() && filled(&line[..space.start]))
            {
                let indent = line.iter().take_while(|c| c.is_whitespace());
                let rest = indent.chain(&line[space.end..]).copied().collect();
                line.truncate(space.start);
                lines.push_front(rest);
            }
        } else if filled(&line)
            && let Some(next) = lines.front().filter(|next| filled(next))
        {
            while line.last().is_some_and(|c| c.is_whitespace()) {
                line.pop();
            }
            let end = line.len();
            let mut merged = line.clone();
            merged.push(' ');
            merged.extend(next.iter().skip_while(|c| c.is_whitespace()));
            if merged.len() <= WIDTH || space(&merged).is_some_and(|space| space.start > end) {
                lines[0] = merged;
                continue;
            }
        }
        out.push(line.into_iter().collect());
    }
    out.join("\n")
}

pub(super) fn rot13(c: char) -> char {
    let turn = |first: u8| char::from((c as u8 - first + 13) % 26 + first);
    match c {
        'a'..='z' => turn(b'a'),
        'A'..='Z' => turn(b'A'),
        c => c,
    }
}

/// The number at or after `at` in `line`, with `by` added.
pub(super) fn add(line: &str, at: usize, by: i64) -> Option<(Range<usize>, String)> {
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(-?)(?:(0x)([\da-f]+)|(0b)([01]+)|(0)([0-7]+)\b|(\d+))")
            .expect("the pattern of a number")
    });
    let found = NUMBER
        .captures_iter(line)
        .find(|found| found.get(0).is_some_and(|whole| at < whole.end()))?;
    let part = |index: usize| found.get(index).map(|part| part.as_str());
    let (prefix, digits, base) = match (part(2), part(4), part(6)) {
        (Some(prefix), ..) => (prefix, part(3)?, 16),
        (_, Some(prefix), _) => (prefix, part(5)?, 2),
        (_, _, Some(prefix)) => (prefix, part(7)?, 8),
        _ => ("", part(8)?, 10),
    };
    let sign = part(1).unwrap_or_default();
    let number = i64::from_str_radix(&format!("{sign}{digits}"), base).ok()?;
    let number = number.checked_add(by)?;
    let size = number.unsigned_abs();
    let digits = match base {
        16 => format!("{size:0width$x}", width = digits.len()),
        2 => format!("{size:0width$b}", width = digits.len()),
        8 => format!("{size:0width$o}", width = digits.len()),
        // Zeros in front of a decimal number stay.
        _ if digits.starts_with('0') => format!("{size:0width$}", width = digits.len()),
        _ => size.to_string(),
    };
    let sign = if number < 0 { "-" } else { "" };
    let range = found.get(0)?.range();
    Some((range, format!("{sign}{prefix}{digits}")))
}

/// `text`, indented as much as `line`.
pub(super) fn indent_like(text: &str, line: &str) -> String {
    let width = |line: &str| {
        let indent = line[..indentation(line)].chars();
        indent
            .map(|c| if c == '\t' { TAB } else { 1 })
            .sum::<usize>()
    };
    let first = width(text.split('\n').next().unwrap_or_default());
    let to = width(line);
    let lines = text.split('\n').map(|line| {
        let rest = &line[indentation(line)..];
        if rest.is_empty() {
            return String::new();
        }
        " ".repeat((to + width(line)).saturating_sub(first)) + rest
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// The lines of `text` in order, as `:sort` with `arguments`; `None` when it does not take them.
pub(super) fn sort(text: &str, arguments: &str) -> Option<String> {
    static ARGUMENTS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(!?)\s*([dinuox]*)\s*(?:/(.+)/)?$").expect("the arguments of a sort")
    });
    let found = ARGUMENTS.captures(arguments)?;
    let reverse = !found[1].is_empty();
    let has = |flag: char| found[2].contains(flag);
    let (small, unique) = (has('i'), has('u'));
    let numbers = [
        (has('d') || has('n'), r"(-?)(\d+)", 10),
        (has('x'), r"(?i)(-?)(?:0x)?([0-9a-f]+)", 16),
        (has('o'), "()([0-7]+)", 8),
    ];
    let mut numbers = numbers.iter().filter(|(chosen, ..)| *chosen);
    let number = numbers.next();
    if numbers.next().is_some() {
        return None;
    }
    let number = number.and_then(|(_, pattern, base)| Some((Regex::new(pattern).ok()?, *base)));
    let pattern = found.get(3).map(|pattern| compile(pattern.as_str(), small));
    let pattern = match pattern {
        Some(pattern) => Some(pattern?),
        None => None,
    };
    let value = |line: &str| {
        let (regex, base) = number.as_ref()?;
        let found = regex.captures(line)?;
        i64::from_str_radix(&format!("{}{}", &found[1], &found[2]), *base).ok()
    };
    let word = |text: &str| {
        if small {
            text.to_lowercase()
        } else {
            text.to_owned()
        }
    };
    // What has no number or no match is not sorted, and goes first.
    let mut rest = Vec::new();
    let mut sorted = Vec::new();
    for line in text.split('\n') {
        let key = match (&pattern, &number) {
            (Some(pattern), _) => pattern.find(line).map(|found| (0, word(found.as_str()))),
            (None, Some(_)) => value(line).map(|value| (value, String::new())),
            (None, None) => Some((0, word(line))),
        };
        match key {
            Some(key) => sorted.push((key, line)),
            None => rest.push(line),
        }
    }
    sorted.sort_by(|a, b| {
        if reverse {
            b.0.cmp(&a.0)
        } else {
            a.0.cmp(&b.0)
        }
    });
    let sorted = sorted.into_iter().map(|(_, line)| line);
    let mut lines: Vec<&str> = if reverse {
        sorted.chain(rest).collect()
    } else {
        rest.into_iter().chain(sorted).collect()
    };
    if unique {
        lines.dedup();
    }
    Some(lines.join("\n"))
}
