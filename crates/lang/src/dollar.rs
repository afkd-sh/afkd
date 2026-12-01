//! Where each `#{…}` of a `$` line stands in the shell's quoting (reference §4.10), so its value
//! can be quoted for that place: as a word of its own, or as text inside the `"…"` or `'…'` it
//! is written in. The line is read in one forward pass, as POSIX sh, bash and dash all read it:
//! its quotes, escapes, line continuations, comment, here-documents, and the `$(…)`, `${…}`,
//! `$[…]` and backtick frames that nest a reading of their own. A `#{…}` inside a frame, or in
//! any other place where a quoted value could still run, is refused.
//!
//! Wherever the shells read a line differently, or reading it needs more than this pass keeps,
//! the pass stops, and every later `#{…}` takes the refusal of the place it stopped in. Only a
//! `#{…}` at the top level is ever placed, so a frame read wrong refuses a value rather than
//! misquoting it. The pass never recurses and never looks ahead, so a `\` and a line break
//! between two characters, which the shell deletes, cannot hide one from the other.

use std::mem;

use serde::{Deserialize, Serialize};

use crate::lexer::Segment;

/// The quote a `#{…}` stands in on a `$` line, which its value is written for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Quote {
    /// Outside any quote: the value is a word of its own, single-quoted.
    Bare,
    /// Inside `"…"`: the value is text with a `\` before each `$`, backtick, `"` and `\`.
    Double,
    /// Inside `'…'`: the value is text with each `'` written `'\''`.
    Single,
}

/// `text` as exactly one `/bin/sh` word: single-quoted, each `'` written `'\''`
/// (§7.11). The empty string is `''`, still one word.
#[must_use]
pub fn shell_quote(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('\'');
    for c in text.chars() {
        if c == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(c);
        }
    }
    quoted.push('\'');
    quoted
}

/// `text` written for the quote a `$` line's `#{…}` stands in (§7.11), so the shell reads it
/// back as exactly that text. Outside quotes it is one word, as [`shell_quote`] writes it.
/// Inside the author's `"…"` it takes a `\` before each `$`, backtick, `"` and `\`, and inside
/// their `'…'` each `'` is written `'\''`; the author's own quotes surround either.
#[must_use]
pub fn shell_quote_in(text: &str, quote: Quote) -> String {
    match quote {
        Quote::Bare => shell_quote(text),
        Quote::Double => {
            let mut quoted = String::with_capacity(text.len());
            for c in text.chars() {
                if matches!(c, '$' | '`' | '"' | '\\') {
                    quoted.push('\\');
                }
                quoted.push(c);
            }
            quoted
        }
        Quote::Single => text.replace('\'', "'\\''"),
    }
}

/// A place on a `$` line where a `#{…}`'s value could run as code however it is quoted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Inside a `$(…)` or a `$((…))`.
    Substitution,
    /// Inside a `${…}`.
    Parameter,
    /// Inside bash's `$[…]`.
    Arithmetic,
    /// Inside backticks.
    Backticks,
    /// Inside bash's `$'…'` or `$"…"`, by the quote that follows the `$`.
    DollarQuote(char),
    /// Right after a `\` that escapes it.
    Backslash,
    /// Right after an unescaped `$`.
    Dollar,
    /// Right after a `$` and a name inside `"…"`, which a value could run on into.
    Name,
    /// In a shell comment, or anywhere after one.
    Comment,
    /// In or after a here-document's body.
    HereDocument,
}

