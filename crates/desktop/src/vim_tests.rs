use super::*;
use rune::Mods;

/// An editor whose cursor is at `|`.
struct Editor {
    vim: Vim,
    memory: Memory,
    edit: TextEdit,
    read_only: bool,
}

fn editor(text: &str) -> Editor {
    let at = text.find('|').expect("a cursor");
    let mut edit = TextEdit::new(text.replacen('|', "", 1));
    edit.set_caret(at);
    edit.focused = true;
    Editor {
        vim: Vim::default(),
        memory: Memory::default(),
        edit,
        read_only: false,
    }
}

impl Editor {
    fn press(&mut self, key: Key, mods: Mods) -> Outcome {
        let event = KeyEvent { key, mods };
        let outcome = self
            .vim
            .key(&mut self.memory, &mut self.edit, &event, self.read_only, 10);
        if !outcome.consumed {
            self.edit.key(&event, None);
        }
        outcome
    }

    /// Types `keys`: `\u{1b}` is Escape, `\n` Enter and a control character Ctrl and its letter.
    fn keys(&mut self, keys: &str) -> &mut Self {
        for c in keys.chars() {
            let (key, ctrl) = match c {
                ESCAPE => (Key::Escape, false),
                BACKSPACE => (Key::Backspace, false),
                '\n' => (Key::Enter, false),
                c if c.is_control() => {
                    let letter = char::from(c as u8 | 0x60).to_string();
                    (Key::Text(letter), true)
                }
                c => (Key::Text(c.to_string()), false),
            };
            let mods = Mods {
                ctrl,
                cmd: ctrl && !cfg!(target_os = "macos"),
                ..Default::default()
            };
            self.press(key, mods);
        }
        self
    }

    /// The text with the cursor, or the selection between brackets.
    fn shown(&self) -> String {
        let mut text = self.edit.text.clone();
        let (start, end) = self.edit.range();
        if start == end {
            text.insert(start, '|');
        } else {
            text.insert(end, '⟧');
            text.insert(start, '⟦');
        }
        text
    }
}

#[track_caller]
fn check(cases: &[(&str, &str, &str)]) {
    for (before, keys, after) in cases {
        let mut editor = editor(before);
        editor.keys(keys);
        assert_eq!(editor.shown(), *after, "{before:?} {keys:?}");
    }
}

#[test]
fn moves() {
    check(&[
        ("|abc", "l", "a|bc"),
        ("|abc", "9l", "ab|c"),
        ("ab|c\nd", "2h", "|abc\nd"),
        ("ab|cd\ne\nfghi", "jj", "abcd\ne\nfg|hi"),
        ("|ab\ncdef", "$j", "ab\ncde|f"),
        ("ab\n|cd", "k", "|ab\ncd"),
        ("  a|b", "0", "|  ab"),
        ("  a|b", "^", "  |ab"),
        ("|a\n  b", "+", "a\n  |b"),
        ("|foo.bar baz", "w", "foo|.bar baz"),
        ("|foo.bar baz", "W", "foo.bar |baz"),
        ("|foo\n\nbar", "w", "foo\n|\nbar"),
        ("|foo\n\nbar", "2w", "foo\n\n|bar"),
        ("|foo bar", "e", "fo|o bar"),
        ("fo|o bar", "e", "foo ba|r"),
        ("foo ba|r", "2b", "|foo bar"),
        ("foo |bar", "ge", "fo|o bar"),
        ("a\nb|c", "gg", "|a\nbc"),
        ("|a\nb\n c", "G", "a\nb\n |c"),
        ("|a\nb\nc", "2G", "a\n|b\nc"),
        ("|a,b,c", "f,", "a|,b,c"),
        ("|a,b,c", "f,;", "a,b|,c"),
        ("|aa,b,c", "t,;", "aa,|b,c"),
        ("a,b,|c", "F,", "a,b|,c"),
        ("a,b,|c", "2F,,", "a,b|,c"),
        ("|f(a(b))", "%", "f(a(b)|)"),
        ("f(a(b)|)", "%", "f|(a(b))"),
        ("|a\nb\n\nc", "}", "a\nb\n|\nc"),
        ("a\nb\n\n|c", "{", "a\nb\n|\nc"),
        ("|a\nb\nc\nd\ne\nf\ng", "\u{4}", "a\nb\nc\nd\ne\n|f\ng"),
        ("|日本 語", "w", "日本 |語"),
        ("|e\u{301}a", "l", "e\u{301}|a"),
        ("|a\r\nb", "$j", "a\r\n|b"),
    ]);
}

