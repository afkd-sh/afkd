//! Every token kind (lang-v2 §2, §21.2 "Tokens"), with the span each one carries.

mod support;

use afkd_lang::{lex, DurationUnit, Keyword, Segment, SourceFile, Token, TokenKind};
use proptest::prelude::*;

/// A file that holds every token kind the lexer produces for well-formed input: each
/// operator and bracket, every literal form, both comment kinds, a `#!` line, a `$`
/// line, and interpolation in a string, a `$` line and a backtick string.
const EVERY_KIND: &str = r##"#!/usr/bin/env afkd
package main
import "kanban/tools"

// a line comment
/* a /* nested */ block */
LIMIT :: 1_000
poll :: 500ms to 4h
gate :: proc(phase: string, ~build: string = "b", tries := 3) -> "ok" | "no" {
  x := tries * 2 / 1 + 1 - 1
  x += 1; x -= 1
  for i in 0..<3 {
    if !(x == i) && x != 1 || x < 2 || x <= 3 || x > 4 || x >= 5 {
      break
    }
  }
  r <- builder
  v := env.HOME ?? "none"
  m := { key: "v", "web-ui": [1,
     2] }
  with sandbox(net = true) {
    $ echo "#{phase}" // stays
  }
  if false { fail "no" } else { return self }
  parallel { }
  msg := `
    try #{x + 1} ##{x}
    `
}
"##;