impl Refusal {
    /// The place, as the error names it after the `#{…}`.
    pub(crate) fn place(self) -> &'static str {
        match self {
            Self::Substitution => "inside `$(…)`",
            Self::Parameter => "inside `${…}`",
            Self::Arithmetic => "inside `$[…]`",
            Self::Backticks => "inside backticks",
            Self::DollarQuote('"') => "inside `$\"…\"`",
            Self::DollarQuote(_) => "inside `$'…'`",
            Self::Backslash => "right after a `\\`",
            Self::Dollar => "right after a `$`",
            Self::Name => "right after a `$name` inside `\"…\"`",
            Self::Comment => "after a `#` that starts a shell comment",
            Self::HereDocument => "in or after a here-document",
        }
    }

    /// The hint that moves `written`, the `#{…}` as written, out of the place.
    pub(crate) fn hint(self, written: &str) -> String {
        let first = "set a shell variable to it first and read that inside, as in";
        match self {
            Self::Substitution | Self::Backticks => {
                format!("{first} `$ v={written}; echo \"$(basename \"$v\")\"`")
            }
            Self::Parameter => format!("{first} `$ v={written}; echo \"${{v%.txt}}\"`"),
            Self::Arithmetic => format!("{first} `$ v={written}; echo \"$((v + 1))\"`"),
            Self::DollarQuote(_) => "write the text in plain '…' or \"…\" quotes, where a `$` \
                                     line quotes the value for the quote it stands in"
                .to_owned(),
            Self::Backslash => "drop the `\\`: a `$` line quotes the value for where it \
                                stands, so nothing in it needs escaping"
                .to_owned(),
            Self::Dollar => format!(
                "write the `$` as `\\$` for a literal one, as in `\\${written}`: a `$` before \
                 the value would read it as a variable"
            ),
            Self::Name => format!(
                "write the name in braces, as in `\"${{name}}{written}\"`: a value that starts \
                 with a letter, a digit or `_` would run on into the name"
            ),
            Self::Comment => "move it before the comment's `#`: the comment ends at the first \
                              line break, in the value or on the line, and what follows runs \
                              as a command"
                .to_owned(),
            Self::HereDocument => format!(
                "set a shell variable to it before the `<<` and read that in the body, as in \
                 `$ v={written}; cat <<E` with `$v` in it: the body expands what it holds"
            ),
        }
    }
}

/// A piece of a `$` line's text: shell text, or where a `#{…}` stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Piece<'s> {
    /// Shell text, a continued line's `\` and line break included.
    Text(&'s str),
    /// One `#{…}`.
    Interp,
}

impl<'s> From<&'s Segment> for Piece<'s> {
    fn from(segment: &'s Segment) -> Self {
        match segment {
            Segment::Text(text) => Self::Text(text),
            Segment::Interp(_) => Self::Interp,
        }
    }
}

/// The place of each [`Piece::Interp`] in `pieces`, a `$` line's text in order: the quote its
/// value is written for, or why it cannot be.
pub fn places<'s>(pieces: impl IntoIterator<Item = Piece<'s>>) -> Vec<Result<Quote, Refusal>> {
    let mut scan = Scan::new();
    let mut out = Vec::new();
    for piece in pieces {
        match piece {
            Piece::Text(text) => text.chars().for_each(|c| scan.char(c)),
            Piece::Interp => out.push(scan.interp()),
        }
    }
    out
}

/// The quote the text stands in, within one context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Within {
    Bare,
    Double,
    Single,
    /// bash's `$'…'`, which reads `\` escapes.
    AnsiC,
    /// bash's `$"…"`, read as `"…"`.
    Locale,
}

/// A context of its own reading: the line's top level, or a frame nested in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Frame {
    Top,
    /// `$(…)`, with its open `(`s; `arith` for `$((…))`, and `fresh` until it reads a first
    /// character.
    Subst {
        depth: usize,
        arith: bool,
        fresh: bool,
    },
    /// `${…}`; `in_double` when it opened inside `"…"`.
    Param {
        in_double: bool,
    },
    /// `$[…]`, with its open `[`s.
    Bracket {
        depth: usize,
    },
    Backtick,
}

/// What the unescaped `<`s outside quotes read so far open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Redirect {
    None,
    /// The last character read was one.
    Lt,
    /// A `<<` was read, so an unescaped line break may start a here-document's body.
    HereDoc,
}

impl Redirect {
    /// Forgets a `<` the last character read was. Returns whether it was one.
    fn forget_lt(&mut self) -> bool {
        let lt = *self == Self::Lt;
        if lt {
            *self = Self::None;
        }
        lt
    }
}

/// What the unescaped text read so far ends in, which the character after it reads on from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tail {
    Other,
    /// A `$`, which waits for the character after it.
    Dollar,
    /// A `$` and a parameter's name, which runs on while the characters after it are a name's.
    Name,
}

/// One context: its frame, the quote inside it, and where its current word stands.
#[derive(Debug)]
struct Ctx {
    frame: Frame,
    within: Within,
    /// The next character starts a word.
    word_start: bool,
    /// In a `$(…)`, how many characters of `case` the current word has matched; `None` once
    /// it can no longer be the reserved word.
    case: Option<usize>,
}

impl Ctx {
    fn new(frame: Frame) -> Self {
        Self {
            frame,
            within: Within::Bare,
            word_start: true,
            case: Some(0),
        }
    }

    /// Ends the current word as text inside it would: no word starts, and none is `case`.
    fn mid_word(&mut self) {
        self.word_start = false;
        self.case = None;
    }
}

