//! Every token kind (reference §1), with the span each one carries.

use afkd_lang::ast::BinaryOp;
use afkd_lang::{
    lex, Diagnostic, DurationUnit, Float, Keyword, LabelKind, Segment, SourceFile, Span, Token,
    TokenKind,
};
use proptest::prelude::*;

use crate::support;

/// A file that holds every token kind the lexer produces for well-formed input: each
/// operator and bracket, every literal form, both comment kinds, a `#!` line, a `$`
/// line, and interpolation in a string, a `$` line and a backtick string. The `|` is
/// one the parser reports; the lexer still reads it.
const EVERY_KIND: &str = r##"#!/usr/bin/env afkd
import "kanban/tools"

// a line comment
/* a /* nested */ block */
LIMIT :: 1_000
poll :: 500ms~4h
gate :: proc(phase: str, ~build: str = "b", tries := 3) -> Verdict? {
  x := tries * 2 / 1 + 1 - 1_000.25
  x += 1; x -= 1 | 1 => 1 |> f
  for i in 0..<3 {
    if !(x == i) && x != 1 || x < 2 || x <= 3 || x > 4 || x >= 5 {
      break
    }
  }
  r <- builder
  v := env.get("HOME") ?? "none"
  m := { key: "v", "web-ui": [1,
     2] }
  jailed box {
    $ echo "#{phase}" // stays
    $(cwd = "web") make
  }
  if false { fail("no") } else { return self }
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
    let expected = r##"2:1 Kw(import) "import"
2:8 Str "\"kanban/tools\""
  text "kanban/tools"
2:22 Newline "\n"
6:1 Ident(LIMIT) "LIMIT"
6:7 ColonColon "::"
6:10 Int(1000) "1_000"
6:15 Newline "\n"
7:1 Ident(poll) "poll"
7:6 ColonColon "::"
7:9 Duration(500ms) "500ms"
7:14 Tilde "~"
7:15 Duration(4h) "4h"
7:17 Newline "\n"
8:1 Ident(gate) "gate"
8:6 ColonColon "::"
8:9 Kw(proc) "proc"
8:13 LParen "("
8:14 Ident(phase) "phase"
8:19 Colon ":"
8:21 Ident(str) "str"
8:24 Comma ","
8:26 Tilde "~"
8:27 Ident(build) "build"
8:32 Colon ":"
8:34 Ident(str) "str"
8:38 Eq "="
8:40 Str "\"b\""
  text "b"
8:43 Comma ","
8:45 Ident(tries) "tries"
8:51 ColonEq ":="
8:54 Int(3) "3"
8:55 RParen ")"
8:57 Arrow "->"
8:60 Ident(Verdict) "Verdict"
8:67 Question "?"
8:69 LBrace "{"
8:70 Newline "\n"
9:3 Ident(x) "x"
9:5 ColonEq ":="
9:8 Ident(tries) "tries"
9:14 Star "*"
9:16 Int(2) "2"
9:18 Slash "/"
9:20 Int(1) "1"
9:22 Plus "+"
9:24 Int(1) "1"
9:26 Minus "-"
9:28 Float(1000.25) "1_000.25"
9:36 Newline "\n"
10:3 Ident(x) "x"
10:5 OpEq(Add) "+="
10:8 Int(1) "1"
10:9 Semi ";"
10:11 Ident(x) "x"
10:13 OpEq(Sub) "-="
10:16 Int(1) "1"
10:18 Pipe "|"
10:20 Int(1) "1"
10:22 FatArrow "=>"
10:25 Int(1) "1"
10:27 PipeGt "|>"
10:30 Ident(f) "f"
10:31 Newline "\n"
11:3 Kw(for) "for"
11:7 Ident(i) "i"
11:9 Kw(in) "in"
11:12 Int(0) "0"
11:13 DotDotLt "..<"
11:16 Int(3) "3"
11:18 LBrace "{"
11:19 Newline "\n"
12:5 Kw(if) "if"
12:8 Bang "!"
12:9 LParen "("
12:10 Ident(x) "x"
12:12 EqEq "=="
12:15 Ident(i) "i"
12:16 RParen ")"
12:18 AndAnd "&&"
12:21 Ident(x) "x"
12:23 BangEq "!="
12:26 Int(1) "1"
12:28 OrOr "||"
12:31 Ident(x) "x"
12:33 Lt "<"
12:35 Int(2) "2"
12:37 OrOr "||"
12:40 Ident(x) "x"
12:42 Le "<="
12:45 Int(3) "3"
12:47 OrOr "||"
12:50 Ident(x) "x"
12:52 Gt ">"
12:54 Int(4) "4"
12:56 OrOr "||"
12:59 Ident(x) "x"
12:61 Ge ">="
12:64 Int(5) "5"
12:66 LBrace "{"
12:67 Newline "\n"
13:7 Kw(break) "break"
13:12 Newline "\n"
14:5 RBrace "}"
14:6 Newline "\n"
15:3 RBrace "}"
15:4 Newline "\n"
16:3 Ident(r) "r"
16:5 LArrow "<-"
16:8 Ident(builder) "builder"
16:15 Newline "\n"
17:3 Ident(v) "v"
17:5 ColonEq ":="
17:8 Ident(env) "env"
17:11 Dot "."
17:12 Ident(get) "get"
17:15 LParen "("
17:16 Str "\"HOME\""
  text "HOME"
17:22 RParen ")"
17:24 QuestionQuestion "??"
17:27 Str "\"none\""
  text "none"
17:33 Newline "\n"
18:3 Ident(m) "m"
18:5 ColonEq ":="
18:8 LBrace "{"
18:10 Ident(key) "key"
18:13 Colon ":"
18:15 Str "\"v\""
  text "v"
18:18 Comma ","
18:20 Str "\"web-ui\""
  text "web-ui"
18:28 Colon ":"
18:30 LBracket "["
18:31 Int(1) "1"
18:32 Comma ","
19:6 Int(2) "2"
19:7 RBracket "]"
19:9 RBrace "}"
19:10 Newline "\n"
20:3 Kw(jailed) "jailed"
20:10 Ident(box) "box"
20:14 LBrace "{"
20:15 Newline "\n"
21:5 Shell "$ echo \"#{phase}\" // stays"
  text "echo \""
  interp "#{phase}"
    21:15 Ident(phase) "phase"
  text "\" // stays"
21:31 Newline "\n"
22:5 ShellOptions "$(cwd = \"web\")"
    22:7 Ident(cwd) "cwd"
    22:11 Eq "="
    22:13 Str "\"web\""
      text "web"
22:19 Shell " make"
  text "make"
22:24 Newline "\n"
23:3 RBrace "}"
23:4 Newline "\n"
24:3 Kw(if) "if"
24:6 Kw(false) "false"
24:12 LBrace "{"
24:14 Ident(fail) "fail"
24:18 LParen "("
24:19 Str "\"no\""
  text "no"
24:23 RParen ")"
24:25 RBrace "}"
24:27 Kw(else) "else"
24:32 LBrace "{"
24:34 Kw(return) "return"
24:41 Kw(self) "self"
24:46 RBrace "}"
24:47 Newline "\n"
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
    assert_eq!(lex(EVERY_KIND).diagnostics, Vec::<Diagnostic>::new());
}