#[test]
fn operators() {
    check(&[
        ("a|bc", "x", "a|c"),
        ("a|bc", "5x", "|a"),
        ("ab|c", "X", "a|c"),
        ("|foo bar", "dw", "|bar"),
        ("foo |bar\nbaz", "dw", "foo| \nbaz"),
        ("|a b c d", "2d2w", "|"),
        ("a\n|b\nc", "dd", "a\n|c"),
        ("a\n|b", "dd", "|a"),
        ("|a\nb\nc", "2dd", "|c"),
        ("|a\nb\nc", "dj", "|c"),
        ("a\nb\n|c", "dgg", "|"),
        ("a|b c", "D", "|a"),
        ("|a\nb\n\nc", "d}", "|\nc"),
        ("f(|a, b)", "dt)", "f(|)"),
        ("f(|a, b)", "d%", "f|, b)"),
        ("|f(a)b", "d%", "|b"),
        ("|a\r\nb", "dd", "|b"),
        ("|foo bar", "yiwP", "fo|ofoo bar"),
        ("|a\nb", "yyp", "a\n|a\nb"),
        ("a\n|b", "yyP", "a\n|b\nb"),
        ("a\n|b", "yyp", "a\nb\n|b"),
        ("|ab", "xp", "b|a"),
        ("|a\nb", ">>", "  |a\nb"),
        ("  |a\n    b", "<j", "|a\n  b"),
        ("|foo", "gUU", "|FOO"),
        ("|Foo bar", "g~w", "|fOO bar"),
        ("|foo", "~~", "FO|o"),
        ("|a\n  b", "J", "a| b"),
        ("|a\nb\nc", "3J", "a b| c"),
        ("|abc", "2rx", "x|xc"),
        ("a|b", "r\n", "a\n|"),
        ("|", "x", "|"),
    ]);
}

#[test]
fn line_breaks_are_those_of_the_file() {
    check(&[
        ("|a\r\nb", "yyp", "a\r\n|a\r\nb"),
        ("a\r\n|b", "yyp", "a\r\nb\r\n|b"),
        ("|a\r\nb", "ddp", "b\r\n|a"),
        ("|a\r\nb", "ox\u{1b}", "a\r\n|x\r\nb"),
        ("a\r\n|b", "Ox\u{1b}", "a\r\n|x\r\nb"),
        ("|abc\r\nd", "lr\n", "a\r\n|c\r\nd"),
        ("|ab\r\nc", "vlr\n", "|\r\n\r\n\r\nc"),
        ("|a\r\nb\r\nc", "yjGVp", "a\r\nb\r\n|a\r\nb"),
    ]);
}

#[test]
fn text_objects() {
    check(&[
        ("a fo|o b", "diw", "a | b"),
        ("a fo|o b", "daw", "a |b"),
        ("a fo|o", "daw", "|a"),
        ("x = \"a|b\"", "di\"", "x = \"|\""),
        ("|x = \"ab\"", "di\"", "x = \"|\""),
        ("x = \"a|b\"", "da\"", "x =| "),
        ("f(a, (|b), c)", "2di(", "f(a, (|), c)"),
        ("f(a, |c)", "dib", "f(|)"),
        ("f(a, |c)", "dab", "|f"),
        ("f {\n  a\n  |b\n}", "di{", "f {\n|}"),
        ("a\n\n|b\nc\n\nd", "dap", "a\n\n|d"),
        ("a\n\nb\n|c\n\nd", "dip", "a\n\n|\nd"),
    ]);
}