/// The reading so far.
#[derive(Debug)]
struct Scan {
    /// The top level, then each open frame, innermost last.
    ctxs: Vec<Ctx>,
    /// A `\` waits for the character it escapes.
    escaped: bool,
    /// What the unescaped text read so far ends in.
    tail: Tail,
    /// What the unescaped `<`s outside quotes read so far open.
    redirect: Redirect,
    /// The top level ended in a comment or a here-document, and is read no further.
    ended: Option<Refusal>,
    /// The reading stopped inside a frame or a `$'…'`, and reads no further.
    stopped: bool,
}

impl Scan {
    fn new() -> Self {
        Self {
            ctxs: vec![Ctx::new(Frame::Top)],
            escaped: false,
            tail: Tail::Other,
            redirect: Redirect::None,
            ended: None,
            stopped: false,
        }
    }

    fn cur(&mut self) -> &mut Ctx {
        let last = self.ctxs.len() - 1;
        &mut self.ctxs[last]
    }

    fn backtick_open(&self) -> bool {
        self.ctxs.iter().any(|ctx| ctx.frame == Frame::Backtick)
    }

    fn push(&mut self, frame: Frame) {
        self.cur().mid_word();
        self.ctxs.push(Ctx::new(frame));
    }

    fn pop(&mut self) {
        self.ctxs.pop();
    }

    /// Stops at the top level with `refusal`, or inside a frame.
    fn end(&mut self, refusal: Refusal) {
        if self.ctxs.len() == 1 {
            self.ended = Some(refusal);
        } else {
            self.stopped = true;
        }
    }

    /// Reads one character of shell text.
    fn char(&mut self, c: char) {
        if self.stopped || self.ended.is_some() {
            return;
        }
        if self.escaped {
            self.escaped = false;
            // A `\` and a line break are deleted before anything else is read.
            if c == '\n' {
                return;
            }
            self.tail = Tail::Other;
            self.redirect.forget_lt();
            self.unfresh();
            let cur = self.cur();
            cur.mid_word();
            if cur.within == Within::AnsiC && c == '\'' {
                self.stopped = true;
            }
            return;
        }
        // A `\` may start a continuation, which leaves what waits for the next character.
        let fresh = c != '\\' && self.unfresh();
        if c != '\\' && self.tail == Tail::Name && !in_name(c) {
            self.tail = Tail::Other;
        }
        let lt = self.redirect.forget_lt();
        let within = self.cur().within;
        if self.tail == Tail::Dollar && c != '\\' && self.opened_by_dollar(c, within) {
            return;
        }
        self.quoted(c, within, lt, fresh);
    }

    /// Reads `c` right after an unescaped `$`, inside the quote `within`. Returns whether it
    /// opened a frame or a quote, which takes it.
    fn opened_by_dollar(&mut self, c: char, within: Within) -> bool {
        if matches!(within, Within::Single | Within::AnsiC) {
            return false;
        }
        self.tail = Tail::Other;
        let in_double = matches!(within, Within::Double | Within::Locale);
        let frame = match c {
            '(' => Frame::Subst {
                depth: 0,
                arith: false,
                fresh: true,
            },
            '{' => Frame::Param { in_double },
            '[' => Frame::Bracket { depth: 0 },
            // Inside `"…"`, a `$` before a quote is text.
            '\'' if within == Within::Bare => {
                self.cur().within = Within::AnsiC;
                return true;
            }
            '"' if within == Within::Bare => {
                self.cur().within = Within::Locale;
                return true;
            }
            _ if in_name(c) && !c.is_ascii_digit() => {
                self.tail = Tail::Name;
                return false;
            }
            _ => return false,
        };
        self.push(frame);
        true
    }

    /// Reads `c`, unescaped, inside the quote `within`; `lt` when an unescaped `<` came
    /// before it, and `fresh` when it is the first character of a `$(…)`.
    fn quoted(&mut self, c: char, within: Within, lt: bool, fresh: bool) {
        match within {
            Within::Single | Within::AnsiC => match c {
                '\'' => self.close_quote(),
                '\\' if within == Within::AnsiC => self.escaped = true,
                '`' if self.backtick_open() => self.stopped = true,
                _ => {}
            },
            Within::Double | Within::Locale => match c {
                '"' => self.close_quote(),
                '\\' => self.escaped = true,
                '$' => self.tail = Tail::Dollar,
                '`' if self.backtick_open() => self.stopped = true,
                '`' => self.push(Frame::Backtick),
                _ => {}
            },
            Within::Bare => self.bare(c, lt, fresh),
        }
    }

