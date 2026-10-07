//! Each lexer-level error of lang-v2 §18.2's "Lexical" row, and the v1 habits the
//! lexer catches on the way, as the full §18.1 text a user reads.
//!
//! The row's three separator checks — a missing `;` between same-line statements, a
//! missing comma, the trailing-comma rule — need the grammar to tell a setting from an
//! expression and a map from a block, so the parser raises them (§21.2 files them as
//! their own work item); this lexer only emits the `Newline`, `;` and `,` tokens and the
//! bracket-aware newlines they are checked from.

mod support;

use afkd_lang::{lex, DurationUnit, TokenKind};

#[track_caller]
fn assert_diagnostics(src: &str, expected: &str) {
    assert_eq!(support::diagnostics(src), expected, "for {src:?}");
}

#[test]
fn an_unknown_escape() {
    assert_diagnostics(
        "greeting :: \"hi\\q there\"\n",
        r#"kanban/kanban.afkd:1:16: error: unknown escape `\q`
greeting :: "hi\q there"
               ^^
  hint: the escapes are `\"`, `\\`, `\n` and `\t`
"#,
    );
    // The string still lexes, keeping the pair as written.
    assert_eq!(support::text(&lex("\"hi\\q\"").tokens[0].kind), "hi\\q");
}

#[test]
fn an_unterminated_string_at_a_line_end_and_at_the_end_of_the_file() {
    let expected = r#"kanban/kanban.afkd:1:13: error: unterminated string
greeting :: "hi there
            ^^^^^^^^^
  hint: a "..." string ends on its own line; use a backtick string for multi-line text
"#;
    assert_diagnostics("greeting :: \"hi there\n", expected);
    assert_diagnostics("greeting :: \"hi there", expected);
    // CRLF: the `\r` is neither underlined nor shown.
    assert_diagnostics("greeting :: \"hi there\r\n", expected);
}

#[test]
fn an_unterminated_backtick_string() {
    assert_diagnostics(
        "prompt :: ``\n  text\n  `\n",
        r#"kanban/kanban.afkd:1:11: error: unterminated backtick string
prompt :: ``
          ^^
  hint: close it with a line holding exactly 2 backticks
"#,
    );
}