#[test]
fn inserts() {
    check(&[
        ("a|b", "ix\u{1b}", "a|xb"),
        ("|ab", "ax\u{1b}", "a|xb"),
        ("  a|b", "Ix\u{1b}", "  |xab"),
        ("|ab", "Ax\u{1b}", "ab|x"),
        ("  |a\nb", "ox\u{1b}", "  a\n  |x\nb"),
        ("  |a\nb", "o\u{1b}", "  a\n|\nb"),
        ("  |a", "Ox\u{1b}", "  |x\n  a"),
        ("|a", "3ix\u{1b}", "xx|xa"),
        ("|foo bar", "cwx\u{1b}", "|x bar"),
        ("|a b", "cwx\u{1b}", "|x b"),
        ("  fo|o\nb", "ccx\u{1b}", "  |x\nb"),
        ("f {\n  |a\n}", "ci{x\u{1b}", "f {\n  |x\n}"),
        ("|", "sx\u{1b}", "|x"),
        (
            "|abc",
            "ix\u{3}l",
            if cfg!(target_os = "macos") {
                "x|abc"
            } else {
                "x|labc"
            },
        ),
    ]);
}

#[test]
fn what_replaces_the_copied_indentation_stays() {
    let mut editor = editor("\t|a");
    editor.keys("o");
    editor.press(Key::Backspace, Mods::default());
    editor.keys("}\u{1b}");
    assert_eq!(editor.shown(), "\ta\n|}");

    let mut repeating = self::editor("\t|foo\n\tbar");
    repeating.keys("cc");
    repeating.press(Key::Backspace, Mods::default());
    repeating.keys("}\u{1b}j.");
    assert_eq!(repeating.shown(), "}\n|}");

    let mut moving = self::editor("|abc\nxyz");
    moving.keys("A");
    moving.press(Key::Left, Mods::default());
    moving.keys("X\u{1b}j.");
    assert_eq!(moving.shown(), "abXc\nxy|Xz");

    let mut changing = self::editor("|one two");
    changing.keys("cwabc");
    changing.press(Key::Left, Mods::default());
    changing.keys("X\u{1b}w.");
    assert_eq!(changing.edit.text, "abXc Xtwo");

    let mut returning = self::editor("|abc\nxyz");
    returning.keys("A");
    returning.press(Key::Left, Mods::default());
    returning.keys("X");
    returning.press(Key::Right, Mods::default());
    returning.keys("\u{1b}j.");
    assert_eq!(returning.edit.text, "abXc\nxyXz");
}

#[test]
fn visual_selections() {
    check(&[
        ("|foo bar", "ve", "⟦foo⟧ bar"),
        ("foo |bar", "vb", "⟦foo b⟧ar"),
        ("|foo bar", "ved", "| bar"),
        ("a|b\ncd\ne", "Vj", "⟦ab\ncd⟧\ne"),
        ("a|b\ncd\ne", "Vjd", "|e"),
        ("a|b\ncd\ne", "Vjo", "⟦ab\ncd⟧\ne"),
        ("|a\nb\nc", "Vj>", "  |a\n  b\nc"),
        ("|a\nb\nc", "VjJ", "a| b\nc"),
        ("f(|a b)", "vi(", "f(⟦a b⟧)"),
        ("|foo bar", "viwy$p", "foo barfo|o"),
        ("|foo bar", "yiwwviwp", "foo fo|o"),
        ("|foo bar", "vlrx", "|xxo bar"),
        ("|foo", "vlU", "|FOo"),
        ("|foo", "vl\u{1b}", "f|oo"),
        ("|foo bar", "vecx\u{1b}", "|x bar"),
    ]);
}