#[test]
fn every_token_kind_lexes_to_its_golden_with_its_span() {
    // Each line is `line:col Kind lexeme`, the lexeme cut out of the source by the
    // token's own span, so this golden pins every span as well as every kind.
    let expected = r##"2:1 Kw(package) "package"
2:9 Ident(main) "main"
2:13 Newline "\n"
3:1 Kw(import) "import"
3:8 Str "\"kanban/tools\""
  text "kanban/tools"
3:22 Newline "\n"
7:1 Ident(LIMIT) "LIMIT"
7:7 ColonColon "::"
7:10 Int(1000) "1_000"
7:15 Newline "\n"
8:1 Ident(poll) "poll"
8:6 ColonColon "::"
8:9 Duration(500ms) "500ms"
8:15 Kw(to) "to"
8:18 Duration(4h) "4h"
8:20 Newline "\n"
9:1 Ident(gate) "gate"
9:6 ColonColon "::"
9:9 Kw(proc) "proc"
9:13 LParen "("
9:14 Ident(phase) "phase"
9:19 Colon ":"
9:21 Ident(string) "string"
9:27 Comma ","
9:29 Tilde "~"
9:30 Ident(build) "build"
9:35 Colon ":"
9:37 Ident(string) "string"
9:44 Eq "="
9:46 Str "\"b\""
  text "b"
9:49 Comma ","
9:51 Ident(tries) "tries"
9:57 ColonEq ":="
9:60 Int(3) "3"
9:61 RParen ")"
9:63 Arrow "->"
9:66 Str "\"ok\""
  text "ok"
9:71 Pipe "|"
9:73 Str "\"no\""
  text "no"
9:78 LBrace "{"
9:79 Newline "\n"
10:3 Ident(x) "x"
10:5 ColonEq ":="
10:8 Ident(tries) "tries"
10:14 Star "*"
10:16 Int(2) "2"
10:18 Slash "/"
10:20 Int(1) "1"
10:22 Plus "+"
10:24 Int(1) "1"
10:26 Minus "-"
10:28 Int(1) "1"
10:29 Newline "\n"
11:3 Ident(x) "x"
11:5 PlusEq "+="
11:8 Int(1) "1"
11:9 Semi ";"
11:11 Ident(x) "x"
11:13 MinusEq "-="
11:16 Int(1) "1"
11:17 Newline "\n"
12:3 Kw(for) "for"
12:7 Ident(i) "i"
12:9 Kw(in) "in"
12:12 Int(0) "0"
12:13 DotDotLt "..<"
12:16 Int(3) "3"
12:18 LBrace "{"
12:19 Newline "\n"
13:5 Kw(if) "if"
13:8 Bang "!"
13:9 LParen "("
13:10 Ident(x) "x"
13:12 EqEq "=="
13:15 Ident(i) "i"
13:16 RParen ")"
13:18 AndAnd "&&"
13:21 Ident(x) "x"
13:23 BangEq "!="
13:26 Int(1) "1"
13:28 OrOr "||"
13:31 Ident(x) "x"
13:33 Lt "<"
13:35 Int(2) "2"
13:37 OrOr "||"
13:40 Ident(x) "x"
13:42 Le "<="
13:45 Int(3) "3"
13:47 OrOr "||"
13:50 Ident(x) "x"
13:52 Gt ">"
13:54 Int(4) "4"
13:56 OrOr "||"
13:59 Ident(x) "x"
13:61 Ge ">="
13:64 Int(5) "5"
13:66 LBrace "{"
13:67 Newline "\n"
14:7 Kw(break) "break"
14:12 Newline "\n"
15:5 RBrace "}"
15:6 Newline "\n"
16:3 RBrace "}"
16:4 Newline "\n"
17:3 Ident(r) "r"
17:5 LArrow "<-"
17:8 Ident(builder) "builder"
17:15 Newline "\n"
18:3 Ident(v) "v"
18:5 ColonEq ":="
18:8 Ident(env) "env"
18:11 Dot "."
18:12 Ident(HOME) "HOME"
18:17 QuestionQuestion "??"
18:20 Str "\"none\""
  text "none"
18:26 Newline "\n"
19:3 Ident(m) "m"
19:5 ColonEq ":="
19:8 LBrace "{"
19:10 Ident(key) "key"
19:13 Colon ":"
19:15 Str "\"v\""
  text "v"
19:18 Comma ","
19:20 Str "\"web-ui\""
  text "web-ui"
19:28 Colon ":"
19:30 LBracket "["
19:31 Int(1) "1"
19:32 Comma ","
20:6 Int(2) "2"
20:7 RBracket "]"
20:9 RBrace "}"
20:10 Newline "\n"
21:3 Kw(with) "with"
21:8 Ident(sandbox) "sandbox"
21:15 LParen "("
21:16 Ident(net) "net"
21:20 Eq "="
21:22 Kw(true) "true"
21:26 RParen ")"
21:28 LBrace "{"
21:29 Newline "\n"
22:5 Shell "$ echo \"#{phase}\" // stays"
  text "echo \""
  interp "#{phase}"
    22:15 Ident(phase) "phase"
  text "\" // stays"
22:31 Newline "\n"
23:3 RBrace "}"
23:4 Newline "\n"
24:3 Kw(if) "if"
24:6 Kw(false) "false"
24:12 LBrace "{"
24:14 Kw(fail) "fail"
24:19 Str "\"no\""
  text "no"
24:24 RBrace "}"
24:26 Kw(else) "else"
24:31 LBrace "{"
24:33 Kw(return) "return"
24:40 Kw(self) "self"
24:45 RBrace "}"
24:46 Newline "\n"
25:3 Kw(parallel) "parallel"
25:12 LBrace "{"
25:14 RBrace "}"
25:15 Newline "\n"
26:3 Ident(msg) "msg"
26:7 ColonEq ":="
26:10 Fenced "`\n    try #{x + 1} ##{x}\n    `"
  text "try "
  interp "#{x + 1}"
    27:11 Ident(x) "x"
    27:13 Plus "+"
    27:15 Int(1) "1"
  text " #{x}"
28:6 Newline "\n"
29:1 RBrace "}"
29:2 Newline "\n"
30:1 Eof ""
"##;
    assert_eq!(support::dump(EVERY_KIND), expected);
    assert!(lex(EVERY_KIND).diagnostics.is_empty());
}