/// The name of each kind, by an exhaustive match: a kind added to `TokenKind` fails
/// to compile here until it is named, and then fails
/// [`the_fixture_holds_every_token_kind`] until the fixture holds it.
fn name(kind: &TokenKind) -> &'static str {
    match kind {
        TokenKind::Ident(_) => "Ident",
        TokenKind::Kw(_) => "Kw",
        TokenKind::Int(_) => "Int",
        TokenKind::Float(_) => "Float",
        TokenKind::Duration { .. } => "Duration",
        TokenKind::Str(_) => "Str",
        TokenKind::Fenced(_) => "Fenced",
        TokenKind::Shell(_) => "Shell",
        TokenKind::ShellOptions(_) => "ShellOptions",
        TokenKind::ColonColon => "ColonColon",
        TokenKind::ColonEq => "ColonEq",
        TokenKind::OpEq(_) => "OpEq",
        TokenKind::Arrow => "Arrow",
        TokenKind::LArrow => "LArrow",
        TokenKind::FatArrow => "FatArrow",
        TokenKind::QuestionQuestion => "QuestionQuestion",
        TokenKind::Question => "Question",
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
        TokenKind::PipeGt => "PipeGt",
        TokenKind::Newline => "Newline",
        TokenKind::Invalid => "Invalid",
        TokenKind::Eof => "Eof",
    }
}

