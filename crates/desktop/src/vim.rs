//! Vim key bindings of the file editor (upstream `@replit/codemirror-vim`).
//!
//! [`Vim`] keeps the mode of one file and turns keys into edits of its `TextEdit`. The keys of an
//! unfinished command are kept as they were typed and parsed again with each new one.
use regex::{Regex, RegexBuilder};
use rune::{Key, KeyEvent, TextEdit};
use std::{
    cell::RefCell, collections::HashMap, iter::Peekable, ops::Range, str::Chars, sync::LazyLock,
};
use unicode_width::UnicodeWidthChar;

mod block;
mod ex;
mod format;
mod insert;
mod places;
mod symbols;

use ex::Confirm;
use places::{Places, Visual, changed};

#[cfg(test)]
#[path = "vim_tests.rs"]
mod tests;

const BACKSPACE: char = '\u{8}';
const ESCAPE: char = '\u{1b}';
// Keys that type nothing, by the private characters AppKit gives them.
const UP: char = '\u{f700}';
const DOWN: char = '\u{f701}';
const LEFT: char = '\u{f702}';
const RIGHT: char = '\u{f703}';
const DELETE: char = '\u{f728}';
const INSERT: char = '\u{f727}';
const HOME: char = '\u{f729}';
const END: char = '\u{f72b}';

/// The control character of Ctrl and a letter.
const fn ctrl(c: char) -> char {
    (c as u8 & 0x1f) as char
}
const CTRL_A: char = ctrl('a');
const CTRL_B: char = ctrl('b');
const CTRL_D: char = ctrl('d');
const CTRL_E: char = ctrl('e');
const CTRL_F: char = ctrl('f');
const CTRL_I: char = ctrl('i');
const CTRL_N: char = ctrl('n');
const CTRL_O: char = ctrl('o');
const CTRL_P: char = ctrl('p');
const CTRL_Q: char = ctrl('q');
const CTRL_R: char = ctrl('r');
const CTRL_T: char = ctrl('t');
const CTRL_U: char = ctrl('u');
const CTRL_V: char = ctrl('v');
const CTRL_W: char = ctrl('w');
const CTRL_X: char = ctrl('x');
const CTRL_Y: char = ctrl('y');

/// What one level of `>` adds, as CodeMirror's default `indentUnit`.
const INDENT: &str = "  ";

/// The key as the bindings read it; `None` when it is not theirs.
fn input(event: &KeyEvent) -> Option<char> {
    let mods = event.mods;
    let mac = cfg!(target_os = "macos");
    if mods.logo || (mac && mods.cmd) {
        return None;
    }
    if mods.ctrl && !mods.alt {
        let c = match &event.key {
            Key::Text(text) => text.chars().next()?.to_ascii_lowercase(),
            Key::Command(c) => *c,
            _ => return None,
        };
        return match c {
            '[' => Some(ESCAPE),
            // Elsewhere it copies.
            'c' if mac => Some(ESCAPE),
            // Elsewhere these select everything, cut, paste and open or close tabs.
            'a' | 'n' | 'p' | 't' | 'v' | 'w' | 'x' if mac => Some(ctrl(c)),
            'b' | 'd' | 'e' | 'f' | 'i' | 'o' | 'q' | 'r' | 'u' | 'y' => Some(ctrl(c)),
            _ => None,
        };
    }
    if let Key::Text(text) = &event.key {
        // Option types on macOS, and AltGr (Ctrl+Alt) elsewhere.
        return (mac || mods.ctrl == mods.alt)
            .then(|| text.chars().next())
            .flatten();
    }
    // Shift and an arrow select, but Shift does not turn a command into typing.
    let edits = matches!(
        event.key,
        Key::Escape | Key::Enter | Key::Backspace | Key::Delete
    );
    if mods.cmd || mods.ctrl || mods.alt || (mods.shift && !edits) {
        return None;
    }
    Some(match event.key {
        Key::Escape => ESCAPE,
        Key::Enter => '\n',
        Key::Backspace => BACKSPACE,
        Key::Delete => DELETE,
        Key::Left => LEFT,
        Key::Right => RIGHT,
        Key::Up => UP,
        Key::Down => DOWN,
        Key::Home => HOME,
        Key::End => END,
        Key::PageUp => CTRL_B,
        Key::PageDown => CTRL_F,
        Key::Insert => INSERT,
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Mode {
    #[default]
    Normal,
    Insert,
    Visual,
    VisualLine,
    VisualBlock,
}

impl Mode {
    fn visual(self) -> bool {
        matches!(self, Self::Visual | Self::VisualLine | Self::VisualBlock)
    }
}

/// Where a command puts the line of the cursor in the viewport.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Place {
    Top,
    Center,
    Bottom,
}

/// What a key did.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Outcome {
    /// The key is not left to the editor.
    pub(crate) consumed: bool,
    pub(crate) edited: bool,
    pub(crate) place: Option<Place>,
    /// What [`Vim::answer`] is to be told.
    pub(crate) ask: Option<Ask>,
    /// What goes to the clipboard.
    pub(crate) copy: Option<String>,
    pub(crate) save: bool,
}

/// What a command needs to know of the screen or the system.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Ask {
    /// The place so many rows below the cursor as the lines wrap, or above when negative.
    Rows(isize),
    /// The place in the row that is so many from the edge of the viewport.
    Row(Place, usize),
    /// The start of the row, or its end.
    Edge(bool),
    /// Scrolls so many rows down, or up when negative. The answer is the place that keeps the
    /// cursor in the viewport, if it has to move.
    Scroll(isize),
    Clipboard,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Answer {
    Place(usize),
    Text(String),
}

/// What there is to say about the last command.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Notice {
    NotFound(String),
    Unknown(String),
    /// Whether to put this in place of the match the cursor is at.
    Replace(String),
}

/// What the files share, as upstream's editors do.
#[derive(Default)]
pub(crate) struct Memory {
    registers: HashMap<char, Register>,
    find: Option<Find>,
    search: Option<Search>,
    /// How many patterns were searched for.
    searches: usize,
    /// The matches of `search` are marked.
    highlight: bool,
    /// The last command after `:`.
    ex: Option<String>,
    /// What was searched for and the commands after `:`.
    history: [Vec<String>; 2],
    macros: HashMap<char, Vec<Step>>,
    /// The macro that is being recorded.
    recording: Option<(char, Vec<Step>)>,
    /// The macros that run, and the last one that ran.
    playing: Vec<char>,
    played: Option<char>,
}

impl Memory {
    pub(crate) fn recording(&self) -> Option<char> {
        self.recording.as_ref().map(|(name, _)| *name)
    }

    fn look_for(&mut self, regex: Regex, back: bool) {
        self.search = Some(Search { regex, back });
        self.searches += 1;
        self.highlight = true;
    }

    fn record(&mut self, step: Step) {
        if let Some((_, steps)) = &mut self.recording
            && self.playing.is_empty()
        {
            steps.push(step);
        }
    }
}

/// What a macro does again.
#[derive(Clone)]
enum Step {
    Key(KeyEvent),
    /// Pasted, or typed with an input method.
    Text(String),
}

#[derive(Clone)]
struct Register {
    /// Lines end with a newline.
    text: String,
    lines: bool,
    /// The lines are the rows of a block.
    block: bool,
}

/// Whether `"` and `name` choose a register.
fn names_register(name: char) -> bool {
    name.is_ascii_alphanumeric() || matches!(name, '"' | '-' | '_' | '+' | '*')
}