/// The name of each kind, by an exhaustive match: a kind added to `TokenKind` fails
/// to compile here until it is named, and then fails
/// [`the_fixture_holds_every_token_kind`] until the fixture holds it.
fn name(kind: &TokenKind) -> &'static str {
    match kind {
        TokenKind::Ident(_) => "Ident",
        TokenKind::Kw(_) => "Kw",
        TokenKind::Int(_) => "Int",
        TokenKind::Duration { .. } => "Duration",
        TokenKind::Str(_) => "Str",
        TokenKind::Fenced(_) => "Fenced",
        TokenKind::Shell(_) => "Shell",
        TokenKind::ColonColon => "ColonColon",
        TokenKind::ColonEq => "ColonEq",
        TokenKind::PlusEq => "PlusEq",
        TokenKind::MinusEq => "MinusEq",
        TokenKind::Arrow => "Arrow",
        TokenKind::LArrow => "LArrow",
        TokenKind::QuestionQuestion => "QuestionQuestion",
        TokenKind::Bang => "Bang",
        TokenKind::AndAnd => "AndAnd",
        TokenKind::OrOr => "OrOr",
        TokenKind::Tilde => "Tilde",
        TokenKind::DotDotLt => "DotDotLt",
        TokenKind::LParen => "LParen",
        TokenKind::RParen => "RParen",
        TokenKind::LBracket => "LBracket",
        TokenKind::RBracket => "RBracket",
        TokenKind::LBrace => "LBrace",
        TokenKind::RBrace => "RBrace",
        TokenKind::Comma => "Comma",
        TokenKind::Semi => "Semi",
        TokenKind::Colon => "Colon",
        TokenKind::Dot => "Dot",
        TokenKind::Eq => "Eq",
        TokenKind::EqEq => "EqEq",
        TokenKind::BangEq => "BangEq",
        TokenKind::Lt => "Lt",
        TokenKind::Le => "Le",
        TokenKind::Gt => "Gt",
        TokenKind::Ge => "Ge",
        TokenKind::Plus => "Plus",
        TokenKind::Minus => "Minus",
        TokenKind::Star => "Star",
        TokenKind::Slash => "Slash",
        TokenKind::Pipe => "Pipe",
        TokenKind::Newline => "Newline",
        TokenKind::Invalid => "Invalid",
        TokenKind::Eof => "Eof",
    }
}

/// Every name `name` can return, in its order.
const ALL_NAMES: [&str; 44] = [
    "Ident",
    "Kw",
    "Int",
    "Duration",
    "Str",
    "Fenced",
    "Shell",
    "ColonColon",
    "ColonEq",
    "PlusEq",
    "MinusEq",
    "Arrow",
    "LArrow",
    "QuestionQuestion",
    "Bang",
    "AndAnd",
    "OrOr",
    "Tilde",
    "DotDotLt",
    "LParen",
    "RParen",
    "LBracket",
    "RBracket",
    "LBrace",
    "RBrace",
    "Comma",
    "Semi",
    "Colon",
    "Dot",
    "Eq",
    "EqEq",
    "BangEq",
    "Lt",
    "Le",
    "Gt",
    "Ge",
    "Plus",
    "Minus",
    "Star",
    "Slash",
    "Pipe",
    "Newline",
    "Invalid",
    "Eof",
];

/// The names of `tokens` and of every token inside their interpolations.
fn names_in(tokens: &[Token], out: &mut Vec<&'static str>) {
    for token in tokens {
        out.push(name(&token.kind));
        if let TokenKind::Str(segments) | TokenKind::Fenced(segments) | TokenKind::Shell(segments) =
            &token.kind
        {
            for segment in segments {
                if let Segment::Interp(interp) = segment {
                    names_in(&interp.tokens, out);
                }
            }
        }
    }
}

#[test]
fn the_fixture_holds_every_token_kind() {
    let mut seen = Vec::new();
    names_in(&lex(EVERY_KIND).tokens, &mut seen);
    // `Invalid` only stands in for a diagnosed error, so it comes from its own source.
    names_in(&lex("limit :: 1_\n").tokens, &mut seen);
    let missing: Vec<_> = ALL_NAMES.iter().filter(|n| !seen.contains(n)).collect();
    assert!(missing.is_empty(), "no fixture token of kind {missing:?}");
}