    /// Reads `c`, unescaped, outside quotes.
    fn bare(&mut self, c: char, lt: bool, fresh: bool) {
        let frame = self.cur().frame;
        match c {
            '\\' => {
                self.escaped = true;
                if lt {
                    self.redirect = Redirect::Lt;
                }
                return;
            }
            '$' => {
                self.tail = Tail::Dollar;
                self.cur().mid_word();
                return;
            }
            '\'' | '"' => {
                let stops = match frame {
                    Frame::Subst { arith, .. } => arith,
                    Frame::Bracket { .. } => true,
                    Frame::Param { in_double } => in_double,
                    Frame::Top | Frame::Backtick => false,
                };
                if stops {
                    self.stopped = true;
                } else {
                    let cur = self.cur();
                    cur.within = if c == '"' {
                        Within::Double
                    } else {
                        Within::Single
                    };
                    cur.mid_word();
                }
                return;
            }
            '`' => {
                if frame == Frame::Backtick {
                    self.pop();
                } else if self.backtick_open() {
                    self.stopped = true;
                } else {
                    self.push(Frame::Backtick);
                }
                return;
            }
            _ => {}
        }
        match (&mut self.cur().frame, c) {
            (Frame::Subst { depth, arith, .. }, '(') if fresh => {
                *arith = true;
                *depth = 1;
            }
            (Frame::Subst { depth, .. }, '(') | (Frame::Bracket { depth }, '[') => *depth += 1,
            (Frame::Subst { depth: 0, .. }, ')')
            | (Frame::Bracket { depth: 0 }, ']')
            | (Frame::Param { .. }, '}') => {
                self.pop();
                return;
            }
            (Frame::Subst { depth, .. }, ')') | (Frame::Bracket { depth }, ']') => *depth -= 1,
            // dash reads `$[` as text, so a parenthesis in one counts toward an outer `$(…)`
            // there, where bash's does not; and bash counts the braces in a `${…}`, where
            // dash does not.
            (Frame::Bracket { .. }, '(' | ')') | (Frame::Param { .. }, '{') => {
                self.stopped = true;
                return;
            }
            // No word starts, and no comment either, inside `${…}`: `${#x}`, `${u:-a #b}`.
            (Frame::Param { .. }, _) => return,
            _ => {}
        }
        self.word(c, lt);
    }

    /// Tracks the words `c` starts and ends, in a context other than a `${…}`.
    fn word(&mut self, c: char, lt: bool) {
        let cur = self.cur();
        if c == '#' && cur.word_start {
            self.end(Refusal::Comment);
            return;
        }
        if c == '<' {
            self.redirect = if lt || self.redirect == Redirect::HereDoc {
                Redirect::HereDoc
            } else {
                Redirect::Lt
            };
        }
        if c == '\n' && self.redirect == Redirect::HereDoc {
            self.end(Refusal::HereDocument);
            return;
        }
        let cur = self.cur();
        if matches!(
            c,
            ' ' | '\t' | '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>'
        ) {
            // A `case` pattern's `)` closes no `$(…)`, so a `case` in one stops the reading.
            if matches!(cur.frame, Frame::Subst { .. }) && cur.case == Some(4) {
                self.stopped = true;
                return;
            }
            cur.word_start = true;
            cur.case = Some(0);
        } else {
            cur.word_start = false;
            cur.case = cur
                .case
                .filter(|&n| "case".chars().nth(n) == Some(c))
                .map(|n| n + 1);
        }
    }

    /// Closes the quote the current context is in.
    fn close_quote(&mut self) {
        let cur = self.cur();
        cur.within = Within::Bare;
        cur.mid_word();
    }

    /// Marks the current `$(…)` as having read a character. Returns whether it had read
    /// none.
    fn unfresh(&mut self) -> bool {
        match &mut self.cur().frame {
            Frame::Subst { fresh, .. } => mem::take(fresh),
            _ => false,
        }
    }