fn is_clipboard(register: Option<char>) -> bool {
    matches!(register, Some('+' | '*'))
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Find {
    to: char,
    till: bool,
    back: bool,
}

#[derive(Clone)]
struct Search {
    regex: Regex,
    back: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum WordTo {
    Next,
    End,
    Back,
    BackEnd,
}

#[derive(Clone, Debug, PartialEq)]
enum Motion {
    Left,
    Right,
    /// Lines down, or up when negative, in the same column or to the first character.
    Lines(isize, bool),
    /// The first character `count - 1` lines down.
    FirstNonBlank,
    LineStart,
    LineEnd,
    Column,
    /// `gg`, or `G`, which goes to the last line without a count.
    Line(bool),
    Word(WordTo, bool),
    Find(Find),
    FindAgain(bool),
    Pair,
    Paragraph(bool),
    Sentence(bool),
    /// Half pages, down unless negative.
    Page(isize),
    /// Down, or up when negative, as the lines wrap.
    Rows(isize),
    /// The start of the row, or its end.
    Edge(bool),
    /// The top, the middle or the bottom of the viewport.
    Screen(Place),
    /// The mark, or its line.
    Mark(char, bool),
    /// The next mark, or the one before when not `true`, and whether to its line.
    NextMark(bool, bool),
    /// The next of such symbols, or the one before.
    Symbol(char, bool),
    Search(String, bool),
    SearchAgain(bool),
    /// The word under the cursor, back when the first is, and as a whole word when the second is.
    SearchWord(bool, bool),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Object {
    Word(bool),
    Quote(char),
    Block(char, char),
    Paragraph,
    Tag,
}

#[derive(Clone, Debug, PartialEq)]
enum Target {
    Motion(Motion),
    /// The line of the cursor and `count - 1` more.
    Lines,
    /// The object, with what surrounds it.
    Object(Object, bool),
    /// The visual selection, as lines or as it is.
    Selection(bool),
    /// The match under the cursor or the next one, or the one before.
    Match(bool),
    /// The lines of the visual selection, from the block's first column on.
    Rest,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Operator {
    Delete,
    Change,
    Yank,
    Indent,
    Outdent,
    Lower,
    Upper,
    Toggle,
    Rot13,
    /// Breaks long lines and joins short ones, and leaves the cursor where it is when `true`.
    Wrap(bool),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum InsertAt {
    Cursor,
    After,
    LineStart,
    /// Before the indentation.
    Column,
    LineEnd,
    LineBelow,
    LineAbove,
    /// Beside the visual selection.
    Start,
    End,
    /// Where typing ended.
    Last,
    /// At the cursor, over what is there.
    Over,
}

#[derive(Clone, Debug, PartialEq)]
enum Command {
    Move(Motion),
    Operate(Operator, Target),
    Insert(InsertAt),
    Replace(char),
    /// `~`, which moves on.
    Toggle,
    /// `p`, or `P`, and whether it is indented as the line of the cursor.
    Paste(bool, bool),
    /// Adds to the number at the cursor.
    Add(i64),
    /// `J`, or `gJ`, which leaves the space between the lines as it is.
    Join(bool),
    Undo,
    Redo,
    Repeat,
    /// `v`, `V` or `Ctrl-v`.
    Visual(Mode),
    /// `gv`
    Reselect,
    Select(Object, bool),
    /// `o`, or `O`, which stays on the line in a block.
    SwapEnds(bool),
    /// And whether the cursor goes to the first character of its line.
    Place(Place, bool),
    Scroll(isize),
    /// Selects the match under the cursor or the next one, or the one before.
    SelectMatch(bool),
    /// Types a register.
    Type,
    Mark(char),
    /// Through the places jumped from.
    Jump(isize),
    Record(char),
    Play(char),
    Ex(String),
}

/// A command as it was typed.
#[derive(Clone, Debug)]
struct Typed {
    register: Option<char>,
    count: Option<usize>,
    command: Command,
}

/// The size of a visual selection, for a command on it to be repeated elsewhere.
#[derive(Clone, Copy)]
struct Span {
    lines: usize,
    /// Characters on the last line, or on each of a block; `None` for all to their ends.
    chars: Option<usize>,
    block: bool,
}

#[derive(Clone)]
struct Repeat {
    command: Command,
    count: Option<usize>,
    register: Option<char>,
    span: Option<Span>,
    /// What was typed in the insert mode the command began, after deleting so many characters
    /// before it.
    typed: String,
    deleted: usize,
    /// What went after the caret as it was typed.
    after: String,
}

/// Where typing goes on after the command that follows `Ctrl-o`.
struct Once {
    /// It was at the end of a line.
    last: bool,
    text: String,
    at: usize,
    over: bool,
}

/// The text an operator works on.
struct Area {
    range: Range<usize>,
    lines: bool,
    /// Where a yank leaves the cursor.
    start: usize,
}

struct Insert {
    /// Where typing began, and how much text follows it.
    at: usize,
    tail: usize,
    /// The line before that place.
    head: String,
    count: usize,
    /// The text, the cursor and the number of undo steps before the command.
    before: (String, usize, usize),
    /// The line began with a copied indentation.
    indented: bool,
    /// What went after the caret as it was typed: the rest of a pair of brackets that was split.
    after: String,
    /// The other rows of a block: how much text follows them, and the spaces they lack.
    rows: Vec<(usize, usize)>,
}

#[derive(Default)]
pub(crate) struct Vim {
    /// The language of the file, which says how a macro indents.
    pub(crate) language: Option<&'static str>,
    mode: Mode,
    /// The visual selection's first character and the one under the cursor.
    anchor: usize,
    cursor: usize,
    /// The editor's selection as the bindings left it.
    seen: (usize, usize),
    /// The keys of an unfinished command.
    keys: String,
    /// Where the search pattern being typed starts in `keys`.
    prompt: Option<usize>,
    /// The column vertical moves return to.
    column: Option<usize>,
    /// How wide the block of a repeated command is, whatever the last line reaches.
    width: Option<usize>,
    insert: Option<Insert>,
    /// [`Insert::before`] of a command that may begin the insert mode.
    before: Option<(String, usize, usize)>,
    repeat: Option<Repeat>,
    /// The editor as the last key left it, with its history.
    left: Option<TextEdit>,
    places: Places,
    /// The register of the command that runs.
    register: Option<char>,
    notice: Option<Notice>,
    /// The command that waits for an answer, and the answer when it runs.
    waiting: Option<Typed>,
    answer: Option<Answer>,
    /// What the command that runs asks for besides editing.
    copied: Option<String>,
    save: bool,
    /// The replace mode, and what each character typed in it replaced.
    over: bool,
    replaced: Vec<String>,
    /// The insert mode waits for one command.
    once: Option<Once>,
    /// `:s` asks about each match.
    confirm: Option<Confirm>,
    /// What was typed of the line that the arrows complete, and which one shows.
    recalled: Option<(String, usize)>,
    /// The next change is the key's that was left to the editor.
    passed: bool,
    /// The next change is one of a paste.
    pasted: bool,
    /// Which search it was, the text and where the pattern is in it.
    found: RefCell<(String, String, Vec<Range<usize>>)>,
}

enum Stop {
    /// Another key is needed.
    More,
    /// The rest is a search pattern or a command after `:`.
    Line,
    Invalid,
}

type Parse<T> = Result<T, Stop>;

struct Keys<'a>(Peekable<Chars<'a>>);

impl Keys<'_> {
    fn next(&mut self) -> Parse<char> {
        self.0.next().ok_or(Stop::More)
    }

    /// A character given as an argument.
    fn literal(&mut self) -> Parse<char> {
        match self.next()? {
            c if (c.is_control() && c != '\t') || named(c) => Err(Stop::Invalid),
            c => Ok(c),
        }
    }

    fn count(&mut self) -> Option<usize> {
        let mut count = None;
        while let Some(digit) = self.0.peek().and_then(|c| c.to_digit(10)) {
            if count.is_none() && digit == 0 {
                break;
            }
            // Far beyond any file that opens, and small enough to add to.
            count = Some((count.unwrap_or(0) * 10 + digit as usize).min(1 << 24));
            self.0.next();
        }
        count
    }

    /// A line that Enter ends.
    fn line(&mut self) -> Parse<String> {
        let mut line = String::new();
        loop {
            match self.0.next() {
                Some('\n') => return Ok(line),
                Some(c) => line.push(c),
                None => return Err(Stop::Line),
            }
        }
    }

    fn motion(&mut self, c: char) -> Parse<Motion> {
        use Motion::*;
        let find = |to, till, back| Find(self::Find { to, till, back });
        Ok(match c {
            'h' | LEFT | BACKSPACE => Left,
            'l' | RIGHT | ' ' => Right,
            'j' | DOWN | CTRL_N => Lines(1, false),
            'k' | UP | CTRL_P => Lines(-1, false),
            '+' | '\n' => Lines(1, true),
            '-' => Lines(-1, true),
            '_' => FirstNonBlank,
            '0' | HOME => LineStart,
            // On the same line, whatever the count.
            '^' => Lines(0, true),
            '$' | END => LineEnd,
            '|' => Column,
            'G' => Line(true),
            'w' | 'W' => Word(WordTo::Next, c == 'W'),
            'e' | 'E' => Word(WordTo::End, c == 'E'),
            'b' | 'B' => Word(WordTo::Back, c == 'B'),
            'g' => match self.next()? {
                'g' => Line(false),
                'e' => Word(WordTo::BackEnd, false),
                'E' => Word(WordTo::BackEnd, true),
                'j' | DOWN => Rows(1),
                'k' | UP => Rows(-1),
                '0' | '^' | HOME => Edge(false),
                '$' | END => Edge(true),
                c @ ('*' | '#') => SearchWord(c == '#', false),
                _ => return Err(Stop::Invalid),
            },
            'f' => find(self.literal()?, false, false),
            'F' => find(self.literal()?, false, true),
            't' => find(self.literal()?, true, false),
            'T' => find(self.literal()?, true, true),
            ';' => FindAgain(false),
            ',' => FindAgain(true),
            '%' => Pair,
            '}' => Paragraph(false),
            '{' => Paragraph(true),
            ')' => Sentence(false),
            '(' => Sentence(true),
            'H' => Screen(Place::Top),
            'M' => Screen(Place::Center),
            'L' => Screen(Place::Bottom),
            '\'' | '`' => Mark(self.literal()?, c == '\''),
            CTRL_D => Page(1),
            CTRL_U => Page(-1),
            CTRL_F => Page(2),
            CTRL_B => Page(-2),
            'n' => SearchAgain(false),
            'N' => SearchAgain(true),
            '*' | '#' => SearchWord(c == '#', true),
            ']' | '[' => match self.next()? {
                to @ ('\'' | '`') => NextMark(c == ']', to == '\''),
                to if symbols::is_symbol(to) => Symbol(to, c == ']'),
                _ => return Err(Stop::Invalid),
            },
            '/' | '?' => Search(self.line()?, c == '?'),
            _ => return Err(Stop::Invalid),
        })
    }

    fn object(&mut self) -> Parse<Object> {
        Ok(match self.next()? {
            c @ ('w' | 'W') => Object::Word(c == 'W'),
            c @ ('"' | '\'' | '`') => Object::Quote(c),
            '(' | ')' | 'b' => Object::Block('(', ')'),
            '[' | ']' => Object::Block('[', ']'),
            '{' | '}' | 'B' => Object::Block('{', '}'),
            '<' | '>' => Object::Block('<', '>'),
            'p' => Object::Paragraph,
            't' => Object::Tag,
            _ => return Err(Stop::Invalid),
        })
    }

    fn target(&mut self, op: Operator, key: char, count: &mut Option<usize>) -> Parse<Target> {
        if let Some(more) = self.count() {
            *count = Some(count.unwrap_or(1).saturating_mul(more).min(1 << 24));
        }
        let c = self.next()?;
        Ok(match c {
            'i' | 'a' => Target::Object(self.object()?, c == 'a'),
            _ if c == key => Target::Lines,
            // `gUgU`, as well as `gUU`.
            'g' if of_two_keys(op) && self.0.peek() == Some(&key) => Target::Lines,
            'g' if matches!(self.0.peek(), Some('n' | 'N')) => Target::Match(self.next()? == 'N'),
            _ => Target::Motion(self.motion(c)?),
        })
    }
}

/// Whether the operator begins with `g`.
fn of_two_keys(op: Operator) -> bool {
    use Operator::*;
    matches!(op, Lower | Upper | Toggle | Rot13 | Wrap(_))
}

fn named(c: char) -> bool {
    ('\u{f700}'..='\u{f8ff}').contains(&c)
}

fn parse(keys: &str, visual: bool) -> Parse<Typed> {
    let mut keys = Keys(keys.chars().peekable());
    let mut count = keys.count();
    let mut register = None;
    while keys.0.next_if_eq(&'"').is_some() {
        register = Some(keys.next()?).filter(|name| names_register(*name));
        if register.is_none() {
            return Err(Stop::Invalid);
        }
        count = keys.count().or(count);
    }
    let command = keys.command(&mut count, visual)?;
    Ok(Typed {
        register,
        count,
        command,
    })
}

impl Keys<'_> {
    fn command(&mut self, count: &mut Option<usize>, visual: bool) -> Parse<Command> {
        use Command::*;
        let keys = self;
        let c = keys.next()?;
        let operator = match c {
            'd' => Some(Operator::Delete),
            'c' => Some(Operator::Change),
            'y' => Some(Operator::Yank),
            '>' => Some(Operator::Indent),
            '<' => Some(Operator::Outdent),
            'g' => match keys.0.peek() {
                Some('u') => Some(Operator::Lower),
                Some('U') => Some(Operator::Upper),
                Some('~') => Some(Operator::Toggle),
                Some('?') => Some(Operator::Rot13),
                Some('q') => Some(Operator::Wrap(false)),
                Some('w') => Some(Operator::Wrap(true)),
                _ => None,
            },
            _ => None,
        };
        if let Some(op) = operator {
            let key = if c == 'g' { keys.next()? } else { c };
            let target = if visual {
                Target::Selection(false)
            } else {
                keys.target(op, key, count)?
            };
            return Ok(Operate(op, target));
        }
        let operate = |op, motion| Operate(op, Target::Motion(motion));
        let selection = |op, lines| Operate(op, Target::Selection(lines));
        let command = match c {
            'z' => match keys.next()? {
                c @ ('z' | '.') => Place(self::Place::Center, c == '.'),
                c @ ('t' | '\n') => Place(self::Place::Top, c == '\n'),
                c @ ('b' | '-') => Place(self::Place::Bottom, c == '-'),
                _ => return Err(Stop::Invalid),
            },
            'r' => match keys.0.peek() {
                Some('\n') => Replace('\n'),
                _ => Replace(keys.literal()?),
            },
            'v' => Visual(Mode::Visual),
            'V' => Visual(Mode::VisualLine),
            CTRL_V | CTRL_Q => Visual(Mode::VisualBlock),
            'J' => Join(true),
            'p' | 'P' => Paste(c == 'P', false),
            '[' | ']' if keys.0.next_if_eq(&'p').is_some() => Paste(c == '[', true),
            'm' => Mark(keys.literal()?),
            'q' => Record(keys.literal()?),
            '@' => Play(keys.literal()?),
            ':' => Ex(keys.line()?),
            CTRL_E => Scroll(1),
            CTRL_Y => Scroll(-1),
            'g' if keys.0.next_if_eq(&'J').is_some() => Join(false),
            'g' if keys.0.next_if_eq(&'v').is_some() => Reselect,
            'g' if matches!(keys.0.peek(), Some('n' | 'N')) => SelectMatch(keys.next()? == 'N'),
            _ if visual => match c {
                'x' | DELETE => selection(Operator::Delete, false),
                'X' => selection(Operator::Delete, true),
                'D' => Operate(Operator::Delete, Target::Rest),
                's' => selection(Operator::Change, false),
                'S' | 'R' => selection(Operator::Change, true),
                'C' => Operate(Operator::Change, Target::Rest),
                'Y' => selection(Operator::Yank, true),
                'u' => selection(Operator::Lower, false),
                'U' => selection(Operator::Upper, false),
                '~' => selection(Operator::Toggle, false),
                'o' | 'O' => SwapEnds(c == 'O'),
                'I' => Insert(InsertAt::Start),
                'A' => Insert(InsertAt::End),
                'i' | 'a' => Select(keys.object()?, c == 'a'),
                _ => Move(keys.motion(c)?),
            },
            'x' | DELETE => operate(Operator::Delete, Motion::Right),
            'X' => operate(Operator::Delete, Motion::Left),
            'D' => operate(Operator::Delete, Motion::LineEnd),
            'C' => operate(Operator::Change, Motion::LineEnd),
            's' => operate(Operator::Change, Motion::Right),
            'S' => Operate(Operator::Change, Target::Lines),
            'Y' => Operate(Operator::Yank, Target::Lines),
            'g' if keys.0.next_if_eq(&'i').is_some() => Insert(InsertAt::Last),
            'g' if keys.0.next_if_eq(&'I').is_some() => Insert(InsertAt::Column),
            'R' => Insert(InsertAt::Over),
            CTRL_A => Add(1),
            CTRL_X => Add(-1),
            CTRL_O => Jump(-1),
            CTRL_I => Jump(1),
            'i' | INSERT => Insert(InsertAt::Cursor),
            'a' => Insert(InsertAt::After),
            'I' => Insert(InsertAt::LineStart),
            'A' => Insert(InsertAt::LineEnd),
            'o' => Insert(InsertAt::LineBelow),
            'O' => Insert(InsertAt::LineAbove),
            '~' => Toggle,
            'u' => Undo,
            CTRL_R => Redo,
            '.' => Repeat,
            _ => Move(keys.motion(c)?),
        };
        Ok(command)
    }
}

// Positions in the text, whose line breaks are all `\n`.

fn next(text: &str, at: usize) -> usize {
    let mut chars = text[at..].char_indices().peekable();
    match chars.next() {
        None => return at,
        Some((_, '\n')) => return at + 1,
        Some(_) => {}
    }
    // What combines with a character stays with it.
    while let Some((offset, c)) = chars.next() {
        if c.width() != Some(0) {
            return at + offset;
        }
        if c == '\u{200d}' && chars.peek().is_some_and(|(_, c)| !c.is_control()) {
            chars.next();
        }
    }
    text.len()
}

fn prev(text: &str, at: usize) -> usize {
    let mut chars = text[..at].char_indices().rev().peekable();
    while let Some((offset, c)) = chars.next() {
        let before = chars.peek().map(|(_, c)| *c);
        let combines = c.width() == Some(0) || before == Some('\u{200d}');
        if !combines || c == '\n' || before == Some('\n') {
            return offset;
        }
    }
    0
}

fn char_at(text: &str, at: usize) -> Option<char> {
    text[at..].chars().next()
}

fn line_start(text: &str, at: usize) -> usize {
    text[..at].rfind('\n').map_or(0, |newline| newline + 1)
}

/// The end of the line, before its break.
fn line_end(text: &str, at: usize) -> usize {
    text[at..]
        .find('\n')
        .map_or(text.len(), |newline| at + newline)
}

/// The start of the line after; `None` on the last.
fn next_line(text: &str, at: usize) -> Option<usize> {
    text[at..].find('\n').map(|newline| at + newline + 1)
}

fn first_non_blank(text: &str, at: usize) -> usize {
    let line = line_start(text, at)..line_end(text, at);
    let indent = indentation(&text[line.clone()]);
    line.start + indent
}

fn indentation(line: &str) -> usize {
    line.find(|c: char| !c.is_whitespace())
        .unwrap_or(line.len())
}

fn blank(text: &str, at: usize) -> bool {
    line_start(text, at) == line_end(text, at)
}

/// Normal mode's cursor is on a character: past the last one only where the line is empty.
fn clamp(text: &str, at: usize) -> usize {
    let at = text.floor_char_boundary(at);
    let end = line_end(text, at);
    if at < end {
        at
    } else {
        prev(text, end).max(line_start(text, at)).min(end)
    }
}

/// `lines` below `at`, or above when negative, stopping at the first and the last.
fn line_by(text: &str, at: usize, lines: isize) -> usize {
    let mut at = line_start(text, at);
    for _ in 0..lines.unsigned_abs() {
        let to = if lines > 0 {
            next_line(text, at)
        } else {
            (at > 0).then(|| line_start(text, at - 1))
        };
        match to {
            Some(to) => at = to,
            None => break,
        }
    }
    at
}

fn column_of(text: &str, at: usize) -> usize {
    let mut from = line_start(text, at);
    let mut column = 0;
    while from < at {
        from = next(text, from);
        column += 1;
    }
    column
}

fn at_column(text: &str, line: usize, column: usize) -> usize {
    let end = line_end(text, line);
    let mut at = line;
    for _ in 0..column {
        if at >= end {
            break;
        }
        at = next(text, at);
    }
    at.min(end)
}

#[derive(Clone, Copy, PartialEq)]
enum Class {
    Space,
    Word,
    Other,
}

fn class(text: &str, at: usize, big: bool) -> Class {
    match char_at(text, at) {
        None => Class::Space,
        Some(c) if c.is_whitespace() => Class::Space,
        Some(c) if big || c.is_alphanumeric() || c == '_' => Class::Word,
        Some(_) => Class::Other,
    }
}

/// The end of the run of characters like the one at `at`.
fn run_end(text: &str, mut at: usize, big: bool) -> usize {
    let kind = class(text, at, big);
    while at < text.len() && class(text, at, big) == kind {
        at = next(text, at);
    }
    at
}

fn run_start(text: &str, mut at: usize, big: bool) -> usize {
    let kind = class(text, at, big);
    while at > 0 && class(text, prev(text, at), big) == kind {
        at = prev(text, at);
    }
    at
}

fn word(text: &str, from: usize, to: WordTo, big: bool) -> usize {
    let mut at = from;
    match to {
        WordTo::Next => {
            if class(text, at, big) != Class::Space {
                at = run_end(text, at, big);
            }
            // An empty line is a word.
            while at < text.len()
                && class(text, at, big) == Class::Space
                && (at == from || !blank(text, at))
            {
                at = next(text, at);
            }
            at
        }
        WordTo::End => {
            at = next(text, at);
            while at < text.len() && class(text, at, big) == Class::Space {
                at = next(text, at);
            }
            if at < text.len() {
                prev(text, run_end(text, at, big))
            } else {
                prev(text, at)
            }
        }
        WordTo::Back => {
            at = prev(text, at);
            while at > 0 && class(text, at, big) == Class::Space && !blank(text, at) {
                at = prev(text, at);
            }
            if class(text, at, big) == Class::Space {
                at
            } else {
                run_start(text, at, big)
            }
        }
        WordTo::BackEnd => {
            if class(text, at, big) != Class::Space {
                at = run_start(text, at, big);
            }
            if at == 0 {
                return 0;
            }
            at = prev(text, at);
            while at > 0 && class(text, at, big) == Class::Space && !blank(text, at) {
                at = prev(text, at);
            }
            at
        }
    }
}

fn find(text: &str, from: usize, find: Find, count: usize, again: bool) -> Option<usize> {
    let Find { to, till, back } = find;
    let line = line_start(text, from)..line_end(text, from);
    let mut at = from;
    if again && till {
        // `;` after `t` would stay in front of the same character.
        let beside = if back { prev(text, at) } else { next(text, at) };
        if line.contains(&beside) && char_at(text, beside) == Some(to) {
            at = beside;
        }
    }
    for _ in 0..count {
        at = if back {
            line.start + text[line.start..at].rfind(to)?
        } else {
            let after = next(text, at).min(line.end);
            after + text[after..line.end].find(to)?
        };
    }
    Some(match (till, back) {
        (false, _) => at,
        (true, false) => prev(text, at),
        (true, true) => next(text, at),
    })
}

const PAIRS: [(char, char); 3] = [('(', ')'), ('[', ']'), ('{', '}')];

/// The bracket that closes the one before `at`.
fn closing(text: &str, at: usize, (open, close): (char, char)) -> Option<usize> {
    let mut depth = 0;
    for (offset, c) in text[at..].char_indices() {
        if c == close {
            if depth == 0 {
                return Some(at + offset);
            }
            depth -= 1;
        } else if c == open {
            depth += 1;
        }
    }
    None
}

/// The bracket that opens the one at `at`, or what is there.
fn opening(text: &str, at: usize, (open, close): (char, char)) -> Option<usize> {
    let mut depth = 0;
    for (offset, c) in text[..at].char_indices().rev() {
        if c == open {
            if depth == 0 {
                return Some(offset);
            }
            depth -= 1;
        } else if c == close {
            depth += 1;
        }
    }
    None
}

fn pair(text: &str, from: usize) -> Option<usize> {
    let end = line_end(text, from);
    let (offset, bracket) = text[from..end]
        .char_indices()
        .find(|(_, c)| PAIRS.iter().any(|(a, b)| c == a || c == b))?;
    let at = from + offset;
    let kind = *PAIRS.iter().find(|(a, b)| *a == bracket || *b == bracket)?;
    if bracket == kind.0 {
        closing(text, at + bracket.len_utf8(), kind)
    } else {
        opening(text, at, kind)
    }
}

fn paragraph(text: &str, from: usize, back: bool) -> usize {
    let step = if back { -1 } else { 1 };
    let mut at = line_start(text, from);
    let mut inside = !blank(text, at);
    loop {
        let to = line_by(text, at, step);
        if to == at {
            return if back { 0 } else { text.len() };
        }
        at = to;
        if !blank(text, at) {
            inside = true;
        } else if inside {
            return at;
        }
    }
}

/// Where the sentence after the one at `from` starts, or the one at or before it.
fn sentence(text: &str, from: usize, back: bool) -> usize {
    let mut starts = vec![0];
    let mut ended = false;
    let mut spaced = true;
    for (at, c) in text.char_indices() {
        if c == '\n' && blank(text, at) {
            // An empty line is one, but not each of several.
            if at > 0 && !blank(text, at - 1) {
                starts.push(at);
            }
            (ended, spaced) = (true, true);
        } else if c.is_whitespace() {
            spaced = true;
        } else {
            if ended && spaced {
                starts.push(at);
                ended = false;
            }
            if !matches!(c, ')' | ']' | '"' | '\'') || spaced {
                ended = matches!(c, '.' | '!' | '?');
            }
            spaced = false;
        }
    }
    let after = starts.partition_point(|start| *start <= from);
    let before = starts.partition_point(|start| *start < from);
    if back {
        before.checked_sub(1).map_or(0, |index| starts[index])
    } else {
        starts.get(after).copied().unwrap_or(text.len())
    }
}

/// The innermost element around `at`, by its tags.
fn tag(text: &str, at: usize, around: bool) -> Option<Range<usize>> {
    static TAG: LazyLock<Regex> = LazyLock::new(|| {
        // Values in braces may hold braces.
        let attributes = r#"(?:"[^"]*"|'[^']*'|\{(?:[^{}]|\{[^{}]*\})*\}|[^<>"'{}])*?"#;
        let tag = format!(r"<(/?)([A-Za-z][\w:.-]*)({attributes})(/?)>");
        Regex::new(&tag).expect("the pattern of a tag")
    });
    let mut open: Vec<(&str, Range<usize>)> = Vec::new();
    for found in TAG.captures_iter(text) {
        let whole = found.get(0)?.range();
        let name = found.get(2)?.as_str();
        if found[1].is_empty() {
            if found[4].is_empty() {
                open.push((name, whole));
            }
            continue;
        }
        let Some(index) = open.iter().rposition(|(open, _)| *open == name) else {
            continue;
        };
        let start = open[index].1.clone();
        open.truncate(index);
        if (start.start..whole.end).contains(&at) {
            return Some(if around {
                start.start..whole.end
            } else {
                start.end..whole.start
            });
        }
    }
    None
}

/// `pattern` as a regular expression, or as it is written when it is not one. As upstream's, it
/// ignores case until it has a capital.
fn compile(pattern: &str, ignore_case: bool) -> Option<Regex> {
    let build = |pattern: &str| {
        RegexBuilder::new(pattern)
            .case_insensitive(ignore_case)
            .multi_line(true)
            .build()
    };
    build(pattern)
        .or_else(|_| build(&regex::escape(pattern)))
        .ok()
}

/// `pattern` as it is searched for: any capital in it tells the cases apart.
fn smart(pattern: &str) -> Option<Regex> {
    compile(pattern, !pattern.chars().any(char::is_uppercase))
}

fn search(text: &str, from: usize, regex: &Regex, back: bool, count: usize) -> Option<usize> {
    let starts: Vec<usize> = regex
        .find_iter(text)
        .filter(|found| !found.is_empty())
        .map(|found| found.start())
        .collect();
    let len = starts.len().max(1);
    let index = if back {
        let before = starts.partition_point(|start| *start < from);
        (before + len - count % len) % len
    } else {
        (starts.partition_point(|start| *start <= from) + count - 1) % len
    };
    starts.get(index).copied()
}

fn object(text: &str, at: usize, object: Object, around: bool) -> Option<(Range<usize>, bool)> {
    let line = line_start(text, at)..line_end(text, at);
    match object {
        Object::Word(big) => {
            if line.is_empty() {
                return None;
            }
            let end = |at| run_end(text, at, big).min(line.end);
            let mut range = run_start(text, at, big).max(line.start)..end(at);
            if around {
                let space = class(text, at, big) == Class::Space;
                let after = range.end < line.end;
                if after && (space || class(text, range.end, big) == Class::Space) {
                    range.end = end(range.end);
                } else if !space
                    && range.start > line.start
                    && class(text, prev(text, range.start), big) == Class::Space
                {
                    let start = run_start(text, prev(text, range.start), big).max(line.start);
                    // The indentation stays.
                    if start > line.start {
                        range.start = start;
                    }
                }
            }
            Some((range, false))
        }
        Object::Quote(quote) => {
            let mut open = None;
            let mut escaped = false;
            for (offset, c) in text[line.clone()].char_indices() {
                let here = line.start + offset;
                if std::mem::take(&mut escaped) {
                    continue;
                }
                if c == '\\' {
                    escaped = true;
                } else if c == quote {
                    match open.take() {
                        None => open = Some(here),
                        Some(start) if at <= here => {
                            return Some((
                                if around {
                                    start..here + 1
                                } else {
                                    start + 1..here
                                },
                                false,
                            ));
                        }
                        Some(_) => {}
                    }
                }
            }
            None
        }
        Object::Block(open, close) => {
            let start = if char_at(text, at) == Some(open) {
                at
            } else {
                opening(text, at, (open, close))?
            };
            let end = closing(text, start + 1, (open, close))?;
            if around {
                return Some((start..end + 1, false));
            }
            let inner = start + 1..end;
            // Brackets on lines of their own hold whole lines.
            let first = next_line(text, start).filter(|first| *first <= end);
            let last = line_start(text, end);
            if let Some(first) = first
                && first < last
                && text[inner.start..first].trim().is_empty()
                && text[last..end].trim().is_empty()
            {
                return Some((first..prev(text, last), true));
            }
            Some((inner, false))
        }
        Object::Tag => Some((tag(text, at, around)?, false)),
        Object::Paragraph => {
            let edge = |from: usize, step, kind| {
                let mut at = from;
                loop {
                    let to = line_by(text, at, step);
                    if to == at || blank(text, to) != kind {
                        break at;
                    }
                    at = to;
                }
            };
            let kind = blank(text, at);
            let mut start = edge(line.start, -1, kind);
            let mut end = edge(line.start, 1, kind);
            if around {
                let after = line_by(text, end, 1);
                if after != end {
                    end = edge(after, 1, !kind);
                } else if !kind && start > 0 {
                    start = edge(line_by(text, start, -1), -1, true);
                }
            }
            Some((start..line_end(text, end), true))
        }
    }
}

/// How an operator reads the text between the cursor and where a motion went.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Reach {
    /// Up to the place, or with the character there.
    Exclusive,
    Inclusive,
    Lines,
}

impl Vim {
    /// The mode as upstream names it.
    pub(crate) fn mode(&self, edit: &TextEdit) -> &'static str {
        match self.current(edit) {
            Mode::Normal => "NORMAL",
            Mode::Insert if self.over => "REPLACE",
            Mode::Insert => "INSERT",
            Mode::Visual | Mode::VisualLine | Mode::VisualBlock => "VISUAL",
        }
    }

    /// Whether what is typed goes into the text without taking the place of any.
    pub(crate) fn inserts(&self) -> bool {
        self.mode == Mode::Insert && !self.over
    }

    /// The search pattern being typed, with its `/` or `?`, or the command with its `:`.
    pub(crate) fn prompt(&self) -> Option<&str> {
        self.prompt.map(|at| &self.keys[at..])
    }

    pub(crate) fn notice(&self) -> Option<&Notice> {
        self.notice.as_ref()
    }

    /// The matches of the last search, until `:noh`.
    pub(crate) fn matches(&self, memory: &Memory, text: &str) -> Vec<Range<usize>> {
        // Many more would not help to find one.
        const MOST: usize = 2000;
        // What is being typed shows before what was searched for.
        let typed = self.prompt().and_then(|line| line.strip_prefix(['/', '?']));
        let typed = typed.filter(|pattern| !pattern.is_empty());
        if typed.is_none() && !memory.highlight {
            return Vec::new();
        }
        let which = typed.map_or_else(|| memory.searches.to_string(), |typed| format!("/{typed}"));
        let mut found = self.found.borrow_mut();
        if found.0 != which || found.1 != text {
            let regex = match typed {
                Some(pattern) => smart(pattern),
                None => memory.search.as_ref().map(|search| search.regex.clone()),
            };
            let matches = regex.iter().flat_map(|regex| regex.find_iter(text));
            let matches = matches.map(|found| found.range());
            let matches = matches.filter(|found| !found.is_empty()).take(MOST);
            *found = (which, text.to_owned(), matches.collect());
        }
        found.2.clone()
    }

    /// The character under the cursor, drawn as a block.
    pub(crate) fn block(&self, edit: &TextEdit) -> Option<Range<usize>> {
        if self.current(edit) != Mode::Normal || !edit.focused || edit.is_composing() {
            return None;
        }
        let at = clamp(&edit.text, edit.focus);
        Some(at..next(&edit.text, at)).filter(|block| !block.is_empty())
    }

    /// The cursor's place in the text.
    pub(crate) fn caret(&self, edit: &TextEdit) -> usize {
        match self.current(edit) {
            Mode::Normal => clamp(&edit.text, edit.focus),
            _ if self.holds(edit) => edit.text.floor_char_boundary(self.cursor),
            _ => edit.focus,
        }
    }

    /// Whether the selection is the one the visual mode made.
    fn holds(&self, edit: &TextEdit) -> bool {
        self.mode.visual() && self.seen == (edit.anchor, edit.focus)
    }

    /// The pointer and the editor's own keys select too.
    fn current(&self, edit: &TextEdit) -> Mode {
        if self.mode == Mode::Insert || self.holds(edit) {
            self.mode
        } else if edit.anchor == edit.focus {
            Mode::Normal
        } else {
            Mode::Visual
        }
    }

    fn sync(&mut self, edit: &TextEdit) {
        let text = &edit.text;
        if self.seen != (edit.anchor, edit.focus) {
            self.column = None;
        }
        self.mode = self.current(edit);
        if self.mode == Mode::Normal {
            self.cursor = clamp(text, edit.focus);
        } else if !self.holds(edit) {
            let forward = edit.focus > edit.anchor;
            let last = |at| if at > 0 { prev(text, at) } else { at };
            self.anchor = if forward {
                edit.anchor
            } else {
                last(edit.anchor)
            };
            self.cursor = if forward {
                last(edit.focus)
            } else {
                edit.focus
            };
        }
        // The file may have been read again.
        self.anchor = text.floor_char_boundary(self.anchor);
        self.cursor = text.floor_char_boundary(self.cursor);
    }

    /// Puts the cursor or the visual selection into the editor.
    fn show(&mut self, edit: &mut TextEdit) {
        match self.mode {
            Mode::Insert => return,
            Mode::Normal => edit.set_caret(self.cursor),
            Mode::VisualBlock => self.show_block(edit),
            Mode::Visual | Mode::VisualLine => {
                let range = self.selection(&edit.text, false).0;
                if self.cursor >= self.anchor {
                    edit.set_selection(range.start, range.end);
                } else {
                    edit.set_selection(range.end, range.start);
                }
            }
        }
        self.seen = (edit.anchor, edit.focus);
    }

    fn selection(&self, text: &str, lines: bool) -> (Range<usize>, bool) {
        let from = self.anchor.min(self.cursor);
        let to = self.anchor.max(self.cursor);
        if lines || self.mode == Mode::VisualLine {
            (line_start(text, from)..line_end(text, to), true)
        } else {
            (from..next(text, to), false)
        }
    }

    fn before(&self, edit: &TextEdit) -> (String, usize, usize) {
        (edit.text.clone(), self.cursor, edit.history_len().0)
    }

    fn insert_mode(&mut self, edit: &TextEdit, count: usize, indented: bool) {
        self.mode = Mode::Insert;
        (self.over, self.once) = (false, None);
        self.replaced.clear();
        // What is selected is about to be replaced.
        let (start, end) = edit.range();
        self.insert = Some(Insert {
            at: start,
            tail: edit.text.len() - end,
            head: edit.text[line_start(&edit.text, start)..start].to_owned(),
            count,
            before: self.before.take().unwrap_or_else(|| self.before(edit)),
            indented,
            after: String::new(),
            rows: Vec::new(),
        });
    }

    /// The command that types at the cursor as now.
    fn typing(&self) -> InsertAt {
        if self.over {
            InsertAt::Over
        } else {
            InsertAt::Cursor
        }
    }

    /// Typing starts over where the caret went, as an insertion of its own.
    fn follow_caret(&mut self, edit: &TextEdit) {
        self.follow_typing(edit, 0);
    }

    /// As `follow_caret`, when so much before the caret has just been typed there.
    fn follow_typing(&mut self, edit: &TextEdit, typed: usize) {
        let end = edit.range().1;
        let at = |insert: &Insert| edit.text.len().checked_sub(insert.tail);
        if self
            .insert
            .as_ref()
            .is_some_and(|insert| at(insert) != Some(end))
        {
            self.start_over(edit, typed);
        }
    }

    fn start_over(&mut self, edit: &TextEdit, typed: usize) {
        let (start, end) = edit.range();
        let start = start - typed;
        if let Some(insert) = &mut self.insert {
            insert.at = start;
            insert.tail = edit.text.len() - end;
            insert.head = edit.text[line_start(&edit.text, start)..start].to_owned();
            insert.count = 1;
            insert.indented = false;
            insert.after.clear();
            insert.rows.clear();
            self.replaced.clear();
            self.repeat = Some(Repeat {
                command: Command::Insert(self.typing()),
                count: None,
                register: None,
                span: None,
                typed: String::new(),
                deleted: 0,
                after: String::new(),
            });
        }
    }

    /// The editor indented what was typed, and put `after` bytes after the caret.
    pub(crate) fn indented(&mut self, edit: &TextEdit, after: usize) {
        if let Some(insert) = &mut self.insert {
            let at = edit.focus;
            insert.after.insert_str(0, &edit.text[at..at + after]);
            insert.tail = edit.text.len() - at;
        }
    }

    fn leave_insert(&mut self, edit: &mut TextEdit) -> bool {
        self.mode = Mode::Normal;
        self.over = false;
        let mut edited = false;
        if edit.anchor != edit.focus {
            edit.set_caret(edit.focus);
        }
        if let Some(insert) = self.insert.take() {
            let end = edit.text.len().checked_sub(insert.tail);
            let line = insert.at - insert.head.len();
            let line = end.and_then(|end| edit.text.get(line..end));
            let (typed, deleted) = line.map_or((String::new(), 0), |line| {
                let same = insert.head.bytes().zip(line.bytes());
                let kept = same.take_while(|(a, b)| a == b).count();
                let kept = insert.head.floor_char_boundary(kept);
                let deleted = insert.head[kept..].chars().count();
                (line[kept..].to_owned(), deleted)
            });
            if insert.count > 1 && !typed.is_empty() && end == Some(edit.focus) {
                edit.insert(&typed.repeat(insert.count - 1));
                edited = true;
            }
            let start = line_start(&edit.text, edit.focus);
            if insert.indented
                && typed.is_empty()
                && edit.focus == insert.at
                && start < edit.focus
                && edit.text[start..edit.focus].trim().is_empty()
                && line_end(&edit.text, edit.focus) == edit.focus
            {
                edit.set_selection(start, edit.focus);
                edit.insert("");
                edited = true;
            }
            if deleted == 0 && !typed.is_empty() && !typed.contains('\n') {
                Self::fill_rows(edit, &insert.rows, &typed.repeat(insert.count));
                edited |= !insert.rows.is_empty();
            }
            if let Some(repeat) = &mut self.repeat {
                repeat.typed = typed;
                repeat.deleted = deleted;
                repeat.after = insert.after;
            }
            join_steps(edit, &insert.before);
        }
        edit.break_history_group();
        let at = edit.focus;
        self.places.follow(&edit.text);
        self.places.inserted = Some(at);
        let start = line_start(&edit.text, at);
        self.cursor = clamp(&edit.text, prev(&edit.text, at).max(start).min(at));
        edited
    }

    /// Handles a key before the editor does. `page` is the number of lines that show.
    pub(crate) fn key(
        &mut self,
        memory: &mut Memory,
        edit: &mut TextEdit,
        event: &KeyEvent,
        read_only: bool,
        page: usize,
    ) -> Outcome {
        self.places.follow(&edit.text);
        let recording = memory.recording.is_some();
        let outcome = self.handle(memory, edit, event, read_only, page);
        if recording {
            memory.record(Step::Key(event.clone()));
        }
        self.pasted = false;
        self.passed = !outcome.consumed
            && matches!(
                event.key,
                Key::Text(_)
                    | Key::Command(_)
                    | Key::Enter
                    | Key::Backspace
                    | Key::Delete
                    | Key::Tab
            );
        self.keep(edit, read_only);
        outcome
    }

    /// Runs the command that asked for `answer`.
    pub(crate) fn answer(
        &mut self,
        memory: &mut Memory,
        edit: &mut TextEdit,
        answer: Answer,
        read_only: bool,
        page: usize,
    ) -> Outcome {
        let mut outcome = Outcome::default();
        let Some(typed) = self.waiting.take() else {
            return outcome;
        };
        if self.mode == Mode::Insert && typed.command != Command::Type {
            return outcome;
        }
        self.places.follow(&edit.text);
        self.sync(edit);
        if let Answer::Text(text) = &answer {
            if text.is_empty() {
                self.show(edit);
                self.resume_insert(edit);
                self.keep(edit, read_only);
                return outcome;
            }
            // What was copied here is still lines or a block.
            let copied = memory.registers.get(&'+');
            if copied.is_none_or(|copied| copied.text != *text) {
                let register = Register {
                    text: text.clone(),
                    lines: text.ends_with('\n'),
                    block: false,
                };
                memory.registers.insert('+', register);
            }
        }
        self.answer = Some(answer);
        self.perform(memory, edit, typed, read_only, page, &mut outcome);
        self.answer = None;
        self.show(edit);
        self.resume_insert(edit);
        self.keep(edit, read_only);
        outcome
    }

    fn keep(&mut self, edit: &TextEdit, read_only: bool) {
        self.places.follow(&edit.text);
        self.left = (self.mode != Mode::Insert && !read_only).then(|| edit.clone());
    }

    fn handle(
        &mut self,
        memory: &mut Memory,
        edit: &mut TextEdit,
        event: &KeyEvent,
        read_only: bool,
        page: usize,
    ) -> Outcome {
        let mut outcome = Outcome::default();
        if self.mode != Mode::Insert {
            self.sync(edit);
        } else if matches!(
            event.key,
            Key::Text(_) | Key::Command(_) | Key::Enter | Key::Backspace | Key::Delete | Key::Tab
        ) {
            self.follow_caret(edit);
        }
        let redo = match event.edit_command() {
            Some('z') => Some(event.mods.shift),
            Some('y') if !cfg!(target_os = "macos") => Some(true),
            _ => None,
        };
        if let Some(redo) = redo.filter(|_| self.mode != Mode::Insert && !read_only) {
            outcome.consumed = true;
            outcome.edited = self.history(edit, redo, 1);
            self.show(edit);
            return outcome;
        }
        let mods = event.mods;
        let indents = event.key == Key::Tab
            && self.mode == Mode::Insert
            && !(mods.cmd || mods.ctrl || mods.alt || mods.logo);
        let key = match input(event) {
            _ if indents && mods.shift => CTRL_D,
            _ if indents => CTRL_T,
            Some(key) => key,
            None => return outcome,
        };
        if self.mode == Mode::Insert {
            if let Some(outcome) = self.insert_key(memory, edit, key) {
                return outcome;
            }
            if key == ESCAPE {
                outcome.consumed = true;
                outcome.edited = self.leave_insert(edit);
                self.show(edit);
            }
            return outcome;
        }
        self.press(memory, edit, key, read_only, page)
    }

    /// Takes a paste that is not typing; the editor inserts the rest where insert mode starts.
    pub(crate) fn paste(&mut self, memory: &mut Memory, edit: &mut TextEdit, text: &str) -> bool {
        memory.record(Step::Text(text.to_owned()));
        self.passed = true;
        let taken = self.take_paste(edit, text);
        self.pasted = !taken && !text.is_empty();
        taken
    }

    fn take_paste(&mut self, edit: &mut TextEdit, text: &str) -> bool {
        if self.mode == Mode::Insert {
            self.follow_caret(edit);
            return false;
        }
        if text.is_empty() {
            return false;
        }
        if self.prompt.is_some() {
            self.extend_search(text);
            return true;
        }
        self.sync(edit);
        self.keys.clear();
        edit.clear_extra_carets();
        if !self.mode.visual() {
            let end = line_end(&edit.text, self.cursor);
            edit.set_caret(next(&edit.text, self.cursor).min(end));
        }
        self.repeat = Some(Repeat {
            command: Command::Insert(InsertAt::After),
            count: None,
            register: None,
            span: None,
            typed: String::new(),
            deleted: 0,
            after: String::new(),
        });
        self.insert_mode(edit, 1, false);
        false
    }

    /// Takes back what an input method just typed outside the insert mode. A search pattern or a
    /// command that waits for a character gets it. Returns what that did, if it was typed.
    pub(crate) fn typed(
        &mut self,
        memory: &mut Memory,
        edit: &mut TextEdit,
        read_only: bool,
        page: usize,
    ) -> Option<Outcome> {
        if self.mode == Mode::Insert {
            let typed = self.places.typed(&edit.text, edit.focus);
            self.follow_typing(edit, typed.map_or(0, str::len));
            // Otherwise it took the place of what was selected.
            let added = typed.is_some();
            let changed = self.places.follow(&edit.text);
            let typed = typed.or(changed);
            let pasted = std::mem::take(&mut self.pasted);
            let passed = std::mem::take(&mut self.passed);
            if !added && (pasted || !passed) {
                self.replaced.clear();
            }
            if let Some(text) = typed.filter(|text| !text.is_empty()) {
                let text = text.to_owned();
                // A key made room for itself.
                if added && (pasted || !passed) {
                    self.type_over(edit, &text);
                    self.places.follow(&edit.text);
                }
                if !passed {
                    memory.record(Step::Text(text));
                }
            }
            return None;
        }
        let (undo, redo) = edit.history_len();
        if edit.anchor != edit.focus || undo == 0 || redo > 0 {
            return None;
        }
        let (text, end) = (edit.text.clone(), edit.focus);
        edit.undo();
        let (from, to) = edit.range();
        if end <= from || text.len() - end != edit.text.len() - to {
            edit.redo();
            return None;
        }
        // Undoing leaves what was typed to be redone.
        if let Some(left) = self.left.as_ref().filter(|left| left.text == edit.text) {
            let (anchor, focus) = (edit.anchor, edit.focus);
            let focused = edit.focused;
            *edit = left.clone();
            edit.focused = focused;
            edit.set_selection(anchor, focus);
        } else if edit.history_len().0 == 0 {
            edit.clear_history();
        }
        let typed = &text[from..end];
        if self.prompt.is_some() || !self.keys.is_empty() {
            memory.record(Step::Text(typed.to_owned()));
        }
        if self.prompt.is_some() {
            self.extend_search(typed);
        } else if let Some(key) = typed.chars().next().filter(|_| !self.keys.is_empty()) {
            let outcome = self.press(memory, edit, key, read_only, page);
            self.keep(edit, read_only);
            return Some(outcome);
        }
        Some(Outcome::default())
    }

    /// Puts the line of the history before or after the one `recalled` in the prompt.
    fn recall(
        &mut self,
        memory: &Memory,
        at: usize,
        back: bool,
        recalled: Option<(String, usize)>,
    ) {
        let history = &memory.history[usize::from(self.keys[at..].starts_with(':'))];
        let typed = self.keys[at + 1..].to_owned();
        let (typed, shown) = recalled.unwrap_or((typed, history.len()));
        let mut lines = history.iter().enumerate();
        let fits = |(_, line): &(usize, &String)| line.starts_with(&typed);
        let found = if back {
            lines.by_ref().take(shown).filter(fits).last()
        } else {
            lines.by_ref().skip(shown + 1).find(fits)
        };
        let index = found.map_or(if back { shown } else { history.len() }, |found| found.0);
        self.keys.truncate(at + 1);
        self.keys.push_str(history.get(index).unwrap_or(&typed));
        self.recalled = Some((typed, index));
    }

    /// Adds the first line of `text` to the search pattern.
    fn extend_search(&mut self, text: &str) {
        let line = text.lines().next().unwrap_or_default();
        self.keys.extend(line.chars().filter(|c| !c.is_control()));
    }

    /// Handles a key of the normal and visual modes.
    fn press(
        &mut self,
        memory: &mut Memory,
        edit: &mut TextEdit,
        key: char,
        read_only: bool,
        page: usize,
    ) -> Outcome {
        let outcome = self.command_key(memory, edit, key, read_only, page);
        self.resume_insert(edit);
        outcome
    }

    fn command_key(
        &mut self,
        memory: &mut Memory,
        edit: &mut TextEdit,
        key: char,
        read_only: bool,
        page: usize,
    ) -> Outcome {
        let mut outcome = Outcome {
            consumed: true,
            ..Default::default()
        };
        self.notice = None;
        if self.confirms(edit, read_only) {
            outcome.edited = self.confirm_key(edit, key);
            self.show(edit);
            return outcome;
        }
        if self.mode.visual() {
            self.places.visual = Some(Visual {
                mode: self.mode,
                anchor: self.anchor,
                cursor: self.cursor,
                column: self.column,
            });
        }
        if self.keys.is_empty() {
            if key == 'q' && memory.recording.is_some() && memory.playing.is_empty() {
                if let Some((name, steps)) = memory.recording.take() {
                    memory.macros.insert(name, steps);
                }
                return outcome;
            }
            if key == ':' && self.mode.visual() {
                self.keys = ":'<,'>".to_owned();
                self.prompt = Some(0);
                return outcome;
            }
        }
        let recalled = self.recalled.take();
        if key == ESCAPE {
            self.once = None;
            if self.keys.is_empty() && self.mode.visual() {
                self.mode = Mode::Normal;
                self.cursor = clamp(&edit.text, self.cursor);
            }
            self.keys.clear();
            self.prompt = None;
            self.show(edit);
            return outcome;
        }
        if let Some(at) = self.prompt {
            if key == BACKSPACE {
                self.keys.pop();
                if self.keys.len() <= at {
                    self.keys.clear();
                    self.prompt = None;
                }
                return outcome;
            }
            if key == CTRL_U {
                self.keys.truncate(at + 1);
                return outcome;
            }
            if matches!(key, UP | DOWN) {
                self.recall(memory, at, key == UP, recalled);
                return outcome;
            }
            if key != '\n' && (key.is_control() || named(key)) {
                return outcome;
            }
        }
        self.keys.push(key);
        let parsed = parse(&self.keys, self.mode.visual());
        match &parsed {
            Err(Stop::More) => return outcome,
            Err(Stop::Line) => {
                self.prompt.get_or_insert(self.keys.len() - 1);
                return outcome;
            }
            Err(Stop::Invalid) | Ok(_) => {}
        }
        if let Some(line) = self.prompt()
            && let Some(first) = line.chars().next()
        {
            let line = line[1..].trim_end_matches('\n');
            let history = &mut memory.history[usize::from(first == ':')];
            history.retain(|before| before != line);
            history.push(line.to_owned());
        }
        self.keys.clear();
        self.prompt = None;
        if let Ok(typed) = parsed {
            self.waiting = None;
            // A macro does not wait.
            let waits = memory.playing.is_empty();
            outcome.ask = waits.then(|| self.asks(&typed)).flatten();
            if outcome.ask.is_some() {
                self.waiting = Some(typed);
                return outcome;
            }
            self.perform(memory, edit, typed, read_only, page, &mut outcome);
        }
        self.show(edit);
        outcome
    }

    /// What has to be known to run `typed`.
    fn asks(&self, typed: &Typed) -> Option<Ask> {
        let times = typed.count.unwrap_or(1);
        match &typed.command {
            Command::Repeat => self.repeat.as_ref().and_then(|repeat| {
                self.asks(&Typed {
                    register: typed.register.or(repeat.register),
                    count: typed.count.or(repeat.count),
                    command: repeat.command.clone(),
                })
            }),
            Command::Move(motion) | Command::Operate(_, Target::Motion(motion)) => match motion {
                Motion::Rows(by) => Some(Ask::Rows(by * times as isize)),
                Motion::Screen(place) => Some(Ask::Row(*place, times - 1)),
                Motion::Edge(end) => Some(Ask::Edge(*end)),
                _ => None,
            },
            Command::Scroll(by) => Some(Ask::Scroll(by * times as isize)),
            Command::Paste(..) if is_clipboard(typed.register) => Some(Ask::Clipboard),
            _ => None,
        }
    }

    fn perform(
        &mut self,
        memory: &mut Memory,
        edit: &mut TextEdit,
        typed: Typed,
        read_only: bool,
        page: usize,
        outcome: &mut Outcome,
    ) {
        let Typed {
            register,
            count,
            command,
        } = typed;
        self.register = register;
        if matches!(command, Command::Move(_))
            && let Some(once) = &mut self.once
        {
            once.last = false;
        }
        match command {
            Command::Place(place, first) => {
                outcome.place = Some(place);
                if first {
                    self.cursor = clamp(&edit.text, first_non_blank(&edit.text, self.cursor));
                }
            }
            Command::Ex(line) => {
                outcome.edited = self.ex(memory, edit, &line, read_only, page);
            }
            Command::Play(name) => {
                let times = count.unwrap_or(1);
                outcome.edited = self.play(memory, edit, name, times, read_only, page);
            }
            command => {
                let reads = matches!(
                    command,
                    Command::Move(_)
                        | Command::Operate(Operator::Yank, _)
                        | Command::Visual(_)
                        | Command::Reselect
                        | Command::Select(..)
                        | Command::SwapEnds(_)
                        | Command::Scroll(_)
                        | Command::Mark(_)
                        | Command::Jump(_)
                        | Command::Record(_)
                        | Command::SelectMatch(_)
                );
                if reads || !read_only {
                    outcome.edited = self.run(memory, edit, count, command, page);
                }
            }
        }
        self.register = None;
        // What a macro asks for waits for its end.
        if memory.playing.is_empty() {
            outcome.copy = self.copied.take();
            outcome.save = std::mem::take(&mut self.save);
        }
    }

    /// Runs the macro `name`, or the last command after `:`. Returns whether the text changed.
    fn play(
        &mut self,
        memory: &mut Memory,
        edit: &mut TextEdit,
        name: char,
        times: usize,
        read_only: bool,
        page: usize,
    ) -> bool {
        let name = match name {
            '@' => memory.played,
            name => Some(name.to_ascii_lowercase()),
        };
        let Some(name) = name.filter(|name| !memory.playing.contains(name)) else {
            return false;
        };
        let line = memory.ex.clone().filter(|_| name == ':');
        let steps = memory.macros.get(&name).cloned();
        if line.is_none() && steps.is_none() {
            return false;
        }
        let once = self.once.take();
        memory.played = Some(name);
        memory.playing.push(name);
        let newline = edit.return_inserts_newline();
        edit.set_return_inserts_newline(true);
        let mut edited = false;
        for _ in 0..times {
            let from = (self.mode, self.cursor);
            let mut changed = false;
            if let Some(line) = &line {
                changed = self.ex(memory, edit, line, read_only, page);
                self.places.follow(&edit.text);
                self.show(edit);
            }
            for step in steps.iter().flatten() {
                changed |= self.step(memory, edit, step, read_only, page);
                changed |= self.places.follow(&edit.text).is_some();
            }
            edited |= changed;
            // The next time would do nothing either.
            if !changed && from == (self.mode, self.cursor) {
                break;
            }
        }
        self.once = once;
        edit.set_return_inserts_newline(newline);
        memory.playing.pop();
        edited
    }

    /// Does one step of a macro. Returns whether a command changed the text.
    fn step(
        &mut self,
        memory: &mut Memory,
        edit: &mut TextEdit,
        step: &Step,
        read_only: bool,
        page: usize,
    ) -> bool {
        match step {
            Step::Key(event) => {
                let outcome = self.handle(memory, edit, event, read_only, page);
                if outcome.consumed {
                    return outcome.edited;
                }
                if read_only {
                    edit.key_in_read_only(event, None);
                } else if let Some(after) = self
                    .inserts()
                    .then(|| crate::code_keys::indent(edit, self.language, event, true))
                    .flatten()
                {
                    // As it did when it was recorded.
                    self.indented(edit, after);
                } else {
                    edit.key(event, None);
                }
            }
            Step::Text(text) => {
                let waits = self.prompt.is_none() && !self.keys.is_empty();
                if let Some(key) = text.chars().next().filter(|_| waits) {
                    return self.press(memory, edit, key, read_only, page).edited;
                }
                if !self.take_paste(edit, text) && !read_only {
                    self.insert_over(edit, text);
                }
            }
        }
        false
    }

    /// Runs `command`, and remembers it for `.` if it edits. Returns whether the text changed.
    fn run(
        &mut self,
        memory: &mut Memory,
        edit: &mut TextEdit,
        count: Option<usize>,
        command: Command,
        page: usize,
    ) -> bool {
        match command {
            Command::Undo => return self.history(edit, false, count.unwrap_or(1)),
            Command::Redo => return self.history(edit, true, count.unwrap_or(1)),
            Command::Repeat => return self.repeat(memory, edit, count, page),
            _ => {}
        }
        let remembered = matches!(
            command,
            Command::Insert(_)
                | Command::Replace(_)
                | Command::Toggle
                | Command::Paste(..)
                | Command::Add(_)
                | Command::Join(_)
        ) || matches!(command, Command::Operate(op, _) if op != Operator::Yank);
        if remembered {
            self.repeat = Some(Repeat {
                command: command.clone(),
                count,
                register: self.register,
                span: self.span(&edit.text),
                typed: String::new(),
                deleted: 0,
                after: String::new(),
            });
        }
        self.execute(memory, edit, count, command, page)
    }

    fn span(&self, text: &str) -> Option<Span> {
        if !self.mode.visual() {
            return None;
        }
        let from = self.anchor.min(self.cursor);
        let to = self.anchor.max(self.cursor);
        let lines = text[from..to].matches('\n').count();
        if self.mode == Mode::VisualBlock {
            let columns = column_of(text, self.anchor).abs_diff(column_of(text, self.cursor));
            return Some(Span {
                lines,
                chars: (self.column != Some(usize::MAX)).then_some(columns),
                block: true,
            });
        }
        let start = if lines == 0 {
            from
        } else {
            line_start(text, to)
        };
        let chars = column_of(text, to) - column_of(text, start);
        Some(Span {
            lines,
            chars: (self.mode == Mode::Visual).then_some(chars),
            block: false,
        })
    }

    fn repeat(
        &mut self,
        memory: &mut Memory,
        edit: &mut TextEdit,
        count: Option<usize>,
        page: usize,
    ) -> bool {
        let Some(mut repeat) = self.repeat.clone() else {
            return false;
        };
        repeat.count = count.or(repeat.count);
        self.register = self.register.or(repeat.register);
        if let Some(span) = repeat.span {
            let text = &edit.text;
            self.anchor = self.cursor;
            let line = line_by(text, self.cursor, span.lines as isize);
            self.mode = Mode::VisualLine;
            self.cursor = line;
            self.column = None;
            if span.block && span.chars.is_none() {
                self.mode = Mode::VisualBlock;
                self.column = Some(usize::MAX);
            }
            if let Some(chars) = span.chars {
                self.mode = if span.block {
                    Mode::VisualBlock
                } else {
                    Mode::Visual
                };
                let first = if span.lines == 0 || span.block {
                    column_of(text, self.anchor)
                } else {
                    0
                };
                self.cursor = clamp(text, at_column(text, line, first + chars));
                self.width = span.block.then_some(chars + 1);
            }
        }
        let command = repeat.command.clone();
        let mut edited = self.execute(memory, edit, repeat.count, command, page);
        self.width = None;
        if self.mode == Mode::Insert {
            if !repeat.typed.is_empty() || repeat.deleted > 0 {
                let line = line_start(&edit.text, edit.focus);
                let start = (0..repeat.deleted).fold(edit.focus, |at, _| prev(&edit.text, at));
                edit.set_selection(start.max(line), edit.focus);
                edit.insert(&repeat.typed);
                self.type_over(edit, &repeat.typed);
                edited = true;
            }
            if !repeat.after.is_empty() {
                let at = edit.focus;
                edit.insert(&repeat.after);
                edit.set_caret(at);
                if let Some(insert) = &mut self.insert {
                    insert.tail += repeat.after.len();
                }
            }
            edited |= self.leave_insert(edit);
        }
        self.repeat = Some(repeat);
        edited
    }

    /// Undoes or redoes `count` commands, each of which is one step.
    fn history(&mut self, edit: &mut TextEdit, redo: bool, count: usize) -> bool {
        let before = edit.history_len();
        let old = redo.then(|| edit.text.clone());
        for _ in 0..count.min(if redo { before.1 } else { before.0 }) {
            if redo {
                edit.redo();
            } else {
                edit.undo();
            }
        }
        self.mode = Mode::Normal;
        // The editor leaves the caret after what it did again, and Vim before it.
        let changed = old.map_or(usize::MAX, |old| {
            let same = old.bytes().zip(edit.text.bytes());
            same.take_while(|(a, b)| a == b).count()
        });
        self.cursor = clamp(&edit.text, edit.range().0.min(changed));
        edit.history_len() != before
    }

    /// Where `motion` leads from the cursor, for a move or for an operator.
    fn motion(
        &mut self,
        memory: &mut Memory,
        text: &str,
        motion: &Motion,
        count: Option<usize>,
        page: usize,
    ) -> Option<(usize, Reach)> {
        let from = self.cursor;
        let times = count.unwrap_or(1);
        let lines = line_start(text, from)..line_end(text, from);
        let column = self.column.take();
        let vertical = |vim: &mut Self, by: isize| {
            let line = line_by(text, from, by);
            (line != lines.start).then(|| {
                let column = column.unwrap_or_else(|| column_of(text, from));
                vim.column = Some(column);
                (at_column(text, line, column), Reach::Lines)
            })
        };
        let answered = match self.answer {
            Some(Answer::Place(at)) => Some(text.floor_char_boundary(at)),
            _ => None,
        };
        let hit = match motion {
            Motion::Left => {
                let mut to = from;
                for _ in 0..times.min(from - lines.start) {
                    to = prev(text, to).max(lines.start);
                }
                (to != from).then_some((to, Reach::Exclusive))?
            }
            Motion::Right => {
                let mut to = from;
                for _ in 0..times.min(lines.end - from) {
                    to = next(text, to).min(lines.end);
                }
                (to != from).then_some((to, Reach::Exclusive))?
            }
            Motion::Lines(0, _) => (first_non_blank(text, from), Reach::Exclusive),
            Motion::Lines(by, first) => {
                let (to, reach) = vertical(self, by * times as isize)?;
                if *first {
                    self.column = None;
                    (first_non_blank(text, to), reach)
                } else {
                    (to, reach)
                }
            }
            Motion::FirstNonBlank => {
                let line = line_by(text, from, times as isize - 1);
                (first_non_blank(text, line), Reach::Lines)
            }
            Motion::LineStart => (lines.start, Reach::Exclusive),
            Motion::LineEnd => {
                self.column = Some(usize::MAX);
                let line = line_by(text, from, times as isize - 1);
                (line_end(text, line), Reach::Exclusive)
            }
            Motion::Column => (at_column(text, lines.start, times - 1), Reach::Exclusive),
            Motion::Line(last) => {
                let line = match count {
                    None if *last => line_start(text, text.len()),
                    _ => line_by(text, 0, times as isize - 1),
                };
                (first_non_blank(text, line), Reach::Lines)
            }
            Motion::Word(to, big) => {
                let at = (0..times).fold(from, |at, _| word(text, at, *to, *big));
                let reach = match to {
                    WordTo::Next | WordTo::Back => Reach::Exclusive,
                    WordTo::End | WordTo::BackEnd => Reach::Inclusive,
                };
                (at, reach)
            }
            Motion::Find(to) => {
                memory.find = Some(*to);
                (find(text, from, *to, times, false)?, reach_of(*to))
            }
            Motion::FindAgain(reverse) => {
                let mut to = memory.find?;
                to.back ^= reverse;
                (find(text, from, to, times, true)?, reach_of(to))
            }
            Motion::Pair => (pair(text, from)?, Reach::Inclusive),
            Motion::Paragraph(back) => {
                let at = (0..times).fold(from, |at, _| paragraph(text, at, *back));
                (at, Reach::Exclusive)
            }
            Motion::Sentence(back) => {
                let at = (0..times).fold(from, |at, _| sentence(text, at, *back));
                (at, Reach::Exclusive)
            }
            Motion::Rows(by) => match answered {
                Some(at) => (at, Reach::Exclusive),
                None => (vertical(self, by * times as isize)?.0, Reach::Exclusive),
            },
            Motion::Edge(end) => {
                let edge = if *end { lines.end } else { lines.start };
                let reach = if *end && answered.is_some() {
                    Reach::Inclusive
                } else {
                    Reach::Exclusive
                };
                (answered.unwrap_or(edge), reach)
            }
            Motion::NextMark(forward, line) => {
                let next = |at| self.places.next_mark(text, at, *forward, *line);
                let at = (0..times).try_fold(from, |at, _| next(at))?;
                if *line {
                    (first_non_blank(text, at), Reach::Lines)
                } else {
                    (at, Reach::Exclusive)
                }
            }
            Motion::Symbol(symbol, forward) => {
                let next = |at| symbols::symbol(text, at, *symbol, *forward);
                let at = (0..times).try_fold(from, |at, _| next(at))?;
                (at, Reach::Exclusive)
            }
            Motion::Screen(_) => (first_non_blank(text, answered?), Reach::Lines),
            Motion::Mark(name, lines) => {
                let at = text.floor_char_boundary(self.places.place(*name)?);
                if *lines {
                    (first_non_blank(text, at), Reach::Lines)
                } else {
                    (at, Reach::Exclusive)
                }
            }
            Motion::Page(half) => {
                let by = match half.unsigned_abs() {
                    1 => page / 2,
                    _ => page.saturating_sub(2),
                };
                vertical(self, half.signum() * (by.max(1) * times) as isize)?
            }
            Motion::Search(pattern, back) => {
                if pattern.is_empty() {
                    memory.search.as_mut()?.back = *back;
                } else {
                    let regex = smart(pattern)?;
                    memory.look_for(regex, *back);
                }
                memory.highlight = true;
                let query = memory.search.as_ref()?;
                (
                    self.seek(text, from, &query.regex, *back, times)?,
                    Reach::Exclusive,
                )
            }
            Motion::SearchAgain(reverse) => {
                memory.highlight = true;
                let query = memory.search.as_ref()?;
                (
                    self.seek(text, from, &query.regex, query.back ^ reverse, times)?,
                    Reach::Exclusive,
                )
            }
            Motion::SearchWord(back, whole) => {
                let mut start = from;
                while start < lines.end && class(text, start, false) != Class::Word {
                    start = next(text, start);
                }
                if start == lines.end {
                    return None;
                }
                let start = run_start(text, start, false);
                let word = &text[start..run_end(text, start, false)];
                let word = regex::escape(word);
                let word = if *whole { format!(r"\b{word}\b") } else { word };
                let regex = compile(&word, true)?;
                let at = search(text, start, &regex, *back, times)?;
                memory.look_for(regex, *back);
                (at, Reach::Exclusive)
            }
        };
        Some(hit)
    }

    /// The match at the cursor or after it, or before it when `back`.
    fn next_match(
        &mut self,
        memory: &Memory,
        text: &str,
        back: bool,
        count: usize,
    ) -> Option<Range<usize>> {
        let query = memory.search.as_ref()?;
        let matches = query.regex.find_iter(text).map(|found| found.range());
        let matches: Vec<_> = matches.filter(|found| !found.is_empty()).collect();
        if matches.is_empty() {
            self.notice = Some(Notice::NotFound(query.regex.as_str().to_owned()));
            return None;
        }
        let len = matches.len();
        // What is selected goes on to the match after the one it ends with.
        let visual = self.mode.visual();
        let index = if back ^ query.back {
            let to = if visual { self.cursor } else { self.cursor + 1 };
            let before = matches.partition_point(|found| found.start < to);
            before + len * count - count
        } else {
            let from = if visual {
                next(text, self.cursor)
            } else {
                self.cursor
            };
            matches.partition_point(|found| found.end <= from) + count - 1
        };
        Some(matches[index % len].clone())
    }

    /// Searches, and says so when there is nothing to find.
    fn seek(
        &mut self,
        text: &str,
        from: usize,
        regex: &Regex,
        back: bool,
        count: usize,
    ) -> Option<usize> {
        let found = search(text, from, regex, back, count);
        if found.is_none() {
            self.notice = Some(Notice::NotFound(regex.as_str().to_owned()));
        }
        found
    }

    fn area(
        &mut self,
        memory: &mut Memory,
        text: &str,
        op: Operator,
        target: &Target,
        count: Option<usize>,
        page: usize,
    ) -> Option<Area> {
        let from = self.cursor;
        let area = |range, lines, start| Area {
            range,
            lines,
            start,
        };
        match target {
            Target::Selection(lines) => {
                let (range, lines) = self.selection(text, *lines);
                let start = range.start;
                Some(area(range, lines, start))
            }
            Target::Match(back) => {
                let range = self.next_match(memory, text, *back, count.unwrap_or(1))?;
                let start = range.start;
                Some(area(range, false, start))
            }
            Target::Rest => {
                let (range, lines) = self.selection(text, true);
                let start = range.start;
                Some(area(range, lines, start))
            }
            Target::Lines => {
                let last = line_by(text, from, count.unwrap_or(1) as isize - 1);
                let range = line_start(text, from)..line_end(text, last);
                Some(area(range, true, from))
            }
            Target::Object(kind, around) => {
                let (range, lines) = object(text, from, *kind, *around)?;
                let start = range.start;
                Some(area(range, lines, start))
            }
            Target::Motion(motion) => {
                let word = match motion {
                    Motion::Word(WordTo::Next, big) => Some(*big),
                    _ => None,
                };
                // `cw` changes the word without the space after it.
                if let Some(big) = word
                    .filter(|big| op == Operator::Change && class(text, from, *big) != Class::Space)
                {
                    let last = (1..count.unwrap_or(1))
                        .fold(from, |at, _| word_after(text, run_end(text, at, big), big));
                    return Some(area(from..run_end(text, last, big), false, from));
                }
                let (to, reach) = self.motion(memory, text, motion, count, page)?;
                self.column = None;
                let (start, mut end) = (from.min(to), from.max(to));
                match reach {
                    Reach::Lines => {
                        let range = line_start(text, start)..line_end(text, end);
                        return Some(area(range, true, start));
                    }
                    Reach::Inclusive => end = next(text, end),
                    Reach::Exclusive if word.is_some() => {
                        // The last word of a line ends there.
                        let line = line_start(text, end);
                        if line > start && text[line..end].trim().is_empty() {
                            end = prev(text, line);
                        }
                    }
                    Reach::Exclusive => {
                        let across = matches!(
                            motion,
                            Motion::Paragraph(_)
                                | Motion::Sentence(_)
                                | Motion::Search(..)
                                | Motion::SearchAgain(_)
                        );
                        // Up to the start of a line is up to the end of the one before.
                        if across && end > start && line_start(text, end) == end {
                            end = prev(text, end).max(start);
                            let line = line_start(text, start);
                            if text[line..start].trim().is_empty() {
                                return Some(area(line..end, true, start));
                            }
                        }
                    }
                }
                Some(area(start..end, false, start))
            }
        }
    }

    fn execute(
        &mut self,
        memory: &mut Memory,
        edit: &mut TextEdit,
        count: Option<usize>,
        command: Command,
        page: usize,
    ) -> bool {
        let times = count.unwrap_or(1);
        self.before = matches!(
            command,
            Command::Insert(_) | Command::Operate(Operator::Change, _)
        )
        .then(|| self.before(edit));
        match command {
            Command::Move(motion) => {
                let from = self.cursor;
                if let Some((to, _)) = self.motion(memory, &edit.text, &motion, count, page) {
                    self.cursor = clamp(&edit.text, to);
                }
                if self.cursor != from && jumps(&motion) {
                    self.places.jump_from(&edit.text, from);
                }
                false
            }
            Command::Operate(op, target)
                if self.mode == Mode::VisualBlock
                    && !matches!(target, Target::Selection(true))
                    && !matches!(op, Operator::Indent | Operator::Outdent | Operator::Wrap(_)) =>
            {
                self.operate_block(memory, edit, op, target == Target::Rest)
            }
            Command::Operate(op, target) => {
                let Some(area) = self.area(memory, &edit.text, op, &target, count, page) else {
                    // There is nothing to change on an empty line, which can still be typed in.
                    let empty = blank(&edit.text, self.cursor);
                    if op == Operator::Change
                        && empty
                        && matches!(target, Target::Motion(Motion::Right))
                    {
                        edit.set_caret(self.cursor);
                        self.insert_mode(edit, 1, false);
                    }
                    return false;
                };
                let levels = match target {
                    Target::Selection(_) => times,
                    _ => 1,
                };
                self.operate(memory, edit, op, area, levels)
            }
            Command::Insert(at @ (InsertAt::Start | InsertAt::End))
                if self.mode == Mode::VisualBlock =>
            {
                self.insert_beside_block(edit, at == InsertAt::End, times);
                false
            }
            Command::Insert(at) => {
                let text = &edit.text;
                let cursor = self.cursor;
                let line = line_start(text, cursor)..line_end(text, cursor);
                let indent = text[line.start..first_non_blank(text, cursor)].to_owned();
                let (to, typed, back) = match at {
                    InsertAt::Cursor | InsertAt::Over => (cursor, String::new(), 0),
                    InsertAt::Column => (line.start, String::new(), 0),
                    InsertAt::After => (next(text, cursor).min(line.end), String::new(), 0),
                    InsertAt::LineStart => (first_non_blank(text, cursor), String::new(), 0),
                    InsertAt::LineEnd => (line.end, String::new(), 0),
                    InsertAt::LineBelow => (line.end, format!("\n{indent}"), 0),
                    InsertAt::LineAbove => (line.start, format!("{indent}\n"), 1),
                    InsertAt::Start => (self.selection(text, false).0.start, String::new(), 0),
                    InsertAt::End => (self.selection(text, false).0.end, String::new(), 0),
                    InsertAt::Last => (self.places.inserted.unwrap_or(cursor), String::new(), 0),
                };
                edit.break_history_group();
                edit.set_caret(to);
                if !typed.is_empty() {
                    edit.insert(&typed);
                    edit.set_caret(edit.focus - back);
                }
                let opens = matches!(at, InsertAt::LineBelow | InsertAt::LineAbove);
                let over = at == InsertAt::Over;
                self.insert_mode(edit, if opens || over { 1 } else { times }, opens);
                self.over = over;
                opens
            }
            Command::Replace(to) if self.mode == Mode::VisualBlock => self.replace_block(edit, to),
            Command::Replace(to) => {
                let text = &edit.text;
                if self.mode.visual() {
                    let range = self.selection(text, false).0;
                    let replaced = map_chars(&text[range.clone()], |_| to.to_string());
                    self.mode = Mode::Normal;
                    self.cursor = range.start;
                    return replace(edit, range, &replaced);
                }
                let mut end = self.cursor;
                for _ in 0..times {
                    if end >= line_end(text, self.cursor) {
                        return false;
                    }
                    end = next(text, end);
                }
                let start = self.cursor;
                if to == '\n' {
                    self.cursor = start + 1;
                    return replace(edit, start..end, "\n");
                }
                self.cursor = start + to.len_utf8() * (times - 1);
                replace(edit, start..end, &to.to_string().repeat(times))
            }
            Command::Toggle => {
                let text = &edit.text;
                let line = line_end(text, self.cursor);
                let mut end = self.cursor;
                for _ in 0..times {
                    if end >= line {
                        break;
                    }
                    end = next(text, end);
                }
                let range = self.cursor..end;
                let toggled = recase(Operator::Toggle, &text[range.clone()]);
                let cursor = range.start + toggled.len();
                let edited = replace(edit, range, &toggled);
                self.cursor = clamp(&edit.text, cursor);
                edited
            }
            Command::Paste(before, indented) => self.put(memory, edit, before, indented, times),
            Command::Add(by) => {
                let line = line_start(&edit.text, self.cursor);
                let row = &edit.text[line..line_end(&edit.text, line)];
                let by = by * times as i64;
                let Some((range, number)) = format::add(row, self.cursor - line, by) else {
                    return false;
                };
                let start = line + range.start;
                self.cursor = start + number.len() - 1;
                replace(edit, start..line + range.end, &number)
            }
            Command::Type => self.type_register(memory, edit),
            Command::SelectMatch(back) => {
                let reversed = memory.search.as_ref().is_some_and(|search| search.back);
                if let Some(found) = self.next_match(memory, &edit.text, back, times) {
                    let last = prev(&edit.text, found.end).max(found.start);
                    let back = back != reversed;
                    if !self.mode.visual() {
                        self.anchor = if back { last } else { found.start };
                    }
                    self.mode = Mode::Visual;
                    self.cursor = if back { found.start } else { last };
                }
                false
            }
            Command::Join(spaced) => {
                let text = &edit.text;
                let (start, joins) = if self.mode.visual() {
                    let range = self.selection(text, true).0;
                    let breaks = text[range.clone()].matches('\n').count();
                    (range.start, breaks.max(1))
                } else {
                    (self.cursor, times.max(2) - 1)
                };
                self.mode = Mode::Normal;
                let from = line_end(text, start);
                let mut joined = String::new();
                let (mut end, mut cursor) = (from, None);
                for _ in 0..joins {
                    let Some(line) = next_line(text, end) else {
                        break;
                    };
                    let start = if spaced {
                        first_non_blank(text, line)
                    } else {
                        line
                    };
                    let rest = start..line_end(text, line);
                    let last = joined
                        .chars()
                        .next_back()
                        .or_else(|| text[..from].chars().next_back());
                    cursor = Some(from + joined.len());
                    let space = spaced
                        && !rest.is_empty()
                        && last.is_some_and(|c| !c.is_whitespace())
                        && !text[rest.clone()].starts_with(')');
                    if space {
                        joined.push(' ');
                    }
                    joined.push_str(&text[rest.clone()]);
                    end = rest.end;
                }
                let Some(cursor) = cursor else {
                    return false;
                };
                let edited = replace(edit, from..end, &joined);
                self.cursor = clamp(&edit.text, cursor);
                edited
            }
            Command::Visual(mode) => {
                if self.mode == mode {
                    self.mode = Mode::Normal;
                    self.cursor = clamp(&edit.text, self.cursor);
                } else {
                    if !self.mode.visual() {
                        self.anchor = self.cursor;
                    }
                    self.mode = mode;
                }
                false
            }
            Command::Select(kind, around) => {
                if let Some((range, lines)) = object(&edit.text, self.cursor, kind, around)
                    .filter(|(range, _)| !range.is_empty())
                {
                    if self.anchor == self.cursor {
                        self.anchor = range.start;
                    }
                    self.cursor = prev(&edit.text, range.end).max(range.start);
                    if lines {
                        self.mode = Mode::VisualLine;
                    }
                }
                false
            }
            Command::SwapEnds(columns) => {
                if columns && self.mode == Mode::VisualBlock {
                    self.swap_columns(&edit.text);
                } else {
                    std::mem::swap(&mut self.anchor, &mut self.cursor);
                }
                false
            }
            Command::Reselect => {
                if let Some(visual) = self.places.visual {
                    self.mode = visual.mode;
                    self.anchor = clamp(&edit.text, visual.anchor);
                    self.cursor = clamp(&edit.text, visual.cursor);
                    self.column = visual.column;
                }
                false
            }
            Command::Scroll(_) => {
                if let Some(Answer::Place(at)) = self.answer {
                    self.cursor = clamp(&edit.text, at);
                }
                false
            }
            Command::Mark(name) => {
                self.places.mark(name, self.cursor);
                false
            }
            Command::Jump(by) => {
                let by = by * times as isize;
                if let Some(to) = self.places.jump(&edit.text, self.cursor, by) {
                    self.cursor = clamp(&edit.text, to);
                }
                false
            }
            Command::Record(name) => {
                if name.is_ascii_alphanumeric() && memory.playing.is_empty() {
                    let lower = name.to_ascii_lowercase();
                    let steps = memory.macros.get(&lower);
                    // A capital adds to what there is.
                    let steps = steps.filter(|_| lower != name).cloned();
                    memory.recording = Some((lower, steps.unwrap_or_default()));
                }
                false
            }
            Command::Undo
            | Command::Redo
            | Command::Repeat
            | Command::Place(..)
            | Command::Play(_)
            | Command::Ex(_) => false,
        }
    }

    fn operate(
        &mut self,
        memory: &mut Memory,
        edit: &mut TextEdit,
        op: Operator,
        area: Area,
        levels: usize,
    ) -> bool {
        let Area {
            range,
            lines,
            start,
        } = area;
        self.mode = Mode::Normal;
        self.places.edited = Some(range.start);
        let text = &edit.text;
        if matches!(op, Operator::Delete | Operator::Change | Operator::Yank)
            && (lines || !range.is_empty())
        {
            let mut kept = text[range.clone()].to_owned();
            if lines {
                kept.push('\n');
            }
            let register = Register {
                text: kept,
                lines,
                block: false,
            };
            self.store(memory, register, op);
        }
        match op {
            Operator::Yank => {
                self.cursor = clamp(text, start);
                false
            }
            Operator::Delete if lines => {
                let cut = match next_line(text, range.end) {
                    Some(after) => range.start..after,
                    None if range.start > 0 => prev(text, range.start)..range.end,
                    None => range.clone(),
                };
                let edited = replace(edit, cut, "");
                let line = range.start.min(edit.text.len());
                self.cursor = clamp(&edit.text, first_non_blank(&edit.text, line));
                edited
            }
            Operator::Delete => {
                let edited = replace(edit, range.clone(), "");
                self.cursor = clamp(&edit.text, range.start);
                edited
            }
            Operator::Change => {
                let mut range = range;
                if lines {
                    // The indentation stays.
                    range.start = first_non_blank(text, range.start).min(range.end);
                }
                edit.break_history_group();
                let edited = replace(edit, range.clone(), "");
                edit.set_caret(range.start);
                self.insert_mode(edit, 1, lines);
                edited
            }
            Operator::Indent | Operator::Outdent => {
                let range = line_start(text, range.start)..line_end(text, range.end);
                let shifted = text[range.clone()]
                    .split('\n')
                    .map(|line| shift(line, op == Operator::Indent, levels))
                    .collect::<Vec<_>>()
                    .join("\n");
                let edited = replace(edit, range.clone(), &shifted);
                self.cursor = clamp(&edit.text, first_non_blank(&edit.text, range.start));
                edited
            }
            Operator::Wrap(stays) => {
                let range = line_start(text, range.start)..line_end(text, range.end);
                let wrapped = format::wrap(&text[range.clone()]);
                let last = range.start + wrapped.rfind('\n').map_or(0, |newline| newline + 1);
                let edited = replace(edit, range, &wrapped);
                self.cursor = clamp(&edit.text, if stays { self.cursor } else { last });
                edited
            }
            Operator::Lower | Operator::Upper | Operator::Toggle | Operator::Rot13 => {
                let changed = recase(op, &text[range.clone()]);
                let edited = replace(edit, range, &changed);
                self.cursor = clamp(&edit.text, start);
                edited
            }
        }
    }

    /// Keeps what `op` took in the register that was chosen, and where `p` finds it.
    fn store(&mut self, memory: &mut Memory, taken: Register, op: Operator) {
        let registers = &mut memory.registers;
        let taken = match self.register {
            Some('_') => return,
            None | Some('"') => {
                if op == Operator::Yank {
                    registers.insert('0', taken.clone());
                } else if taken.text.contains('\n') {
                    for number in (b'2'..=b'9').rev().map(char::from) {
                        let before = char::from(number as u8 - 1);
                        if let Some(register) = registers.remove(&before) {
                            registers.insert(number, register);
                        }
                    }
                    registers.insert('1', taken.clone());
                } else {
                    registers.insert('-', taken.clone());
                }
                taken
            }
            Some('+' | '*') => {
                self.copied = Some(taken.text.clone());
                registers.insert('+', taken.clone());
                taken
            }
            Some(name) => {
                let lower = name.to_ascii_lowercase();
                let taken = match registers.remove(&lower).filter(|_| lower != name) {
                    Some(mut kept) => {
                        // Lines stay lines, whatever is added.
                        if taken.lines != kept.lines && !kept.text.ends_with('\n') {
                            kept.text.push('\n');
                        }
                        kept.text.push_str(&taken.text);
                        kept.lines |= taken.lines;
                        if kept.lines && !kept.text.ends_with('\n') {
                            kept.text.push('\n');
                        }
                        kept.block &= taken.block;
                        kept
                    }
                    None => taken,
                };
                registers.insert(lower, taken.clone());
                taken
            }
        };
        registers.insert('"', taken);
    }

    /// The register that was chosen, or the last text taken.
    fn chosen(&self, memory: &Memory) -> Option<Register> {
        let name = match self.register.unwrap_or('"') {
            '*' => '+',
            name => name.to_ascii_lowercase(),
        };
        memory.registers.get(&name).cloned()
    }

    fn put(
        &mut self,
        memory: &mut Memory,
        edit: &mut TextEdit,
        before: bool,
        indented: bool,
        times: usize,
    ) -> bool {
        let Some(mut register) = self.chosen(memory) else {
            return false;
        };
        if indented {
            let line = line_start(&edit.text, self.cursor);
            let end = line_end(&edit.text, line);
            register.text = format::indent_like(&register.text, &edit.text[line..end]);
        }
        if self.mode == Mode::VisualBlock {
            let steps = self.before(edit);
            let taken = self.cut_block(edit);
            self.put_beside(edit, &register, true, times);
            join_steps(edit, &steps);
            if !before {
                memory.registers.insert('"', taken);
            }
            return edit.text != steps.0;
        }
        let text = &edit.text;
        if self.mode.visual() {
            let (range, lines) = self.selection(text, false);
            let mut taken = text[range.clone()].to_owned();
            if lines {
                taken.push('\n');
            }
            // Only `P` keeps what it pastes.
            if !before {
                let taken = Register {
                    text: taken,
                    lines,
                    block: false,
                };
                memory.registers.insert('"', taken);
            }
            let mut pasted = register.text.repeat(times);
            self.mode = Mode::Normal;
            let mut start = range.start;
            if register.lines {
                if lines {
                    pasted.pop();
                } else {
                    pasted.insert(0, '\n');
                    start += 1;
                }
            }
            let end = range.start + pasted.len();
            let edited = replace(edit, range, &pasted);
            self.cursor = if register.lines {
                clamp(&edit.text, first_non_blank(&edit.text, start))
            } else {
                clamp(&edit.text, prev(&edit.text, end).max(start))
            };
            return edited;
        }
        self.put_beside(edit, &register, before, times)
    }

    fn put_beside(
        &mut self,
        edit: &mut TextEdit,
        register: &Register,
        before: bool,
        times: usize,
    ) -> bool {
        let text = &edit.text;
        let mut pasted = register.text.repeat(times);
        if register.lines {
            let (at, start) = if before {
                let start = line_start(text, self.cursor);
                (start, start)
            } else {
                match next_line(text, self.cursor) {
                    Some(line) => (line, line),
                    None => {
                        pasted.pop();
                        pasted.insert(0, '\n');
                        (text.len(), text.len() + 1)
                    }
                }
            };
            let edited = replace(edit, at..at, &pasted);
            self.cursor = clamp(&edit.text, first_non_blank(&edit.text, start));
            return edited;
        }
        let at = if before {
            self.cursor
        } else {
            next(text, self.cursor).min(line_end(text, self.cursor))
        };
        if register.block {
            let edited = Self::put_block(edit, &register.text, at, times);
            self.cursor = clamp(&edit.text, at);
            return edited;
        }
        let edited = replace(edit, at..at, &pasted);
        // On the last character, or where text of several lines starts.
        self.cursor = if pasted.contains('\n') {
            clamp(&edit.text, at)
        } else {
            clamp(&edit.text, prev(&edit.text, at + pasted.len()).max(at))
        };
        edited
    }
}

