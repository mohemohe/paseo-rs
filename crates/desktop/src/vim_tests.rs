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
    edit.set_return_inserts_newline(true);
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
            let before = self.edit.text.clone();
            self.edit.key(&event, None);
            if self.edit.text != before {
                self.vim
                    .typed(&mut self.memory, &mut self.edit, self.read_only, 10);
            }
        }
        outcome
    }

    /// Types `keys`: `\u{1b}` is Escape, `\n` Enter and a control character Ctrl and its letter.
    fn keys(&mut self, keys: &str) -> &mut Self {
        for c in keys.chars() {
            let (key, ctrl) = match c {
                ESCAPE => (Key::Escape, false),
                BACKSPACE => (Key::Backspace, false),
                UP => (Key::Up, false),
                DOWN => (Key::Down, false),
                RIGHT => (Key::Right, false),
                INSERT => (Key::Insert, false),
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

    fn paste(&mut self, text: &str) {
        let (memory, edit) = (&mut self.memory, &mut self.edit);
        if !self.vim.paste(memory, edit, text) {
            edit.insert(text);
            self.vim.typed(memory, edit, false, 10);
        }
    }

    /// Types `text` with an input method.
    fn commit(&mut self, text: &str) -> Option<Outcome> {
        self.edit.ime(&rune::Ime::Commit(text.into()));
        self.vim.typed(&mut self.memory, &mut self.edit, false, 10)
    }

    fn answer(&mut self, answer: Answer) -> Outcome {
        let (memory, edit) = (&mut self.memory, &mut self.edit);
        self.vim.answer(memory, edit, answer, false, 10)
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
        ("|abc\nd", "lr\n", "a\n|c\nd"),
        ("|ab\nc", "vlr\n", "|\n\n\nc"),
        ("a|b", "r\n", "a\n|"),
        ("|", "x", "|"),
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
    let commit = |editor: &mut Editor, text: &str| editor.commit(text);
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
    assert!(
        !pasting
            .vim
            .paste(&mut pasting.memory, &mut pasting.edit, "xy")
    );
    assert_eq!(pasting.vim.mode(&pasting.edit), "INSERT");
    pasting.edit.paste("xy");
    pasting.keys("\u{1b}");
    assert_eq!(pasting.shown(), "ax|yb");
    pasting.keys("u");
    assert_eq!(pasting.shown(), "|ab");

    let mut searching = editor("|a foo");
    searching.keys("/f");
    assert!(
        searching
            .vim
            .paste(&mut searching.memory, &mut searching.edit, "oo\nbar")
    );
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
    assert_eq!(editor.memory.registers[&'"'].text, "bar");
}

#[test]
fn commands_after_a_colon() {
    check(&[
        ("|a\nb\n  c", ":3\n", "a\nb\n  |c"),
        ("|a\nb\nc", ":$\n", "a\nb\n|c"),
        ("a\nb\n|c", ":-1\n", "a\n|b\nc"),
        ("|a a\na", ":s/a/b/\n", "|b a\na"),
        ("|a a\na", ":s/a/b/g\n", "|b b\na"),
        ("|a a\na", ":%s/a/b/g\n", "b b\n|b"),
        ("|a a\na", ":%s/a/b/g\nu", "|a a\na"),
        ("|a a a", ":s/a/b/\n@:@@", "|b b b"),
        ("|aaa\naaa\naaa", ":%s/a//\n2@:", "\n\n|"),
        ("|a\na\na", ":2,3s/a/b/\n", "a\nb\n|b"),
        ("|a\na\na", ":.,+1s/a/b/\n", "b\n|b\na"),
        ("|a\na\na", "Vj:s/a/b/\n", "b\n|b\na"),
        ("|ab cd", ":s/(b) (c)/$2-\\1&\\&/\n", "|ac-bb c&d"),
        ("|a/b", ":s/\\//\\n/\n", "|a\nb"),
        ("|a/b", ":s#/#.#\n", "|a.b"),
        ("|Aa", ":s/a/b/gI\n", "|Ab"),
        ("|a,b", ":s/,/, \n", "|a, b"),
        ("|a a", ":s/a/b/g \n", "|b b"),
        ("|a A", "/a\n:s//b/gI\n", "|b A"),
        ("|a b", "/b\n:s//c/\n", "|a c"),
        ("|a\nb\nc", ":2d\n", "a\n|c"),
        ("|a\nb\nc", ":2,3y\nP", "|b\nc\na\nb\nc"),
        ("|a\nb\nc", ":d x\n\"xp", "b\n|a\nc"),
        ("|a\nb\nc", ":1,2j\n", "a| b\nc"),
        ("|a\nb", ":%>\n", "  |a\n  b"),
        ("|abc", "x:u\n:red\n", "|bc"),
        ("|abc", ":x\u{8}\u{8}x", "|bc"),
        ("|abc", ":2\u{1b}x", "|bc"),
    ]);
    let mut editor = editor("|a b");
    let typed = editor.press(Key::Text(":".into()), Mods::default());
    assert!(typed.consumed);
    editor.keys("w");
    assert_eq!(editor.vim.prompt(), Some(":w"));
    assert!(editor.press(Key::Enter, Mods::default()).save);
    editor.keys(":zz\n");
    let unknown = Notice::Unknown("zz".into());
    assert_eq!(editor.vim.notice(), Some(&unknown));
    editor.keys("l");
    assert_eq!(editor.vim.notice(), None);
    editor.keys(":s/x/y/\n");
    let missing = Notice::NotFound("x".into());
    assert_eq!(editor.vim.notice(), Some(&missing));
    editor.keys("/x\n");
    assert_eq!(editor.vim.notice(), Some(&missing));
    editor.keys("/b\n");
    let matches = |editor: &Editor| editor.vim.matches(&editor.memory, &editor.edit.text);
    assert_eq!(matches(&editor), vec![2..3]);
    editor.keys(":noh\n");
    assert!(matches(&editor).is_empty());
    let mut cases = self::editor("|foo FOO");
    cases.keys("/foo\n");
    assert_eq!(matches(&cases), vec![0..3, 4..7]);
    cases.keys(":s//foo/I\n");
    assert_eq!(matches(&cases), vec![0..3]);
}

#[test]
fn registers() {
    check(&[
        ("|ab cd", "\"ayww\"ap", "ab cab| d"),
        ("|ab cd", "\"ayww\"byw\"aP", "ab ab| cd"),
        ("|ab cd", "\"ayww\"Ayw0\"ap", "aab c|db cd"),
        ("|ab", "yl\"_xp", "b|a"),
        ("|a\nb\nc", "dddd\"2p", "c\n|a"),
        ("|a\nb\nc", "yyjdd\"0P", "a\n|a\nc"),
    ]);
    let mut editor = editor("|ab\ncd");
    editor.keys("\"+");
    let copied = editor.press(Key::Text("x".into()), Mods::default());
    assert_eq!(copied.copy.as_deref(), Some("a"));
    editor.keys("\"+");
    let asked = editor.press(Key::Text("p".into()), Mods::default());
    assert_eq!((asked.ask, asked.edited), (Some(Ask::Clipboard), false));
    let pasted = editor.answer(Answer::Text("e\n".into()));
    assert!(pasted.edited);
    assert_eq!(editor.shown(), "b\n|e\ncd");
    let mut block = self::editor("|ab\ncd");
    block.keys("\u{11}j\"+y$\"+p");
    block.answer(Answer::Text("a\nc".into()));
    assert_eq!(block.shown(), "ab|a\ncdc");
    editor.keys("v\"+p");
    assert!(!editor.answer(Answer::Text(String::new())).edited);
    assert_eq!(editor.edit.text, "b\ne\ncd");
}

#[test]
fn marks_and_jumps() {
    check(&[
        ("|a\nb\nc", "majj'ax", "|\nb\nc"),
        ("a b|c", "ma0`ax", "a |b"),
        ("|abc", "lmahd`a", "|bc"),
        ("a\n|b", "maggOx\u{1b}'aD", "x\na\n|"),
        ("|a\nb\nc", "jmak:d\n'ax", "|\nc"),
        ("|a\nb\nc", "'zx", "|\nb\nc"),
        ("|a\nb\nc", "G\u{f}", "|a\nb\nc"),
        ("|a\nb\nc", "G\u{f}\t", "a\nb\n|c"),
        ("|a\nb\nc", "Ggg''", "a\nb\n|c"),
        ("|a\nb\nc", "2GG2\u{f}", "|a\nb\nc"),
        ("|ab cd", "vll\u{1b}0gvd", "|cd"),
        ("|a\nb\nc", "Vj>gv>", "    |a\n    b\nc"),
        ("|abc\nd", "Ax\u{1b}jgiy\u{1b}", "abcx|y\nd"),
        ("|a\n  b", "gJ", "a|  b"),
        ("|abc", "$v0dix\u{1b}", "|x"),
        ("|foo bar", "veAx\u{1b}", "foo|x bar"),
        ("|foo bar", "wveIx\u{1b}", "foo |xbar"),
    ]);
}

#[test]
fn sentences_and_tags() {
    check(&[
        ("|One two. Three! four", ")", "One two. |Three! four"),
        ("|One two. Three! four", "2)", "One two. Three! |four"),
        ("One two. Three! fo|ur", "(", "One two. Three! |four"),
        ("One two. Three! fo|ur", "2(", "One two. |Three! four"),
        ("|a.\n\nb", ")", "a.\n|\nb"),
        ("|a.b (c.) d", ")", "a.b (c.) |d"),
        ("|One. Two", "d)", "|Two"),
        ("<a><b>x|y</b></a>", "dit", "<a><b>|</b></a>"),
        ("<a><b>x|y</b></a>", "dat", "<a>|</a>"),
        ("<a>|t<b>x</b><br/></a>", "dit", "<a>|</a>"),
        ("<p a=\"x>\">|x</p>", "citz\u{1b}", "<p a=\"x>\">|z</p>"),
        ("|x<a></a>", "dit", "|x<a></a>"),
        (
            "<i><b style={{color:'red'}}>f|oo</b></i>",
            "dit",
            "<i><b style={{color:'red'}}>|</b></i>",
        ),
    ]);
}

#[test]
fn macros() {
    check(&[
        ("|a\nb\nc", "qaIx\u{1b}jq@a", "xa\nxb\n|c"),
        ("|a\nb\nc", "qaIx\u{1b}jq2@a", "xa\nxb\n|xc"),
        ("|a\nb\nc", "qaIx\u{1b}jq@a@@", "xa\nxb\n|xc"),
        ("|abcdef", "qaxqqAxq@a", "|ef"),
        ("|abcdef", "qax@aqx", "|cdef"),
        ("|a\nb", "qaA\nx\u{1b}jq@a", "a\nx\nb\n|x"),
    ]);
    let mut saving = self::editor("|a\nb");
    saving.keys("qa\"+yyIx\u{1b}:w\njq@");
    let played = saving.press(Key::Text("a".into()), Mods::default());
    assert_eq!((played.copy.as_deref(), played.save), (Some("b\n"), true));
    assert_eq!(saving.edit.text, "xa\nxb");

    let mut nested = self::editor("|abcdef");
    nested.keys("qaxqqb@aq2@");
    let played = nested.press(Key::Text("b".into()), Mods::default());
    assert!(played.edited);
    assert_eq!(nested.shown(), "|ef");

    let mut dates = self::editor("|日付\n時刻");
    dates.keys("qaI");
    dates.commit("日本");
    dates.keys("\u{1b}jq@a");
    assert_eq!(dates.edit.text, "日本日付\n日本時刻");

    let mut editor = editor("|a\nb");
    editor.keys("qaA");
    editor.commit("あ");
    editor.keys("c\u{1b}j");
    assert_eq!(editor.memory.recording(), Some('a'));
    editor.keys("q@a");
    assert_eq!(editor.memory.recording(), None);
    assert_eq!(editor.edit.text, "aあc\nbあc");
}

#[test]
fn blocks() {
    check(&[
        ("a|bc\ndef", "\u{11}jd", "a|c\ndf"),
        ("a|bc\ndef", "\u{11}jdu", "a|bc\ndef"),
        ("a|bcd\nefgh", "\u{11}jlOx", "a|d\neh"),
        ("a|bc\ndef", "\u{11}jD", "|a\nd"),
        ("a|bc\ndef", "\u{11}jIx\u{1b}", "a|xbc\ndxef"),
        ("a|bc\ndef", "\u{11}jIx\u{1b}u", "a|bc\ndef"),
        ("a|bc\nd\nefg", "\u{11}jjIx\u{1b}", "a|xbc\nd\nexfg"),
        ("a|bc\nd\nefg", "\u{11}jjAx\u{1b}", "ab|xc\nd x\nefxg"),
        ("|ab\nc\ndef", "\u{11}jj$Ax\u{1b}", "ab|x\ncx\ndefx"),
        ("a|bc\ndef", "\u{11}jcxy\u{1b}", "ax|yc\ndxyf"),
        ("a|bc\ndef", "\u{11}jrx", "a|xc\ndxf"),
        ("ab|cd\nefgh\nijkl\nm", "\u{11}jdjj.", "abd\nefh\nij|l\nm"),
        ("|abc\ndef\nxy\n123456", "\u{11}jdjj$.", "bc\nef\n|x\n13456"),
        ("a|bc\ndef\n12", "\u{11}j$dj.", "a\n|\n"),
        ("|abc\ndef", "\u{11}j\u{1b}$gvd", "|bc\nef"),
        ("|abc\ndef", "\u{11}j$\u{1b}0gvd", "|\n"),
        ("a|bc\ndef", "\u{11}jr\n", "|a\nc\nd\nf"),
        ("a|bc\ndef", "\u{11}jU", "a|Bc\ndEf"),
        ("|ab\ncd", "\u{11}jy$p", "ab|a\ncdc"),
        ("|ab\nc", "\u{11}jy$p", "ab|a\nc c"),
        ("|bc\nd", "\u{11}jyjp", "bc\nd|b\n d"),
        ("|abc\ndef\nghi\njkl", "\u{11}jxjj.", "bc\nef\n|hi\nkl"),
        ("|ab\ncd", "yl\u{11}jp", "|ab\nd"),
        ("|a\nb\nc", "\u{11}j>", "  |a\n  b\nc"),
        ("|a\nb\nc", "\u{11}jJ", "a| b\nc"),
    ]);
    let mut editor = editor("a|bc\nd\nefg");
    editor.keys("\u{11}jj");
    assert_eq!(editor.vim.mode(&editor.edit), "VISUAL");
    assert_eq!(editor.edit.selected_all(), "b\nf");
    editor.keys("\u{1b}");
    assert_eq!(editor.shown(), "abc\nd\ne|fg");
    assert!(!editor.edit.has_extra_carets());
}

#[test]
fn commands_ask_where_things_are_on_the_screen() {
    let mut editor = editor("|abcdef\nxyz");
    editor.keys("g");
    let press = |editor: &mut Editor, key: &str| {
        let mods = Mods::default();
        editor.press(Key::Text(key.into()), mods).ask
    };
    assert_eq!(press(&mut editor, "j"), Some(Ask::Rows(1)));
    editor.answer(Answer::Place(3));
    assert_eq!(editor.shown(), "abc|def\nxyz");
    editor.keys("dg");
    assert_eq!(press(&mut editor, "k"), Some(Ask::Rows(-1)));
    assert!(editor.answer(Answer::Place(1)).edited);
    assert_eq!(editor.shown(), "a|def\nxyz");
    assert_eq!(press(&mut editor, "."), Some(Ask::Rows(-1)));
    assert!(editor.answer(Answer::Place(0)).edited);
    assert_eq!(editor.shown(), "|def\nxyz");
    editor.keys("u");
    assert_eq!(editor.edit.text, "adef\nxyz");
    editor.keys("0l2");
    let bottom = Some(Ask::Row(Place::Bottom, 1));
    assert_eq!(press(&mut editor, "L"), bottom);
    editor.answer(Answer::Place(6));
    assert_eq!(editor.shown(), "adef\n|xyz");
    editor.keys("\u{f}");
    assert_eq!(editor.shown(), "a|def\nxyz");
    let control = Mods {
        ctrl: true,
        cmd: !cfg!(target_os = "macos"),
        ..Default::default()
    };
    let scrolls = editor.press(Key::Text("e".into()), control);
    assert_eq!(scrolls.ask, Some(Ask::Scroll(1)));
    editor.answer(Answer::Place(6));
    assert_eq!(editor.shown(), "adef\nx|yz");
}

#[test]
fn a_command_places_the_line_in_the_viewport() {
    let mut editor = editor("|a");
    let z = || Key::Text("z".into());
    assert_eq!(editor.press(z(), Mods::default()).place, None);
    let outcome = editor.press(z(), Mods::default());
    assert_eq!(outcome.place, Some(Place::Center));
}

#[test]
fn commands_on_the_lines_that_match() {
    check(&[
        ("|xa\nxb\nxc\nd", ":g/x/d\n", "|d"),
        ("a\n|xa\nb\nxb", ":g/x/d\n", "a\n|b"),
        ("|xa\nxb\nc", ":g/x/j\n", "xa| xb\nc"),
        ("|a\nx\nb", ":v/x/d\n", "|x"),
        ("|a\nx\nb", ":g!/x/d\n", "|x"),
        ("|a/b\nc", ":g/a\\/b/s/b/d\n", "|a/d\nc"),
        ("|xa\nb\nxc", ":g/x/normal yyGp\n", "xa\nb\nxc\nxa\n|xc"),
        ("|xa\nb\nxc\nd", ":g/^x/normal ddGp\n", "b\nd\nxa\n|xc"),
        ("|x\nx\nsafe\nend", ":g/^x/normal jdd\n", "x\n|safe\nend"),
        ("|xa\nxb\nxc\nxd", ":g/x/normal jdd\n", "xa\n|xc"),
        ("|x\nx", ":g/x/d\n", "|"),
        ("|xa\nxa", ":g/^x/normal yyGpA!<Esc>\n", "xa\nxa\nxa!\nxa|!"),
        ("|xa\nxa\na", ":g/^x/s/a/b/2\n", "xb\nxb\n|b"),
        ("|x\nx\nb", ":g/x/+d\n", "x\n|b"),
        ("|xa\nxb\nd", ":g/x/g/b/s/^/-/\n", "xa\n|--xb\nd"),
        ("|xa\nb\nxc", ":g/x/normal A;<Esc>\nu", "x|a\nb\nxc"),
        ("|xa\nxb\nxc", ":2,3g/x/s//y/\n", "xa\nyb\n|yc"),
        ("|a\nb\nc", ":g/x/d\n", "|a\nb\nc"),
        ("|a\nb\nc", ":g/a/d\n:g//d\n", "|b\nc"),
        ("|a b\nc d\ne f", ":2,3normal wx\n", "a b\nc \ne| "),
        ("|a\nb", ":normal A<lt>b><CR>c\n", "a<b>\n|c\nb"),
        ("|a b c", ":norm dw.\nu", "|a b c"),
        ("|abc", ":norm lvx\n@:", "|a"),
        ("|abc", ":norm lv\nx", "a|c"),
        ("|abc", ":norm \"\nx", "|bc"),
        ("|c\na\nb", ":sort\n", "|a\nb\nc"),
        ("|c\na\nb", ":sort!\nu", "|c\na\nb"),
        ("|x\nc\na\nc", ":2,$sort u\n", "x\n|a\nc"),
        ("|a10\na9\nb", ":sort n\n", "|b\na9\na10"),
        ("|a", ":startinsert!\nb\u{1b}", "a|b"),
    ]);
}

#[test]
fn a_substitution_asks_about_each_match() {
    let mut editor = editor("|a a\na\nba a");
    editor.keys(":%s/a/xy/gc\n");
    let asks = Some(&Notice::Replace("xy".into()));
    assert_eq!(editor.vim.notice(), asks);
    editor.keys("yn");
    assert_eq!(editor.shown(), "xy a\n|a\nba a");
    editor.keys("w");
    assert_eq!(editor.vim.notice(), asks);
    editor.keys("y");
    assert_eq!(editor.shown(), "xy a\nxy\nb|a a");
    editor.keys("a");
    assert_eq!(editor.vim.notice(), None);
    assert_eq!(editor.shown(), "xy a\nxy\n|bxy xy");
    editor.keys("u");
    assert_eq!(editor.shown(), "|a a\na\nba a");
    check(&[
        ("|a a a", ":s/a/b/gc\nnlx", "| b a"),
        ("|a a a", ":s/a/b/gc\nnq", "a |a a"),
        ("|a a a", ":s/a/b/gc\ny\u{1b}x", "| a a"),
        ("|xa\nb\nxa", ":g/x/s/a/c/c\nyy", "xc\nb\n|xc"),
        ("|x\nx\nx", ":g/x/s/x/y/c2\na", "y\ny\n|y"),
        ("|a\na\na\na", ":s/a/b/ 3\n", "b\nb\n|b\na"),
        ("|a\na\na\na", ":1,2s/a/b/g2\n", "a\nb\n|b\na"),
    ]);
}

#[test]
fn places_follow_their_lines_through_a_substitution() {
    check(&[
        (
            "a,b\nc,d\n|ef,g",
            "lmb1G:%s/,/\\r/g\n`b",
            "a\nb\nc\nd\ne|f\ng",
        ),
        (
            "a,b\nc,|d\nef,g",
            "ma:%s/,/\\r/gc\na`a",
            "a\nb\nc\n|d\nef\ng",
        ),
        ("abcdef|Z\nnext", "ma:%s/abcdef/x/\n`a", "x|Z\nnext"),
        ("|x\nx\nabc", "Gllma1G:%s/x/yy/\n`a", "yy\nyy\nab|c"),
        ("|a\nb\nc", "jmajmb:delmarks a\n1G'a", "|a\nb\nc"),
        ("|a\nb\nc", "jmajmb:delm a-b\n1G'b", "|a\nb\nc"),
        ("|a\nb\nc", "jmajmb:delm a\n1G'b", "a\nb\n|c"),
    ]);
}

#[test]
fn typing_over_what_is_there() {
    check(&[
        ("|abcd", "Rxy\u{1b}", "x|ycd"),
        ("ab|c", "Rxyz\u{1b}", "abxy|z"),
        ("|abcd", "Rxy\u{8}\u{1b}", "|xbcd"),
        ("|abcd", "Rxy\u{8}\u{8}\u{8}z\u{1b}", "|zbcd"),
        ("|abcd", "Rxy\u{1b}l.", "xyx|y"),
        ("|abcd", "Rxy\u{1b}u", "|abcd"),
        ("|a\nb", "Rxy\nz\u{1b}", "xy\n|z\nb"),
        ("|abcd", "ix\u{f727}y\u{f727}z\u{1b}", "xy|zbcd"),
        ("|abcd\nabcd", "Rx\u{f727}y\u{1b}j0.", "xybcd\n|yabcd"),
        ("|日本", "Ra\u{1b}", "|a本"),
        ("|abcd", "R\u{f}lX\u{1b}", "a|Xcd"),
        ("|abcdef", "R\u{f703}X\u{1b}l.", "aX|Xdef"),
        ("foo\n|abc", "Rx\u{15}\u{8}\u{1b}", "foo\n|abc"),
        ("|abcd\nefgh", "Rxy\u{15}Y\u{1b}j0.", "Ybcd\n|Yfgh"),
        ("|abcdef", "Rx\ny\u{1b}", "x\n|ycdef"),
        ("|abcdef\nghij", "Rx\ny\u{1b}jh.", "x\nycdef\nx\n|yij"),
        ("  a|b", "gIx\u{1b}", "|x  ab"),
    ]);
    let mut editor = editor("|ab");
    editor.keys("R");
    assert_eq!(editor.vim.mode(&editor.edit), "REPLACE");
    editor.keys("\u{1b}i");
    assert_eq!(editor.vim.mode(&editor.edit), "INSERT");
    editor.keys("\u{1b}R");
    editor.commit("あ");
    assert_eq!(editor.shown(), "あ|b");
    editor.keys("x\u{8}\u{8}");
    assert_eq!(editor.shown(), "|ab");
    editor.keys("\u{1b}/");
    editor.paste("x");
    editor.keys("\u{1b}Rx\u{1b}");
    assert_eq!(editor.shown(), "|xb");
    // An input method types where the arrows went.
    for (keys, once, again) in [("R", "aあcd", "aああd"), ("i", "aあbcd", "aああbcd")] {
        let mut editor = self::editor("|abcd");
        editor.keys(keys).keys("\u{f703}");
        editor.commit("あ");
        editor.keys("\u{1b}");
        assert_eq!(editor.edit.text, once);
        editor.keys("l.");
        assert_eq!(editor.edit.text, again);
    }
    // What is selected makes room enough.
    let mut editor = self::editor("|abcd");
    editor.keys("yyR");
    editor.edit.set_selection(0, 1);
    editor.paste("X");
    assert_eq!(editor.edit.text, "Xbcd");
    editor.edit.set_selection(1, 2);
    editor.keys("\u{12}0");
    assert_eq!(editor.edit.text, "Xabcd\ncd");
    let mut editor = self::editor("p|abcd");
    editor.keys("Rxy");
    editor.edit.set_selection(3, 1);
    editor.paste("Z");
    editor.keys("\u{8}\u{8}");
    assert_eq!(editor.edit.text, "pZcd");
    // A paste, and what comes back of it, does so too.
    let mut editor = self::editor("|abc\ndef\nghi");
    editor.keys("qaR");
    editor.paste("XY");
    editor.commit("あ");
    editor.keys("\u{1b}q");
    assert_eq!(editor.edit.text, "XYあ\ndef\nghi");
    editor.keys("j0.");
    assert_eq!(editor.edit.text, "XYあ\nXYあ\nghi");
    editor.keys("j0@a");
    assert_eq!(editor.edit.text, "XYあ\nXYあ\nXYあ");
    editor.keys("0v$yR\u{12}0\u{1b}");
    assert_eq!(editor.edit.text, "XYあ\nXYあ\nXYあ");
}

#[test]
fn keys_of_the_insert_mode() {
    check(&[
        ("|foo bar", "yiwea \u{12}0\u{1b}", "foo fo|o bar"),
        ("|a\nb", "yyji\u{12}\"\u{1b}", "a\na\n|b"),
        ("ab|c", "a de\u{15}x\u{1b}", "|x"),
        ("|a b", "i\u{f}$x\u{1b}", "a b|x"),
        ("a|b", "a\u{f}0x\u{1b}", "|xab"),
        ("a|b", "a\u{f}u\u{1b}", "a|b"),
        ("a b|c", "ad\u{f}dbx\u{1b}", "a |xd"),
        ("|foo bar", "i\u{f}:normal 0dw\nx\u{1b}", "|xbar"),
        ("|foo bar", "qadwiy\u{1b}qi\u{f}@ax\u{1b}", "|xy"),
        ("|a", "A\u{f}0X\u{1b}", "|Xa"),
        ("|a\nhello", "$A\u{f}ddX\u{1b}", "|Xhello"),
        ("|a\nhello", "A\u{f}ddX\u{1b}", "|Xhello"),
        ("|a", "i\u{f}ix\u{1b}", "|xa"),
        ("|  a", "A\u{4}\u{1b}", "|a"),
        ("|  foo", "i\u{4}x\u{1b}", "|xfoo"),
        ("  foo\n  b|ar", "kA;\u{4}\u{1b}j.", "foo;\n  bar|;"),
        ("  |", "a\u{4}x\u{1b}", "|x"),
    ]);
    if cfg!(target_os = "macos") {
        check(&[
            ("foo ba|r", "a baz\u{17}\u{17}x\u{1b}", "foo |x"),
            ("a\n|b", "i\u{17}x\u{1b}", "a|xb"),
            ("|a", "A\u{14}\u{1b}", "  |a"),
            ("|abc\ndef", "Rx\u{14}\u{1b}j0.", "  xbc\n|xef"),
            ("|foo\nbar", "A\u{14}!\u{1b}j.", "  foo!\nbar|!"),
            ("|foo", "o\u{14}\u{1b}", "foo\n | "),
            ("|", "i\u{14}\u{14}x\u{1b}", "    |x"),
        ]);
    }
    let mut editor = editor("|ab");
    editor.keys("i\u{12}");
    let plus = editor.press(Key::Text("+".into()), Mods::default());
    assert_eq!(plus.ask, Some(Ask::Clipboard));
    assert!(editor.answer(Answer::Text("xy".into())).edited);
    editor.keys("z\u{f}\"+p");
    editor.answer(Answer::Text(String::new()));
    editor.keys("\u{1b}");
    assert_eq!(editor.shown(), "xy|zab");
}

#[test]
fn numbers_and_reformatting() {
    if cfg!(target_os = "macos") {
        check(&[
            ("|a 9;", "\u{1}", "a 1|0;"),
            ("|a 9;", "5\u{18}.", "a -|1;"),
            ("|0xff", "\u{1}", "0x10|0"),
            ("|a", "\u{1}", "|a"),
        ]);
    }
    let words = |count: usize| vec!["word"; count].join(" ");
    let deep = format!("|{}a b", " ".repeat(90));
    let long = format!("|{}", words(20));
    let broken = format!("{}\n|{}", words(16), words(4));
    let kept = format!("|{}\n{}", words(16), words(4));
    check(&[
        ("|ab\ncd\n\ne", "gqip", "|ab cd\n\ne"),
        ("|ab\ncd", "gqj", "|ab cd"),
        (&long, "gqq", &broken),
        (&long, "gwgw", &kept),
        (&deep, "gqq", &deep),
        ("|Hello", "g?w", "|Uryyb"),
        ("|ab", "g??", "|no"),
        ("|ab", "g?g?", "|no"),
        ("|foo\n\n    bar", "yyj]p", "foo\n\n|foo\n    bar"),
        ("|a\n    b", "yyj]p", "a\n    b\n    |a"),
        ("|a\n    b", "yyj[p", "a\n    |a\n    b"),
    ]);
}

#[test]
fn matches_as_text() {
    check(&[
        ("|foo bar foo", "*gnd", "foo bar| "),
        ("|a foo b foo", "/foo\ncgnx\u{1b}.", "a x b |x"),
        ("|foo a foo", "/foo\n0dgn", "| a foo"),
        ("|foo bar foo a", "/foo\n0gngnd", "| a"),
        ("foo bar fo|o a", "?foo\ngnhgnd", "| a"),
        ("|foob foo", "g*", "|foob foo"),
        ("|foo afoob", "g*", "foo a|foob"),
        ("|foo afoob", "*", "|foo afoob"),
        ("|foo afoob foo", "g#", "foo afoob |foo"),
    ]);
}

#[test]
fn moves_between_symbols() {
    check(&[
        ("f(a, |b(c))", "])", "f(a, b(c)|)"),
        ("f(a, |b(c))", "[(", "f|(a, b(c))"),
        ("{ {a} |b }", "]}", "{ {a} b |}"),
        ("|a\n{\n}\n{\n}", "2]]", "a\n{\n}\n|{\n}"),
        ("a\n{\n}\n|b", "[[", "a\n|{\n}\nb"),
        ("|a /* b */ c", "]*", "a /* b *|/ c"),
        ("a /* b */ |c", "[/", "a |/* b */ c"),
        ("#if a\n|b\n#else\n#endif", "]#", "#if a\nb\n|#else\n#endif"),
        ("|a\nb\n  c", "jmajmb1G2]'", "a\nb\n  |c"),
        ("|a\nb\n  c", "jmajmb1G2]`['", "a\n|b\n  c"),
        ("ab|c\n d", "z.", "|abc\n d"),
    ]);
}

#[test]
fn what_was_typed_before_comes_back() {
    let mut editor = editor("|foo bar baz");
    editor.keys("/ba\n/foo\n/baz\n/b\u{f700}");
    assert_eq!(editor.vim.prompt(), Some("/baz"));
    editor.keys("\u{f700}");
    assert_eq!(editor.vim.prompt(), Some("/ba"));
    editor.keys("\u{f701}\u{f701}");
    assert_eq!(editor.vim.prompt(), Some("/b"));
    let text = &editor.edit.text;
    assert_eq!(editor.vim.matches(&editor.memory, text), [4..5, 8..9]);
    editor.keys("\u{15}\u{f700}\u{f700}\n");
    assert_eq!(editor.shown(), "|foo bar baz");
    editor.keys(":s/foo/x/\n:\u{f700}");
    assert_eq!(editor.vim.prompt(), Some(":s/foo/x/"));
    editor.keys("\u{1b}");
    assert_eq!(editor.vim.prompt(), None);
}

#[test]
fn the_edges_of_a_row_are_asked_for() {
    let mut editor = editor("ab|cdef");
    editor.keys("g");
    let end = editor.press(Key::Text("$".into()), Mods::default());
    assert_eq!(end.ask, Some(Ask::Edge(true)));
    editor.answer(Answer::Place(3));
    assert_eq!(editor.shown(), "abc|def");
    editor.keys("dg");
    let start = editor.press(Key::Text("0".into()), Mods::default());
    assert_eq!(start.ask, Some(Ask::Edge(false)));
    editor.answer(Answer::Place(1));
    assert_eq!(editor.shown(), "a|def");
}