#[test]
fn every_keyword_lexes_as_itself_and_nothing_else_is_one() {
    for kw in Keyword::ALL {
        assert_eq!(
            support::kinds(kw.as_str()),
            [TokenKind::Kw(kw), TokenKind::Eof],
            "{kw:?}"
        );
    }
    // Definition kinds, std namespaces and prelude names are names in expressions
    // (`queue.set_slots`, `sandbox(...)`); reserving them is the resolver's job.
    for word in [
        "agent",
        "sandbox",
        "queue",
        "service",
        "daemon",
        "fs",
        "svc",
        "git",
        "env",
        "run",
        "sh",
        "sleep",
        "len",
        "delete_key",
        "Package",
        "packages",
        "_",
        "_x9",
        "self_",
    ] {
        assert_eq!(
            support::kinds(word),
            [TokenKind::Ident(word.to_string()), TokenKind::Eof],
            "{word}"
        );
    }
}

#[test]
fn a_jitter_range_lexes_even_when_the_checker_will_reject_it() {
    let m = |value| TokenKind::Duration {
        value,
        unit: DurationUnit::M,
    };
    // `lo < hi` is the checker's rule (§2.6); to the lexer both are well-formed.
    for (src, lo, hi) in [("2m to 2m", 2, 2), ("3m to 2m", 3, 2), ("1m to 3m", 1, 3)] {
        let lexed = lex(src);
        assert!(
            lexed.diagnostics.is_empty(),
            "{src}: {:?}",
            lexed.diagnostics
        );
        let kinds: Vec<_> = lexed.tokens.into_iter().map(|t| t.kind).collect();
        assert_eq!(
            kinds,
            [m(lo), TokenKind::Kw(Keyword::To), m(hi), TokenKind::Eof],
            "{src}"
        );
    }
}

#[test]
fn every_duration_unit_and_separator_lexes() {
    let d = |value, unit| TokenKind::Duration { value, unit };
    assert_eq!(
        support::kinds("500ms 30s 15m 4h 1_000ms 0s"),
        [
            d(500, DurationUnit::Ms),
            d(30, DurationUnit::S),
            d(15, DurationUnit::M),
            d(4, DurationUnit::H),
            d(1000, DurationUnit::Ms),
            d(0, DurationUnit::S),
            TokenKind::Eof,
        ]
    );
    assert_eq!(
        support::kinds("0 3 1_000 9_223_372_036_854_775_807"),
        [
            TokenKind::Int(0),
            TokenKind::Int(3),
            TokenKind::Int(1000),
            TokenKind::Int(i64::MAX),
            TokenKind::Eof,
        ]
    );
}

#[test]
fn the_longest_operator_wins() {
    use TokenKind::*;
    let x = || Ident("x".to_string());
    assert_eq!(support::kinds("x<-1"), [x(), LArrow, Int(1), Eof]);
    assert_eq!(support::kinds("x < -1"), [x(), Lt, Minus, Int(1), Eof]);
    assert_eq!(support::kinds("x<=-1"), [x(), Le, Minus, Int(1), Eof]);
    assert_eq!(support::kinds("x->y"), [x(), Arrow, Ident("y".into()), Eof]);
    assert_eq!(support::kinds("x-=1"), [x(), MinusEq, Int(1), Eof]);
    assert_eq!(support::kinds("x::=1"), [x(), ColonColon, Eq, Int(1), Eof]);
    assert_eq!(support::kinds("x!==1"), [x(), BangEq, Eq, Int(1), Eof]);
    assert_eq!(
        support::kinds("0..<len"),
        [Int(0), DotDotLt, Ident("len".into()), Eof]
    );
    // A `.` after digits is a field access unless a digit follows it.
    assert_eq!(
        support::kinds("x.y.z"),
        [x(), Dot, Ident("y".into()), Dot, Ident("z".into()), Eof]
    );
    assert_eq!(support::kinds("1.x"), [Int(1), Dot, x(), Eof]);
}