/// Every name `name` can return, in its order.
const ALL_NAMES: [&str; 48] = [
    "Ident",
    "Kw",
    "Int",
    "Float",
    "Duration",
    "Str",
    "Fenced",
    "Shell",
    "ShellOptions",
    "ColonColon",
    "ColonEq",
    "OpEq",
    "Arrow",
    "LArrow",
    "FatArrow",
    "QuestionQuestion",
    "Question",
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
    "PipeGt",
    "Newline",
    "Invalid",
    "Eof",
];

/// The names of `tokens` and of every token inside their interpolations and options.
fn names_in(tokens: &[Token], out: &mut Vec<&'static str>) {
    for token in tokens {
        out.push(name(&token.kind));
        if let TokenKind::ShellOptions(options) = &token.kind {
            names_in(&options.tokens, out);
        }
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
    // Definition kinds, std namespaces and function names are names in expressions
    // (`afkd.set_capacity`, `queue(...)`); reserving them is the resolver's job.
    for word in [
        "agent",
        "jail",
        "queue",
        "service",
        "daemon",
        "fs",
        "git",
        "env",
        "time",
        "json",
        "run",
        "sh",
        "exec",
        "sleep",
        "len",
        "delete_key",
        "has_key",
        "contains",
        "sort",
        "reverse",
        "slice",
        "unique",
        "keys",
        "values",
        "int",
        "float",
        "fail",
        "inspect",
        "ok",
        "Package",
        "packages",
        "_",
        "_x9",
        "self_",
        "to",
    ] {
        assert_eq!(
            support::kinds(word),
            [TokenKind::Ident(word.to_owned()), TokenKind::Eof],
            "{word}"
        );
    }
}

#[test]
fn jailed_is_a_keyword_and_the_words_around_it_are_names() {
    // `jailed` confines a block (§8.2); `jail` stays a definition kind, a name to the
    // lexer, and a word that only starts with `jailed` is a name too.
    assert_eq!(Keyword::from_word("jailed"), Some(Keyword::Jailed));
    assert_eq!(Keyword::from_word("jail"), None);
    assert_eq!(
        support::kinds("jailed box"),
        [
            TokenKind::Kw(Keyword::Jailed),
            TokenKind::Ident("box".to_owned()),
            TokenKind::Eof
        ]
    );
    for word in ["jail", "jailed_in", "jailedness", "Jailed"] {
        assert_eq!(
            support::kinds(word),
            [TokenKind::Ident(word.to_owned()), TokenKind::Eof],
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
    for (src, lo, hi) in [("2m~2m", 2, 2), ("3m~2m", 3, 2), ("1m~3m", 1, 3)] {
        let lexed = lex(src);
        assert!(
            lexed.diagnostics.is_empty(),
            "{src}: {:?}",
            lexed.diagnostics
        );
        let kinds: Vec<_> = lexed.tokens.into_iter().map(|t| t.kind).collect();
        assert_eq!(
            kinds,
            [m(lo), TokenKind::Tilde, m(hi), TokenKind::Eof],
            "{src}"
        );
    }
}

#[test]
fn every_duration_unit_and_separator_lexes() {
    let d = |value, unit| TokenKind::Duration { value, unit };
    assert_eq!(
        support::kinds("500ms\n30s\n15m\n4h\n7d\n1_000ms\n0s")
            .into_iter()
            .filter(|kind| *kind != TokenKind::Newline)
            .collect::<Vec<_>>(),
        [
            d(500, DurationUnit::Ms),
            d(30, DurationUnit::S),
            d(15, DurationUnit::M),
            d(4, DurationUnit::H),
            d(7, DurationUnit::D),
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
fn compound_durations_lex_as_one_token_in_their_smallest_unit() {
    use DurationUnit::*;
    for (src, value, unit) in [
        ("1h30m", 90, M),
        ("2d12h", 60, H),
        ("1s500ms", 1500, Ms),
        ("1h90m", 150, M),
        ("1d1h1m1s1ms", 90_061_001, Ms),
        ("1_000h30m", 60_030, M),
        ("7d", 7, D),
    ] {
        let lexed = lex(src);
        assert!(
            lexed.diagnostics.is_empty(),
            "{src}: {:?}",
            lexed.diagnostics
        );
        assert_eq!(
            lexed.tokens[0].kind,
            TokenKind::Duration { value, unit },
            "{src}"
        );
        assert_eq!(lexed.tokens[0].span, Span::new(0, src.len()), "{src}");
        assert_eq!(lexed.tokens[1].kind, TokenKind::Eof, "{src}");
    }
    // A jitter range's bounds are compounds too.
    let d = |value, unit| TokenKind::Duration { value, unit };
    assert_eq!(
        support::kinds("4m30s~7m"),
        [d(270, S), TokenKind::Tilde, d(7, M), TokenKind::Eof]
    );
}

#[test]
fn an_operator_before_an_equals_is_one_token() {
    let x = || TokenKind::Ident("x".to_owned());
    for (op, spelling) in [
        (BinaryOp::Add, "+="),
        (BinaryOp::Sub, "-="),
        (BinaryOp::Mul, "*="),
        (BinaryOp::Div, "/="),
        (BinaryOp::And, "&&="),
        (BinaryOp::Or, "||="),
        (BinaryOp::Coalesce, "??="),
    ] {
        let src = format!("x {spelling} 1");
        let lexed = lex(&src);
        assert!(lexed.diagnostics.is_empty(), "{src}");
        assert_eq!(
            lexed
                .tokens
                .iter()
                .map(|t| t.kind.clone())
                .collect::<Vec<_>>(),
            [x(), TokenKind::OpEq(op), TokenKind::Int(1), TokenKind::Eof],
            "{src}"
        );
        assert_eq!(
            lexed.tokens[1].span,
            Span::new(2, 2 + spelling.len()),
            "{src}"
        );
    }
}

#[test]
fn the_longest_operator_wins() {
    use TokenKind::*;
    let x = || Ident("x".to_owned());
    assert_eq!(support::kinds("x<-1"), [x(), LArrow, Int(1), Eof]);
    assert_eq!(
        support::kinds("x&&y"),
        [x(), AndAnd, Ident("y".into()), Eof]
    );
    assert_eq!(support::kinds("x < -1"), [x(), Lt, Minus, Int(1), Eof]);
    assert_eq!(support::kinds("x<=-1"), [x(), Le, Minus, Int(1), Eof]);
    assert_eq!(support::kinds("x->y"), [x(), Arrow, Ident("y".into()), Eof]);
    assert_eq!(
        support::kinds("x-=1"),
        [x(), OpEq(BinaryOp::Sub), Int(1), Eof]
    );
    assert_eq!(support::kinds("x::=1"), [x(), ColonColon, Eq, Int(1), Eof]);
    assert_eq!(support::kinds("x!==1"), [x(), BangEq, Eq, Int(1), Eof]);
    assert_eq!(
        support::kinds("0..<len"),
        [Int(0), DotDotLt, Ident("len".into()), Eof]
    );
    // A `.` after digits is a field access when a letter follows it.
    assert_eq!(
        support::kinds("x.y.z"),
        [x(), Dot, Ident("y".into()), Dot, Ident("z".into()), Eof]
    );
    assert_eq!(support::kinds("1.x"), [Int(1), Dot, x(), Eof]);
    assert_eq!(
        support::kinds("svc.0.name"),
        [
            Ident("svc".into()),
            Dot,
            Int(0),
            Dot,
            Ident("name".into()),
            Eof
        ]
    );
}

#[test]
fn floats_lex_with_separators_on_either_side_of_the_point() {
    let f = |value: f64| TokenKind::Float(Float::new(value).unwrap());
    assert_eq!(
        support::kinds("0.5 3.0 1_000.25 0.000_1 9_007_199_254_740_993.0"),
        [
            f(0.5),
            f(3.0),
            f(1000.25),
            f(0.0001),
            // Past 2^53 a literal reads as its nearest double, as Rust's own do.
            f(9_007_199_254_740_992.0),
            TokenKind::Eof,
        ]
    );
    // A float inside an interpolation, and right before a range's `..<`.
    let lexed = lex("\"#{1.5}\"");
    assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
    let TokenKind::Str(segments) = &lexed.tokens[0].kind else {
        panic!("a string")
    };
    let [Segment::Interp(interp)] = segments.as_slice() else {
        panic!("one interpolation: {segments:?}")
    };
    assert_eq!(interp.tokens[0].kind, f(1.5));
    assert_eq!(
        support::kinds("0..<5"),
        [
            TokenKind::Int(0),
            TokenKind::DotDotLt,
            TokenKind::Int(5),
            TokenKind::Eof
        ]
    );
}

#[test]
fn newlines_end_statements_outside_parens_and_brackets() {
    use TokenKind::*;
    let id = |s: &str| Ident(s.to_owned());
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
    let id = |s: &str| Ident(s.to_owned());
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
fn a_line_starting_with_a_pipe_continues_the_line_before() {
    // The comment and blank lines between push no token, so `|>` takes back the one
    // `Newline` after `a`. Inside `( )` there was none to take, and a lone `|` takes none.
    let src = "x := a\n// step\n\n  |> f\n(b\n|> g)\nc\n| d\n";
    let expected = r#"1:1 Ident(x) "x"
1:3 ColonEq ":="
1:6 Ident(a) "a"
4:3 PipeGt "|>"
4:6 Ident(f) "f"
4:7 Newline "\n"
5:1 LParen "("
5:2 Ident(b) "b"
6:1 PipeGt "|>"
6:4 Ident(g) "g"
6:5 RParen ")"
6:6 Newline "\n"
7:1 Ident(c) "c"
7:2 Newline "\n"
8:1 Pipe "|"
8:3 Ident(d) "d"
8:4 Newline "\n"
9:1 Eof ""
"#;
    assert_eq!(support::dump(src), expected);
}

#[test]
fn spans_tile_the_source_in_order_on_char_boundaries() {
    // Wide and multi-byte text around every kind of token: a span that slipped by a
    // byte would split a character here.
    let src = "name :: \"名前 🦀\" // 注釈\nwait :: `\n  ✓ #{name} 😀\n  `\non_run {\n  $ echo \"λ #{name}\" 🦀\n}\n";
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

// The tokens malformed input still lexes to. Which source gives which error is the
// conformance suite's (`conformance/lexical/`); these pin the stream around it.

#[test]
fn a_string_with_an_unknown_escape_keeps_the_pair_as_written() {
    assert_eq!(support::text(&lex("\"hi\\q\"").tokens[0].kind), "hi\\q");
}

#[test]
fn lexing_resumes_after_a_one_line_backtick_run() {
    let kinds = support::kinds("note :: `inline` + 1");
    assert_eq!(
        kinds[2..],
        [
            TokenKind::Invalid,
            TokenKind::Plus,
            TokenKind::Int(1),
            TokenKind::Eof
        ]
    );
}

#[test]
fn a_fence_with_an_under_indented_line_strips_what_indentation_there_was() {
    let lexed = lex("prompt :: `\n    one\n  two\n    `\n");
    assert_eq!(lexed.diagnostics.len(), 1);
    assert_eq!(support::text(&lexed.tokens[2].kind), "one\ntwo");
}

#[test]
fn an_invalid_number_stands_in_as_one_operand() {
    let kinds = support::kinds("1_ + 1._5 * 1.");
    assert_eq!(
        kinds,
        [
            TokenKind::Invalid,
            TokenKind::Plus,
            TokenKind::Invalid,
            TokenKind::Star,
            TokenKind::Invalid,
            TokenKind::Eof
        ]
    );
    // A literal past the largest double.
    let huge = format!("{}.0", "9".repeat(400));
    assert_eq!(lex(&huge).tokens[0].kind, TokenKind::Invalid);
}

#[test]
fn a_split_duration_stands_in_as_one_operand() {
    // The parts and the blanks between them are one invalid literal.
    assert_eq!(
        support::kinds("1h 30m + 1s"),
        [
            TokenKind::Invalid,
            TokenKind::Plus,
            TokenKind::Duration {
                value: 1,
                unit: DurationUnit::S
            },
            TokenKind::Eof
        ]
    );
    // A number with no unit after a blank is not part of the duration: it is the next
    // token, and the parser reports the missing separator.
    assert_eq!(lex("1h 30").diagnostics, Vec::<Diagnostic>::new());
    assert_eq!(
        support::kinds("1h 30"),
        [
            TokenKind::Duration {
                value: 1,
                unit: DurationUnit::H
            },
            TokenKind::Int(30),
            TokenKind::Eof
        ]
    );
    // A newline is not a blank: two lines, two durations.
    let lexed = lex("1h\n30m");
    assert_eq!(lexed.diagnostics, Vec::<Diagnostic>::new());
    assert_eq!(lexed.tokens.len(), 4);
}

#[test]
fn the_lexers_duration_bound_is_the_longest_duration() {
    // A duration is `i64` milliseconds, and the lexer takes no longer literal, so the
    // load never meets one (`conformance/lexical/durations.afk`).
    assert_eq!(
        lex("106751991167d7h12m55s807ms").diagnostics,
        Vec::<Diagnostic>::new()
    );
    let lexed = lex("106751991167d7h12m55s808ms");
    let [error] = lexed.diagnostics.as_slice() else {
        panic!("{:?}", lexed.diagnostics);
    };
    assert_eq!(
        error.message,
        "invalid duration `106751991167d7h12m55s808ms`"
    );
    let [label] = error.labels.as_slice() else {
        panic!("{:?}", error.labels);
    };
    assert_eq!(
        (label.kind, label.message.as_str()),
        (LabelKind::Hint, "the duration is too large")
    );
    // Inside a `u64` of milliseconds, but past an `i64`.
    assert_eq!(lex("213503982334d14h").diagnostics.len(), 1);
}

#[test]
fn an_unterminated_string_before_crlf_neither_underlines_nor_shows_the_cr() {
    assert_eq!(
        support::diagnostics("greeting :: \"hi there\r\n"),
        r#"kanban/kanban.afk:1:13: error: unterminated string
greeting :: "hi there
            ^^^^^^^^^
  hint: a "..." string ends on its own line; use a backtick string for multi-line text
"#
    );
}

#[test]
fn every_lexical_error_comes_back_in_source_order() {
    // The interpolation's inner error is raised after its string's own in lexing order,
    // and still comes back first.
    let src = "a :: \"#{x ?? 1_} \\q\"\n\
               b :: `one`\n\
               c :: 1h 30m\n\
               # old comment\n\
               d :: `\n    deep\n  shallow\n    `\n\
               e :: 0..3\n\
               f :: \"open\n\
               ok :: 1\n";
    let lexed = lex(src);
    let found: Vec<_> = lexed
        .diagnostics
        .iter()
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(
        found,
        [
            "invalid number `1_`",
            "unknown escape `\\q`",
            "a backtick string cannot open and close on one line",
            "invalid duration `1h 30m`",
            "`#` does not start a comment",
            "line indented less than its closing fence",
            "`..` is not an operator",
            "unterminated string",
        ]
    );
    // And the good line after them all still lexes.
    let tail: Vec<_> = lexed.tokens.iter().rev().take(5).map(|t| &t.kind).collect();
    assert_eq!(
        tail,
        [
            &TokenKind::Eof,
            &TokenKind::Newline,
            &TokenKind::Int(1),
            &TokenKind::ColonColon,
            &TokenKind::Ident("ok".to_owned()),
        ]
    );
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
            let _ = diag.render(&file);
            let _ = diag.to_json(&file);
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
