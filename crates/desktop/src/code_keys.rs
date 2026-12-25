//! Brackets and indentation in the source of a file (upstream `file-panels/source/editor`, which
//! has them from CodeMirror).

use rune::{Key, KeyEvent, TextEdit};
use rune_kit::code_editor::{IndentStyle, auto_indent_enter, indent_selection, outdent_selection};
use rune_kit::syntax::{self, Paint, Syntax};

/// One level of indentation, as CodeMirror's default `indentUnit`.
const INDENT: IndentStyle = IndentStyle::Spaces(2);
/// How far a bracket is looked for, as CodeMirror's `maxScanDistance`.
const FARTHEST: usize = 10_000;

/// The language that colours the file.
pub(crate) fn language(path: &str) -> Option<&'static str> {
    syntax::lang_for_path(path).filter(|language| syntax::known(language))
}

/// Where the bracket at `at` and the one it pairs with are, the opening one first.
pub(crate) fn brackets(text: &str, language: Option<&str>, at: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let bracket = *bytes.get(at)?;
    let (other, opens) = match bracket {
        b'(' => (b')', true),
        b'[' => (b']', true),
        b'{' => (b'}', true),
        b')' => (b'(', false),
        b']' => (b'[', false),
        b'}' => (b'{', false),
        _ => return None,
    };
    let colours = syntax::highlight(language, text);
    // A bracket in a comment or a string does not pair with one of the code.
    let aside = |at: usize| {
        let index = colours.partition_point(|(range, _)| range.end <= at);
        let (range, paint) = colours.get(index)?;
        let kind = [Syntax::Comment, Syntax::String, Syntax::Regex]
            .into_iter()
            .find(|kind| *paint == Paint::Kind(*kind));
        kind.filter(|_| range.contains(&at))
    };
    let place = aside(at);
    let mut depth = 0;
    let mut pairs = |at: &usize| {
        let byte = bytes[*at];
        if (byte != bracket && byte != other) || aside(*at) != place {
            return false;
        }
        depth += if byte == bracket { 1 } else { -1 };
        depth == 0
    };
    if opens {
        let end = bytes.len().min(at + FARTHEST);
        (at..end).find(&mut pairs).map(|close| (at, close))
    } else {
        let start = at.saturating_sub(FARTHEST);
        (start..=at).rev().find(&mut pairs).map(|open| (open, at))
    }
}

/// The spaces and tabs that `line` starts with.
fn indentation(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

/// Takes a key that indents. Returns how much it put after the caret, or `None` for other keys.
pub(crate) fn indent(
    edit: &mut TextEdit,
    language: Option<&str>,
    event: &KeyEvent,
    vim: bool,
) -> Option<usize> {
    let mods = event.mods;
    let other = mods.cmd || mods.ctrl || mods.alt || mods.logo;
    if other || edit.is_composing() || edit.has_extra_carets() {
        return None;
    }
    let mut after = 0;
    let (start, end) = edit.range();
    let line = edit.line_range(edit.line_of_byte(start)).start;
    let before = edit.text[line..start].to_owned();
    match &event.key {
        // Vim has its own way.
        Key::Tab if vim => return None,
        Key::Tab if mods.shift => {
            outdent_selection(edit, INDENT);
        }
        Key::Tab if start == end => edit.undo_group(|edit| {
            let unit = INDENT.unit();
            edit.set_caret(line);
            edit.insert(&unit);
            edit.set_caret(start + unit.len());
        }),
        Key::Tab => {
            indent_selection(edit, INDENT);
        }
        Key::Enter if !mods.shift => {
            // The space where a line is split does not go down with the rest of it.
            if indentation(&before) != before {
                let space = indentation(&edit.text[end..]).len();
                edit.set_selection(start, end + space);
            }
            let rest = edit.text.len() - edit.range().1;
            let blocks = !before.trim_end().ends_with(':')
                || matches!(language, Some("python" | "yaml" | "yml"));
            if language.is_some() && blocks {
                auto_indent_enter(edit, INDENT);
            } else {
                edit.insert(&format!("\n{}", indentation(&before)));
            }
            after = edit.text.len() - edit.focus - rest;
        }
        // What closes a block goes back to where the block starts.
        Key::Text(text)
            if matches!(text.as_str(), ")" | "]" | "}")
                && language.is_some()
                && indentation(&before) == before =>
        {
            let mut closed = edit.text.clone();
            closed.replace_range(start..end, text);
            let (open, _) = brackets(&closed, language, start)?;
            let opening = &edit.text[edit.line_range(edit.line_of_byte(open))];
            let with = format!("{}{text}", indentation(opening));
            edit.undo_group(|edit| {
                edit.set_selection(line, end);
                edit.insert(&with);
            });
        }
        _ => return None,
    }
    Some(after)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brackets_of_the_code_do_not_pair_with_those_of_comments_and_strings() {
        let text = "fn a() {\n  // TODO: {\n  let b = \"}\";\n}\n";
        let at = |found: &str| text.find(found).unwrap();
        let end = text.rfind('}').unwrap();
        let block = Some((at("{\n"), end));
        assert_eq!(brackets(text, Some("rust"), at("{\n")), block);
        assert_eq!(brackets(text, Some("rust"), end), block);
        assert_eq!(brackets(text, Some("rust"), at("TODO: {") + 6), None);
        assert_eq!(
            brackets(text, Some("rust"), at("(")),
            Some((at("("), at(")")))
        );
        assert_eq!(brackets(text, None, at("()")), Some((at("("), at(")"))));

        let mut edit = TextEdit::new("fn a() {\n  // TODO: {\n  ");
        let close = KeyEvent::from(Key::Text("}".into()));
        assert_eq!(indent(&mut edit, Some("rust"), &close, false), Some(0));
        assert_eq!(edit.text, "fn a() {\n  // TODO: {\n}");

        // Also at the start of a line, and without the space where a line is split.
        let mut edit = TextEdit::new("  if (a) {\n");
        assert_eq!(
            indent(&mut edit, Some("typescript"), &close, false),
            Some(0)
        );
        assert_eq!(edit.text, "  if (a) {\n  }");
        let mut edit = TextEdit::new("if ready: run()");
        edit.set_caret(9);
        let enter = KeyEvent::from(Key::Enter);
        assert_eq!(indent(&mut edit, Some("python"), &enter, false), Some(0));
        assert_eq!(edit.text, "if ready:\n  run()");
        // An empty line above leaves the indentation.
        edit.set_caret(10);
        assert_eq!(indent(&mut edit, Some("python"), &enter, false), Some(0));
        assert_eq!(edit.text, "if ready:\n\n  run()");
    }
}