/// Whether `Ctrl-o` goes back to before `motion`.
fn jumps(motion: &Motion) -> bool {
    matches!(
        motion,
        Motion::Line(_)
            | Motion::Pair
            | Motion::Paragraph(_)
            | Motion::Screen(_)
            | Motion::Symbol(..)
            | Motion::Mark(..)
            | Motion::Search(..)
            | Motion::SearchAgain(_)
            | Motion::SearchWord(..)
    )
}

fn reach_of(find: Find) -> Reach {
    if find.back {
        Reach::Exclusive
    } else {
        Reach::Inclusive
    }
}

/// The start of the word after the space at `at`.
fn word_after(text: &str, at: usize, big: bool) -> usize {
    if class(text, at, big) == Class::Space {
        word(text, at, WordTo::Next, big)
    } else {
        at
    }
}

/// Replaces `range` as one undo step. Returns whether the text changed.
fn replace(edit: &mut TextEdit, range: Range<usize>, with: &str) -> bool {
    if edit.text[range.clone()] == *with {
        return false;
    }
    edit.set_selection(range.start, range.end);
    edit.insert(with);
    true
}

/// Makes one undo step of what was done since `before`, however it was typed.
fn join_steps(edit: &mut TextEdit, (before, cursor, steps): &(String, usize, usize)) {
    if edit.text == *before {
        let undone = edit.history_len().0.saturating_sub(*steps);
        for _ in 0..undone {
            edit.undo();
        }
        // A full history has dropped as many steps as it took.
        if edit.text != *before {
            for _ in 0..undone {
                edit.redo();
            }
        }
        return;
    }
    let (after, focus) = (edit.text.clone(), edit.focus);
    let mut undone = 0;
    while edit.text != *before && edit.history_len().0 > 0 {
        edit.undo();
        undone += 1;
    }
    if edit.text != *before {
        // The history does not go back that far.
        for _ in 0..undone {
            edit.redo();
        }
    } else {
        let (start, tail) = changed(before, &after);
        edit.set_caret(*cursor);
        edit.undo_group(|edit| {
            edit.set_selection(start, before.len() - tail);
            edit.insert(&after[start..after.len() - tail]);
        });
    }
    edit.set_caret(focus);
}

fn shift(line: &str, more: bool, levels: usize) -> String {
    if more {
        return if line.trim().is_empty() {
            line.to_owned()
        } else {
            INDENT.repeat(levels) + line
        };
    }
    let mut line = line;
    for _ in 0..levels {
        line = line
            .strip_prefix('\t')
            .or_else(|| line.strip_prefix(INDENT))
            .or_else(|| line.strip_prefix(' '))
            .unwrap_or(line);
    }
    line.to_owned()
}

fn recase(op: Operator, text: &str) -> String {
    map_chars(text, |c| match op {
        Operator::Lower => c.to_lowercase().collect(),
        Operator::Upper => c.to_uppercase().collect(),
        Operator::Rot13 => format::rot13(c).to_string(),
        _ if c.is_uppercase() => c.to_lowercase().collect(),
        _ => c.to_uppercase().collect(),
    })
}

/// Maps the characters of `text`, leaving its line breaks.
fn map_chars(text: &str, map: impl Fn(char) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\n' {
            out.push(c);
        } else {
            out.push_str(&map(c));
        }
    }
    out
}