    /// The place of a `#{…}` here, after which its value stands as text inside a word.
    fn interp(&mut self) -> Result<Quote, Refusal> {
        let place = if let Some(refusal) = self.ended {
            Err(refusal)
        } else if let Some(frame) = self.ctxs.get(1) {
            Err(match frame.frame {
                Frame::Subst { .. } => Refusal::Substitution,
                Frame::Param { .. } => Refusal::Parameter,
                Frame::Bracket { .. } => Refusal::Arithmetic,
                Frame::Backtick => Refusal::Backticks,
                Frame::Top => unreachable!("the top level is never a frame"),
            })
        } else {
            match self.ctxs[0].within {
                Within::AnsiC => Err(Refusal::DollarQuote('\'')),
                Within::Locale => Err(Refusal::DollarQuote('"')),
                _ if self.escaped => Err(Refusal::Backslash),
                _ if self.tail == Tail::Dollar => Err(Refusal::Dollar),
                Within::Double if self.tail == Tail::Name => Err(Refusal::Name),
                Within::Bare => Ok(Quote::Bare),
                Within::Double => Ok(Quote::Double),
                Within::Single => Ok(Quote::Single),
            }
        };
        self.escaped = false;
        self.tail = Tail::Other;
        self.redirect.forget_lt();
        self.unfresh();
        self.cur().mid_word();
        place
    }
}