#[test]
fn a_backtick_string_on_one_line() {
    assert_diagnostics(
        "note :: `inline`\n",
        r#"kanban/kanban.afkd:1:9: error: a backtick string cannot open and close on one line
note :: `inline`
        ^^^^^^^^
  hint: use "..." for one line of text
"#,
    );
    // A double fence closes on the first run of exactly two, past single backticks.
    assert_diagnostics(
        "note :: ``a `b` c`` + 1\n",
        r#"kanban/kanban.afkd:1:9: error: a backtick string cannot open and close on one line
note :: ``a `b` c`` + 1
        ^^^^^^^^^^^
  hint: use "..." for one line of text
"#,
    );
    // Lexing resumes after the closing run.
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
fn text_after_an_opening_fence() {
    assert_diagnostics(
        "note :: `` first\n  second\n  ``\n",
        r#"kanban/kanban.afkd:1:11: error: an opening fence must end its line
note :: `` first
          ^^^^^^
  hint: start the text on the next line
"#,
    );
}

#[test]
fn a_line_indented_less_than_its_closing_fence() {
    // Spaces short of the fence, and a tab where the fence has spaces: both are less.
    assert_diagnostics(
        "prompt :: `\n    one\n  two\n\tthree\n    `\n",
        "kanban/kanban.afkd:3:1: error: line indented less than its closing fence
  two
^^^
  hint: indent it at least as far as the closing fence
  note: the closing fence's indentation is stripped from every line (kanban/kanban.afkd:5)
kanban/kanban.afkd:4:1: error: line indented less than its closing fence
\tthree
^^
  hint: indent it at least as far as the closing fence
  note: the closing fence's indentation is stripped from every line (kanban/kanban.afkd:5)
",
    );
    // The string still lexes, with what indentation there was stripped.
    let lexed = lex("prompt :: `\n    one\n  two\n    `\n");
    assert_eq!(support::text(&lexed.tokens[2].kind), "one\ntwo");
}

#[test]
fn invalid_numbers() {
    let src = "a :: 1_\nb :: 1__0\nc :: 1_.0\nd :: 1._5\ne :: 1.0_\nf :: 1.0__5\ng :: 1.\n\
               h :: [ 1_000. ]\ni :: 1.5s\nj :: 1.0e5\nk :: 0x1f\nl :: 9223372036854775808\n";
    assert_diagnostics(
        src,
        "kanban/kanban.afkd:1:6: error: invalid number `1_`
a :: 1_
     ^^
  hint: `_` goes between two digits, as in `1_000`
kanban/kanban.afkd:2:6: error: invalid number `1__0`
b :: 1__0
     ^^^^
  hint: `_` goes between two digits, as in `1_000`
kanban/kanban.afkd:3:6: error: invalid number `1_.0`
c :: 1_.0
     ^^^^
  hint: `_` goes between two digits, as in `1_000`
kanban/kanban.afkd:4:6: error: invalid number `1._5`
d :: 1._5
     ^^^^
  hint: `_` goes between two digits, as in `1_000`
kanban/kanban.afkd:5:6: error: invalid number `1.0_`
e :: 1.0_
     ^^^^
  hint: `_` goes between two digits, as in `1_000`
kanban/kanban.afkd:6:6: error: invalid number `1.0__5`
f :: 1.0__5
     ^^^^^^
  hint: `_` goes between two digits, as in `1_000`
kanban/kanban.afkd:7:6: error: invalid number `1.`
g :: 1.
     ^^
  hint: write `1.0`
kanban/kanban.afkd:8:8: error: invalid number `1_000.`
h :: [ 1_000. ]
       ^^^^^^
  hint: write `1_000.0`
kanban/kanban.afkd:9:6: error: invalid number `1.5s`
i :: 1.5s
     ^^^^
  hint: a duration's numbers are whole, as in `1500ms` or `1s500ms`
kanban/kanban.afkd:10:6: error: invalid number `1.0e5`
j :: 1.0e5
     ^^^^^
  hint: a float is digits, `.` and digits, as in `1.5`; there is no exponent
kanban/kanban.afkd:11:6: error: invalid number `0x1f`
k :: 0x1f
     ^^^^
  hint: numbers are decimal; there is no hex
kanban/kanban.afkd:12:6: error: invalid number `9223372036854775808`
l :: 9223372036854775808
     ^^^^^^^^^^^^^^^^^^^
  hint: the largest integer is 9223372036854775807
",
    );
    // A literal past the largest double.
    let huge = format!("{}.0", "9".repeat(400));
    let lexed = lex(&huge);
    assert_eq!(lexed.tokens[0].kind, TokenKind::Invalid);
    assert_eq!(
        lexed.diagnostics[0].labels[0].message,
        "the float is too large"
    );
    // Each stands in as one operand.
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
}

#[test]
fn invalid_durations() {
    assert_diagnostics(
        "a :: 30m1h\nb :: 1h2h\nc :: 1h 30m\nd :: 30m \t1h\ne :: 1h30m1h\nf :: 5min\n\
         g :: 1h30\nh :: 1h30_m\ni :: 99999999999999999999s\nj :: 213503982334d15h\n",
        "kanban/kanban.afkd:1:6: error: invalid duration `30m1h`
a :: 30m1h
     ^^^^^
  hint: a duration's units go from largest to smallest, each once: write `1h30m`
kanban/kanban.afkd:2:6: error: invalid duration `1h2h`
b :: 1h2h
     ^^^^
  hint: a duration's units go from largest to smallest, each once: write `3h`
kanban/kanban.afkd:3:6: error: invalid duration `1h 30m`
c :: 1h 30m
     ^^^^^^
  hint: a duration has no spaces inside: write `1h30m`
kanban/kanban.afkd:4:6: error: invalid duration `30m \t1h`
d :: 30m \t1h
     ^^^^^^^
  hint: a duration has no spaces inside: write `1h30m`
kanban/kanban.afkd:5:6: error: invalid duration `1h30m1h`
e :: 1h30m1h
     ^^^^^^^
  hint: a duration's units go from largest to smallest, each once: write `2h30m`
kanban/kanban.afkd:6:6: error: invalid duration `5min`
f :: 5min
     ^^^^
  hint: unknown unit `min`; a duration's units are `d`, `h`, `m`, `s` and `ms`
kanban/kanban.afkd:7:6: error: invalid duration `1h30`
g :: 1h30
     ^^^^
  hint: each part of a duration is a number and a unit, as in `1h30m`
kanban/kanban.afkd:8:6: error: invalid duration `1h30_m`
h :: 1h30_m
     ^^^^^^
  hint: `_` goes between two digits, as in `1_000`
kanban/kanban.afkd:9:6: error: invalid duration `99999999999999999999s`
i :: 99999999999999999999s
     ^^^^^^^^^^^^^^^^^^^^^
  hint: the duration is too large
kanban/kanban.afkd:10:6: error: invalid duration `213503982334d15h`
j :: 213503982334d15h
     ^^^^^^^^^^^^^^^^
  hint: the duration is too large
",
    );
    // Each part fits; their sum is the first that does not.
    assert!(lex("213503982334d14h").diagnostics.is_empty());
}

#[test]
fn a_split_duration_stands_in_as_one_operand() {
    // The parts and the blanks between them are one invalid literal.
    let kinds = support::kinds("1h 30m + 1s");
    assert_eq!(
        kinds,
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
    assert_eq!(lex("1h 30m + 1s").diagnostics.len(), 1);
    assert_eq!(
        lex("1h\t30m").diagnostics[0].message,
        "invalid duration `1h\t30m`"
    );
    // A number with no unit after a blank is not part of the duration: the parser
    // reports the missing separator, as it does after any operand.
    let lexed = lex("1h 30");
    assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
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
    assert!(lex("1h\n30m").diagnostics.is_empty());
}

#[test]
fn an_unterminated_block_comment() {
    // The inner `/* … */` closes; the outer one never does.
    assert_diagnostics(
        "/* open /* nested */\nx :: 1\n",
        "kanban/kanban.afkd:1:1: error: unterminated block comment
/* open /* nested */
^^
  hint: close it with `*/`; block comments nest, so every `/*` needs one
",
    );
}

#[test]
fn an_unterminated_interpolation_is_one_error_not_a_cascade() {
    // Read as code, the string's closing `"` would open a second, unterminated string;
    // only the interpolation is reported.
    assert_diagnostics(
        "x :: \"try #{attempt + 1\"\n",
        "kanban/kanban.afkd:1:11: error: unterminated interpolation
x :: \"try #{attempt + 1\"
          ^^
  hint: close it with `}` on the same line; `##{` writes a literal `#{`
",
    );
}

#[test]
fn a_v1_comment_and_a_shebang_off_line_one() {
    // Each is skipped to its line end, so its text raises nothing more.
    assert_diagnostics(
        "# v1 comment: \"unclosed\nx :: 1\n#!/bin/sh\n",
        "kanban/kanban.afkd:1:1: error: `#` does not start a comment
# v1 comment: \"unclosed
^
  hint: use `//`
kanban/kanban.afkd:3:1: error: `#!` is only allowed as the first line of a file
#!/bin/sh
^^
  hint: delete it; only line 1 may start with `#!`
",
    );
}

#[test]
fn a_v1_range_and_a_v1_continuation() {
    assert_diagnostics(
        "poll :: 2m..3m\nx :: 1 + \\\n  2\n",
        "kanban/kanban.afkd:1:11: error: `..` is not an operator
poll :: 2m..3m
          ^^
  hint: a jitter range is `2m~3m`; `..<` is the loop range
kanban/kanban.afkd:2:10: error: `\\` continues a line only on a `$` line
x :: 1 + \\
         ^
  hint: wrap an expression that spans lines in parentheses
",
    );
}

#[test]
fn a_dollar_line_off_the_start_of_its_line_and_an_empty_one() {
    assert_diagnostics(
        "on_run() { $ make }\n",
        "kanban/kanban.afkd:1:12: error: a `$` command must start its line or follow `:=`, `=` or `return`
on_run() { $ make }
           ^
  hint: the command runs to the end of the line, so nothing can follow it: write `r := $ …` on its own line, or call `sh(…)`
",
    );
    assert_diagnostics(
        "on_run() {\n  $  \n}\n",
        "kanban/kanban.afkd:2:3: error: a `$` line needs a command\n  $  \n  ^\n  \
         hint: write the command after `$`, as in `$ make test`\n",
    );
}

#[test]
fn a_dollar_command_where_no_value_goes() {
    // The card's case: a `$` inside a condition takes the rest of the line, `{` too.
    assert_diagnostics(
        "if $ test -f x {\n",
        "kanban/kanban.afkd:1:4: error: a `$` command must start its line or follow `:=`, `=` or `return`
if $ test -f x {
   ^
  hint: the command runs to the end of the line, so nothing can follow it: write `r := $ …` on its own line, or call `sh(…)`
",
    );
    // An argument, a compound assignment, a statement after a `{` or `;` on its line,
    // and a value after the first of a `return`: each is the one error, at the `$`.
    for (src, col) in [
        ("r := f($ ls 日本)", 8),
        ("x += $ ls", 6),
        ("x -= $ ls", 6),
        ("on_run() { r := $ make }", 17),
        ("if ok { x = $ make }", 13),
        ("a := 1; b := $ ls", 14),
        ("return a, $ ls", 11),
    ] {
        let caret = format!("{}^", " ".repeat(col - 1));
        assert_diagnostics(
            &format!("{src}\n"),
            &format!(
                "kanban/kanban.afkd:1:{col}: error: a `$` command must start its line or follow `:=`, `=` or `return`
{src}
{caret}
  hint: the command runs to the end of the line, so nothing can follow it: write `r := $ …` on its own line, or call `sh(…)`
"
            ),
        );
    }
    // Inside a `#{…}` the `$` takes the closing `}"` too, so the interpolation never
    // closes; that is the one error.
    assert_diagnostics(
        "s := \"#{x = $ ls}\"\n",
        "kanban/kanban.afkd:1:7: error: unterminated interpolation
s := \"#{x = $ ls}\"
      ^^
  hint: close it with `}` on the same line; `##{` writes a literal `#{`
",
    );
}

#[test]
fn stray_characters_and_a_non_ascii_identifier() {
    // A lone `?` is a token, the optional type's mark: only the parser judges it.
    assert_diagnostics(
        "x :: a ? b & c @ d\n名前 :: café\n",
        "kanban/kanban.afkd:1:12: error: unexpected `&`
x :: a ? b & c @ d
           ^
  hint: `&&` is logical and
kanban/kanban.afkd:1:16: error: unexpected character `@`
x :: a ? b & c @ d
               ^
  hint: delete it
kanban/kanban.afkd:2:1: error: invalid identifier `名前`
名前 :: café
^^^^
  hint: an identifier is ASCII letters, digits and `_`
kanban/kanban.afkd:2:7: error: invalid identifier `café`
名前 :: café
        ^^^^
  hint: an identifier is ASCII letters, digits and `_`
",
    );
}

#[test]
fn every_error_in_a_file_is_reported_in_source_order() {
    // One of each kind, interleaved with good lines, the interpolation's inner error
    // raised after its string's own in lexing order: all of them come back, sorted.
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
            &TokenKind::Ident("ok".to_string()),
        ]
    );
}

#[test]
fn a_single_quote_and_a_backtick_string_inside_an_interpolation() {
    assert_diagnostics(
        // A closed run is one token, so its text raises nothing; an unclosed `'` is itself.
        "name :: 'kanban'\nX :: \"媒体 #{`a`} done\"\nSAY :: 'say \"hi\" ✓'\nTITLE :: 'it\n",
        r##"kanban/kanban.afkd:1:9: error: unexpected character `'`
name :: 'kanban'
        ^^^^^^^^
  hint: strings are written in double quotes: "kanban"
kanban/kanban.afkd:2:12: error: a backtick string cannot appear inside `#{...}`
X :: "媒体 #{`a`} done"
             ^
  hint: bind the text to a local first, then interpolate the local
kanban/kanban.afkd:2:14: error: a backtick string cannot appear inside `#{...}`
X :: "媒体 #{`a`} done"
               ^
  hint: bind the text to a local first, then interpolate the local
kanban/kanban.afkd:3:8: error: unexpected character `'`
SAY :: 'say "hi" ✓'
       ^^^^^^^^^^^^
  hint: strings are written in double quotes: "say \"hi\" ✓"
kanban/kanban.afkd:4:10: error: unexpected character `'`
TITLE :: 'it
         ^
  hint: strings are written in double quotes: "..."
"##,
    );
}
