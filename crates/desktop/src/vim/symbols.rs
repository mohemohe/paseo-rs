//! Where `[` and `]` go.
use super::*;

/// The symbols that follow `[` and `]`.
pub(super) fn is_symbol(c: char) -> bool {
    matches!(
        c,
        '(' | ')' | '{' | '}' | '[' | ']' | '*' | '/' | 'm' | 'M' | '#'
    )
}

/// The next place of `symbol` after `from`, or the one before.
pub(super) fn symbol(text: &str, from: usize, symbol: char, forward: bool) -> Option<usize> {
    let after = next(text, from);
    let ahead = text[after..].char_indices().map(|(at, c)| (after + at, c));
    let behind = text[..from].char_indices().rev();
    let find = |mut is: Box<dyn FnMut(usize, char) -> bool + '_>| {
        let found = if forward {
            ahead.clone().find(|(at, c)| is(*at, *c))
        } else {
            behind.clone().find(|(at, c)| is(*at, *c))
        };
        found.map(|(at, _)| at)
    };
    match symbol {
        '(' | ')' | '{' | '}' => {
            let (open, close) = if matches!(symbol, '(' | ')') {
                ('(', ')')
            } else {
                ('{', '}')
            };
            // Only brackets that are open here.
            if forward && symbol == close {
                closing(text, after, (open, close))
            } else if !forward && symbol == open {
                opening(text, from, (open, close))
            } else {
                find(Box::new(move |_, c| c == symbol))
            }
        }
        '[' | ']' => {
            let brace = if (symbol == ']') == forward { '{' } else { '}' };
            let edge = if forward { text.len() } else { 0 };
            find(Box::new(move |at, c| {
                c == brace && line_start(text, at) == at
            }))
            .or(Some(edge))
        }
        '*' | '/' => {
            // The end of a comment, or the start of the one before.
            let mut last = ' ';
            find(Box::new(move |_, c| {
                let found = last == '*' && c == '/';
                last = c;
                found
            }))
        }
        'm' | 'M' => {
            let brace = if symbol == 'm' { '{' } else { '}' };
            find(Box::new(move |_, c| c == brace))
        }
        '#' => {
            let mut depth = 0;
            find(Box::new(move |at, c| {
                if c != '#' || line_start(text, at) != at {
                    return false;
                }
                let word = &text[at + 1..run_end(text, at + 1, false)];
                let starts = matches!(word, "if" | "ifdef" | "ifndef");
                let ends = word == "endif";
                let (deeper, out) = if forward {
                    (starts, ends)
                } else {
                    (ends, starts)
                };
                if depth == 0 && (out || word == "else") {
                    return true;
                }
                depth += i32::from(deeper) - i32::from(out);
                false
            }))
        }
        _ => None,
    }
}