#[test]
fn searches_for_what_is_typed_and_for_a_word() {
    check(&[
        ("|a foo b foo", "/foo\n", "a |foo b foo"),
        ("|a foo b foo", "/foo\nn", "a foo b |foo"),
        ("|a foo b foo", "/foo\nnn", "a |foo b foo"),
        ("a foo b |foo", "?foo\n", "a |foo b foo"),
        ("|a foo b foo", "/foo\nN", "a foo b |foo"),
        ("|a Foo foo", "/Foo\n", "a |Foo foo"),
        ("|foo food foo", "*", "foo food |foo"),
        ("|a (b", "/(\n", "a |(b"),
        ("|a foo", "d/foo\n", "|foo"),
        ("|a b", "/bx\u{8}\n", "a |b"),
    ]);
    let mut editor = editor("|a b");
    editor.keys("d/b");
    assert_eq!(editor.vim.prompt(), Some("/b"));
    editor.keys("\u{8}\u{8}");
    assert_eq!(editor.vim.prompt(), None);
    editor.keys("/b\u{1b}x");
    assert_eq!(editor.shown(), "| b");
}

#[test]
fn a_command_is_undone_redone_and_repeated_as_a_whole() {
    check(&[
        ("|foo bar", "cwxy\u{1b}u", "|foo bar"),
        ("|foo bar", "cwxy\u{1b}u\u{12}", "|xy bar"),
        ("|foo bar", "xcwxy\u{1b}uu", "|foo bar"),
        ("a\n|b\nc", "ddggu\u{12}", "a\n|c"),
        ("|abcd", "xxxu", "|cd"),
        ("|abcd", "xxx2u", "|bcd"),
        // A later edit forgets what was undone.
        ("|a b", "cwxy\u{1b}uxxx", "|"),
        ("|a b", "cwxy\u{1b}uxxu", "| b"),
        ("|foo foo", "cwx\u{1b}w.", "x |x"),
        ("|a\nb", "Ax\u{1b}j.", "ax\nb|x"),
        ("|a\nb\nc", "dd.", "|c"),
        ("|abcdef", "2x.", "|ef"),
        ("|abcdef", "x3.", "|ef"),
        ("|abcdef", "vld.", "|ef"),
        ("|a\nb\nc\nd\ne", "Vjd.", "|e"),
    ]);
}

fn editor_with_full_history() -> Editor {
    let mut editor = editor("|foo bar");
    editor.keys(&"~".repeat(300));
    editor
}

#[test]
fn undoing_a_change_does_not_depend_on_how_long_the_history_is() {
    let mut editor = editor("|foo bar");
    editor.keys(&"~".repeat(301));
    editor.keys("0cwnew\u{1b}");
    assert_eq!(editor.edit.text, "new BAR");
    let (undo, _) = editor.edit.history_len();
    editor.keys("u");
    assert_ne!(editor.edit.text, "new BAR");
    assert!(editor.edit.text.eq_ignore_ascii_case("foo bar"));
    assert_eq!(editor.edit.history_len(), (undo - 1, 1));
    // A full history cannot tell what was typed and deleted again, which stays deleted.
    let mut full = editor_with_full_history();
    let text = full.edit.text.clone();
    full.keys("ix");
    full.press(Key::Backspace, Mods::default());
    full.keys("\u{1b}");
    assert_eq!(full.edit.text, text);
    // What is typed and deleted again leaves nothing to undo.
    editor.keys("ix");
    editor.press(Key::Backspace, Mods::default());
    editor.keys("\u{1b}");
    assert_eq!(editor.edit.history_len().0, undo - 1);
}