#[test]
fn newlines_end_statements_outside_parens_and_brackets() {
    use TokenKind::*;
    let id = |s: &str| Ident(s.to_string());
    // Inside `( )` and `[ ]` a newline is insignificant...
    assert_eq!(
        support::kinds("f(a,\n  b)\n[1,\n 2]\n"),
        [
            id("f"),
            LParen,
            id("a"),
            Comma,
            id("b"),
            RParen,
            Newline,
            LBracket,
            Int(1),
            Comma,
            Int(2),
            RBracket,
            Newline,
            Eof,
        ]
    );
    // ...inside `{ }` it is, even when the braces sit inside parens (a map literal's
    // parser skips it), and a closer pops back past anything left open inside it.
    assert_eq!(
        support::kinds("f({\n a: 1\n}, [\n2\n)\nb"),
        [
            id("f"),
            LParen,
            LBrace,
            Newline,
            id("a"),
            Colon,
            Int(1),
            Newline,
            RBrace,
            Comma,
            LBracket,
            Int(2),
            RParen,
            Newline,
            id("b"),
            Eof,
        ]
    );
}

#[test]
fn blank_and_comment_lines_collapse_into_one_newline_and_none_leads() {
    use TokenKind::*;
    let id = |s: &str| Ident(s.to_string());
    assert_eq!(
        support::kinds(
            "#!/usr/bin/env afkd\n\n// lead\n/* block */\n\na\n\n\n// mid\n  \nb // tail\n"
        ),
        [id("a"), Newline, id("b"), Newline, Eof]
    );
    // A block comment spanning lines separates what it sits between, as one newline;
    // one on a single line separates nothing.
    assert_eq!(
        support::kinds("a /* one\n two */ b\nc /* x */ d"),
        [id("a"), Newline, id("b"), Newline, id("c"), id("d"), Eof]
    );
    // CRLF line ends lex as LF ones.
    assert_eq!(
        support::kinds("a\r\nb\r\n"),
        [id("a"), Newline, id("b"), Newline, Eof]
    );
}

#[test]
fn spans_tile_the_source_in_order_on_char_boundaries() {
    // Wide and multi-byte text around every kind of token: a span that slipped by a
    // byte would split a character here.
    let src = "package main\nname :: \"名前 🦀\" // 注釈\nwait :: `\n  ✓ #{name} 😀\n  `\non_run {\n  $ echo \"λ #{name}\" 🦀\n}\n";
    let lexed = lex(src);
    assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
    let mut end = 0;
    for token in &lexed.tokens {
        let span = token.span;
        assert!(span.start >= end, "{token:?} overlaps the token before it");
        assert!(src.is_char_boundary(span.start) && src.is_char_boundary(span.end));
        end = span.end;
    }
    assert_eq!(end, src.len(), "Eof sits at the end");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2048))]

    /// Over a soup of the characters every construct turns on — quotes, backticks,
    /// braces, `#`, `$`, `\`, comment openers, CR and LF, and multi-byte text — lexing
    /// never panics, every diagnostic renders, and spans stay ordered on character
    /// boundaries.
    #[test]
    fn any_input_lexes_without_panicking(
        src in "[a-z0-9 \t\r\n\"\\\\#{}()\\[\\]$`/*!<>:=.~|&?+;,é名🦀_-]{0,48}"
    ) {
        let lexed = lex(&src);
        let file = SourceFile::new(support::PATH, src.as_str());
        for diag in &lexed.diagnostics {
            diag.render(&file);
            diag.to_json(&file);
        }
        let mut end = 0;
        for token in &lexed.tokens {
            prop_assert!(token.span.start >= end, "{token:?} overlaps in {src:?}");
            prop_assert!(src.is_char_boundary(token.span.start));
            prop_assert!(src.is_char_boundary(token.span.end));
            end = token.span.end;
        }
    }
}