/// Whether `c` may stand in a parameter's name after its first character. A name is ASCII to
/// POSIX, but bash reads its letters by the locale, so any other character counts too.
fn in_name(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || !c.is_ascii()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_is_quoted_for_the_place_it_stands_in() {
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote("日本 $HOME"), "'日本 $HOME'");
        assert_eq!(shell_quote_in("a b", Quote::Bare), "'a b'");
        assert_eq!(
            shell_quote_in("$x `y` \"z\" \\ 日本", Quote::Double),
            "\\$x \\`y\\` \\\"z\\\" \\\\ 日本"
        );
        assert_eq!(shell_quote_in("it's $x", Quote::Single), "it'\\''s $x");
    }

    /// The places of the `#{x}`s in `line`, each `#{…}` a [`Piece::Interp`].
    fn read(line: &str) -> Vec<Result<Quote, Refusal>> {
        let mut pieces = Vec::new();
        let mut rest = line;
        while let Some(at) = rest.find("#{") {
            pieces.push(Piece::Text(&rest[..at]));
            pieces.push(Piece::Interp);
            let end = rest[at..].find('}').expect("a #{…} closes") + at + 1;
            rest = &rest[end..];
        }
        pieces.push(Piece::Text(rest));
        places(pieces)
    }

    fn one(line: &str) -> Result<Quote, Refusal> {
        let places = read(line);
        assert_eq!(places.len(), 1, "{line:?} holds one #{{…}}");
        places[0]
    }

    #[test]
    fn a_value_is_quoted_for_the_quote_it_stands_in() {
        for (line, quote) in [
            ("echo #{x}", Quote::Bare),
            ("notify \"tests failed: #{x} 日本\"", Quote::Double),
            ("echo '日本 #{x} ✓'", Quote::Single),
            ("echo \"it's #{x}\"", Quote::Double),
            ("echo 'say \"#{x}\"'", Quote::Single),
            ("echo \\\"#{x}", Quote::Bare),
            ("echo \\\\#{x}", Quote::Bare),
            ("echo \\$#{x}", Quote::Bare),
            ("echo '$#{x}'", Quote::Single),
            ("echo '$(#{x})'", Quote::Single),
            ("echo '\\#{x}'", Quote::Single),
            ("echo \"$(date) #{x}\"", Quote::Double),
            ("echo $((1 + 2)) #{x}", Quote::Bare),
            ("echo $[1 + 2] #{x}", Quote::Bare),
            ("echo $(echo \")\") #{x}", Quote::Bare),
            ("echo ${u:-\"}\"} #{x}", Quote::Bare),
            ("echo `echo \\`date\\`` #{x}", Quote::Bare),
            ("echo a#b #{x}", Quote::Bare),
            ("echo --name=\"#{x}\"", Quote::Double),
            ("make \\\n  #{x}", Quote::Bare),
            ("echo \"a$'b\" '#{x}'", Quote::Single),
            ("echo \"cost $\" #{x}", Quote::Bare),
            ("echo \"a$\" \"#{x}\"", Quote::Double),
            ("echo ${u:-a #b} #{x}", Quote::Bare),
            ("echo ${#u} #{x}", Quote::Bare),
            ("echo $( (echo a) ) #{x}", Quote::Bare),
            ("echo $(echo ')') #{x}", Quote::Bare),
            ("echo \"`echo a`\" \"#{x}\"", Quote::Double),
            ("cat <#{x}", Quote::Bare),
            ("cat <<< #{x}", Quote::Bare),
            ("echo 'a\\\nb' #{x}", Quote::Bare),
            ("echo \"a\\\\\nb\" #{x}", Quote::Bare),
            ("echo $(echo cases) #{x}", Quote::Bare),
            ("echo $(echo \"case\") #{x}", Quote::Bare),
            ("echo \"#{x}", Quote::Double),
            ("echo \"${u}#{x}\"", Quote::Double),
            ("echo \"$1#{x}\"", Quote::Double),
            ("echo \"$?#{x}\"", Quote::Double),
            ("echo $u#{x}", Quote::Bare),
            ("echo \"$u-#{x}\"", Quote::Double),
            ("echo \"$u\\$#{x}\"", Quote::Double),
            ("echo \"$u\\\\#{x}\"", Quote::Double),
            ("echo '$u#{x}'", Quote::Single),
        ] {
            assert_eq!(one(line), Ok(quote), "{line:?}");
        }
    }

    #[test]
    fn values_side_by_side_are_each_placed() {
        assert_eq!(
            read("echo #{a}#{b} '#{c}'\"#{d}\""),
            [
                Ok(Quote::Bare),
                Ok(Quote::Bare),
                Ok(Quote::Single),
                Ok(Quote::Double)
            ]
        );
        assert_eq!(read(""), []);
        assert_eq!(read("make test"), []);
        // `$ echo ##{x}` is a comment holding the text `#{x}`, which no value stands in.
        assert_eq!(places([Piece::Text("echo #{x}")]), []);
    }

    #[test]
    fn a_place_the_reading_cannot_tell_is_refused() {
        for (line, refusal) in [
            ("echo $(echo #{x})", Refusal::Substitution),
            ("echo \"$(echo #{x})\"", Refusal::Substitution),
            ("echo $(echo `#{x}`)", Refusal::Substitution),
            ("echo $((#{x} + 1))", Refusal::Substitution),
            ("echo ${x:-#{y}}", Refusal::Parameter),
            ("echo \"${x:-#{y}}\"", Refusal::Parameter),
            ("echo `echo #{x}`", Refusal::Backticks),
            ("echo \"`echo #{x}`\"", Refusal::Backticks),
            ("echo $[#{x} + 1]", Refusal::Arithmetic),
            ("echo $'#{x}'", Refusal::DollarQuote('\'')),
            ("echo $\"#{x}\"", Refusal::DollarQuote('"')),
            ("echo \\#{x}", Refusal::Backslash),
            ("echo \"\\#{x}\"", Refusal::Backslash),
            ("echo $#{x}", Refusal::Dollar),
            ("echo \"$#{x}\"", Refusal::Dollar),
            ("echo $\\\n#{x}", Refusal::Dollar),
            ("echo \"$u#{x}\"", Refusal::Name),
            ("echo \"$HOME_1#{x}\"", Refusal::Name),
            ("echo \"$u\\\n#{x}\"", Refusal::Name),
            ("echo \"$\\\nu#{x}\"", Refusal::Name),
            ("echo \"$_#{x}\"", Refusal::Name),
            ("echo \"$u日#{x}\"", Refusal::Name),
            ("echo hi # #{x}", Refusal::Comment),
            ("a \\\n# c #{x}", Refusal::Comment),
            ("echo hi # note \\\n#{x}", Refusal::Comment),
            ("echo $(echo hi # ) \"\\\n) #{x}\"", Refusal::Substitution),
            ("echo \"$\\\n(echo \"#{x}\")\"", Refusal::Substitution),
            (
                "echo $(case a in a) echo;; esac) #{x}",
                Refusal::Substitution,
            ),
            ("echo $((1 + \"2\")) #{x}", Refusal::Substitution),
            ("echo $(\\\n(1 + \"2\")) #{x}", Refusal::Substitution),
            ("echo ${u:-{a}} #{x}", Refusal::Parameter),
            ("echo \"${u:-'}\" #{x}", Refusal::Parameter),
            ("echo `echo \"`\" #{x}`", Refusal::Backticks),
            ("echo `echo '\\`' #{x}`", Refusal::Backticks),
            ("echo $'it\\'s' #{x}", Refusal::DollarQuote('\'')),
            ("echo $(echo $[1)]) #{x}", Refusal::Substitution),
            ("cat <<E \\\\\n#{x}", Refusal::HereDocument),
            (
                "cat <\\\n<'E\\' \\\\\n'\\\nE\\\necho #{x}",
                Refusal::HereDocument,
            ),
            ("echo $(cat <<E \\\\\n) #{x}", Refusal::Substitution),
        ] {
            assert_eq!(one(line), Err(refusal), "{line:?}");
        }
    }
}