#[test]
fn an_input_method_types_only_where_text_is_expected() {
    let commit = |editor: &mut Editor, text: &str| {
        editor.edit.ime(&rune::Ime::Commit(text.into()));
        editor
            .vim
            .typed(&mut editor.memory, &mut editor.edit, false, 10)
    };
    let mut editor = editor("|a 検索 b");
    assert_eq!(commit(&mut editor, "あ"), Some(Outcome::default()));
    assert_eq!(editor.shown(), "|a 検索 b");
    assert_eq!(editor.edit.history_len(), (0, 0));
    editor.keys("/");
    commit(&mut editor, "検索");
    assert_eq!(editor.vim.prompt(), Some("/検索"));
    editor.keys("\n");
    assert_eq!(editor.shown(), "a |検索 b");
    editor.keys("r");
    assert!(commit(&mut editor, "探").unwrap().edited);
    assert_eq!(editor.shown(), "a |探索 b");
    // It leaves the history alone.
    editor.keys("u");
    assert_eq!(commit(&mut editor, "あ"), Some(Outcome::default()));
    assert_eq!(editor.edit.text, "a 検索 b");
    editor.keys("\u{12}");
    assert_eq!(editor.shown(), "a |探索 b");
    editor.keys("vl");
    assert!(commit(&mut editor, "あ").is_some());
    assert_eq!(editor.shown(), "a ⟦探索⟧ b");
    editor.keys("\u{1b}i");
    assert_eq!(commit(&mut editor, "あ"), None);
    assert_eq!(editor.edit.text, "a 探あ索 b");
}

#[test]
fn the_selection_of_the_editor_sets_the_mode() {
    let mut editor = editor("|foo bar");
    assert_eq!(editor.vim.mode(&editor.edit), "NORMAL");
    assert_eq!(editor.vim.block(&editor.edit), Some(0..1));
    editor.edit.set_selection(0, 3);
    assert_eq!(editor.vim.mode(&editor.edit), "VISUAL");
    assert_eq!(editor.vim.block(&editor.edit), None);
    editor.keys("ld");
    assert_eq!(editor.shown(), "|bar");
    // A click past the end of a line is on its last character.
    editor.edit.set_caret(3);
    assert_eq!(editor.vim.block(&editor.edit), Some(2..3));
    editor.keys("i");
    assert_eq!(editor.vim.mode(&editor.edit), "INSERT");
    assert_eq!(editor.vim.block(&editor.edit), None);
}

#[test]
fn shortcuts_paste_as_typing_and_undo_whole_commands() {
    let primary = Mods {
        cmd: true,
        ctrl: !cfg!(target_os = "macos"),
        ..Default::default()
    };
    let mut pasting = editor("|ab");
    assert!(!pasting.press(Key::Command('v'), primary).consumed);
    assert!(!pasting.vim.paste(&mut pasting.edit, "xy"));
    assert_eq!(pasting.vim.mode(&pasting.edit), "INSERT");
    pasting.edit.paste("xy");
    pasting.keys("\u{1b}");
    assert_eq!(pasting.shown(), "ax|yb");
    pasting.keys("u");
    assert_eq!(pasting.shown(), "|ab");

    let mut searching = editor("|a foo");
    searching.keys("/f");
    assert!(searching.vim.paste(&mut searching.edit, "oo\nbar"));
    assert_eq!(searching.vim.prompt(), Some("/foo"));
    searching.keys("\n");
    assert_eq!(searching.shown(), "a |foo");

    let mut undoing = editor("|foo bar");
    undoing.keys("cwxy\u{1b}");
    let outcome = undoing.press(Key::Command('z'), primary);
    assert!(outcome.consumed && outcome.edited);
    assert_eq!(undoing.shown(), "|foo bar");
}

#[test]
fn a_file_that_is_only_read_is_moved_in_and_copied_from() {
    let mut editor = editor("|foo bar");
    editor.read_only = true;
    editor.keys("xiddcwpJ~u.>>");
    assert_eq!(editor.edit.text, "foo bar");
    assert_eq!(editor.vim.mode(&editor.edit), "NORMAL");
    editor.keys("\u{1b}0wyw");
    assert_eq!(editor.shown(), "foo |bar");
    assert_eq!(editor.memory.register.as_ref().unwrap().text, "bar");
}

#[test]
fn a_command_places_the_line_in_the_viewport() {
    let mut editor = editor("|a");
    let z = || Key::Text("z".into());
    assert_eq!(editor.press(z(), Mods::default()).place, None);
    let outcome = editor.press(z(), Mods::default());
    assert_eq!(outcome.place, Some(Place::Center));
}
