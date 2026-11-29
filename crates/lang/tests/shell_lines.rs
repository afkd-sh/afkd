//! `$` commands (reference §4.10): the raw rest of the line, `\` continuations, and
//! interpolation, lexed without any of the language's own comment, separator or brace
//! rules, as a statement or as the `afkd.Process_Result` value of a `:=`, `=` or
//! `return`.

use afkd_lang::{lex, Keyword, Segment, TokenKind};

use crate::support;

/// Each `$` line of `src` as its segments — text, or the `#{…}` source slice — after
/// checking the file lexed cleanly.
fn shell_lines(src: &str) -> Vec<Vec<String>> {
    let lexed = lex(src);
    assert!(
        lexed.diagnostics.is_empty(),
        "{src:?}: {:?}",
        lexed.diagnostics
    );
    lexed
        .tokens
        .iter()
        .filter_map(|t| match &t.kind {
            TokenKind::Shell(segments) => Some(
                segments
                    .iter()
                    .map(|segment| match segment {
                        Segment::Text(text) => text.clone(),
                        Segment::Interp(i) => src[i.span.start..i.span.end].to_string(),
                    })
                    .collect(),
            ),
            _ => None,
        })
        .collect()
}

#[test]
fn comments_separators_and_braces_on_a_dollar_line_are_the_shells() {
    use TokenKind::*;
    let src = "on_run proc(run) {\n  $ echo a // b; c } /* d\n}\n";
    assert_eq!(shell_lines(src), [["echo a // b; c } /* d"]]);
    // The `}` on the `$` line closes nothing: the block ends at the next line's.
    let kinds = support::kinds(src);
    assert!(matches!(kinds[7], Shell(_)), "{kinds:?}");
    assert_eq!(
        kinds[..7],
        [
            Ident("on_run".into()),
            Kw(Keyword::Proc),
            LParen,
            Ident("run".into()),
            RParen,
            LBrace,
            Newline
        ]
    );
    assert_eq!(kinds[8..], [Newline, RBrace, Newline, Eof]);
}

#[test]
fn the_specs_on_start_example() {
    // §7.11's example, its file removal swapped for an `ls` of the same shape.
    let src = "on_start proc() {
  $ git fetch origin master
  $ git reset --hard
  $ ls -l #{path} $AFKD_SCRATCH_DIR/*.ok
  $ cd web && \\
    pnpm install --frozen-lockfile && \\
    pnpm build
}
";
    assert_eq!(
        shell_lines(src),
        [
            vec!["git fetch origin master".to_owned()],
            vec!["git reset --hard".to_owned()],
            vec![
                "ls -l ".to_owned(),
                "#{path}".to_owned(),
                " $AFKD_SCRATCH_DIR/*.ok".to_owned(),
            ],
            // The `\` and newline reach the shell, with the next line's indentation.
            vec![
                "cd web && \\\n    pnpm install --frozen-lockfile && \\\n    pnpm build".to_owned()
            ],
        ]
    );
    // The continued command is one token ending at its last line.
    let lexed = lex(src);
    let continued = lexed
        .tokens
        .iter()
        .filter(|t| matches!(t.kind, TokenKind::Shell(_)))
        .nth(3)
        .expect("four $ lines");
    assert!(src[continued.span.start..continued.span.end].ends_with("pnpm build"));
}

#[test]
fn interpolation_and_its_escape_on_a_dollar_line() {
    let src = "x :: 1\n$ grep -q '##{' #{file} && echo \"$HOME 🦀 #{名前}\"\n";
    // The inner name is not an identifier (`conformance/lexical/dollar_lines.afk`);
    // everything else is the shell's text.
    let lexed = lex(src);
    let TokenKind::Shell(segments) = &lexed.tokens[4].kind else {
        panic!("{:?}", lexed.tokens[4]);
    };
    let texts: Vec<_> = segments
        .iter()
        .map(|segment| match segment {
            Segment::Text(text) => text.as_str(),
            Segment::Interp(i) => &src[i.span.start..i.span.end],
        })
        .collect();
    assert_eq!(
        texts,
        [
            "grep -q '#{' ",
            "#{file}",
            " && echo \"$HOME 🦀 ",
            "#{名前}",
            "\""
        ]
    );
}

#[test]
fn a_dollar_line_at_the_end_of_the_file_and_a_continuation_into_it() {
    assert_eq!(shell_lines("$ make"), [["make"]]);
    assert_eq!(shell_lines("$ make \\"), [["make \\"]]);
    // CRLF: the `\r` ends the line, before and after a continuation.
    assert_eq!(
        shell_lines("$ a \\\r\n  b\r\n$ c\r\n"),
        [["a \\\n  b"], ["c"]]
    );
}

#[test]
fn only_the_first_thing_on_a_line_starts_a_dollar_line() {
    // Blanks and a block comment before it still leave it first; a `$` inside a string
    // is text.
    assert_eq!(
        shell_lines("\t $ one\n/* c */ $ two\nx :: \"$ three\"\n"),
        [["one"], ["two"]]
    );
}

#[test]
fn a_dollar_value_lexes_as_the_statement_form_does() {
    // After `:=`, `=` (a place, or `_`) and `return`, the rest of the line is the same
    // raw command a statement `$` line takes: comments, `;`, `}`, interpolation,
    // continuations and CRLF alike.
    let commands = [
        "echo a // b; c } /* d",
        "printf '%s' #{name} \"$HOME 🦀 日本\" '##{'",
        "cargo test \\\n    --workspace",
        "false",
    ];
    for command in commands {
        let statement = shell_lines(&format!("on_run proc() {{\n  $ {command}\n}}\n"));
        for head in ["x :=", "_ =", "m.k =", "rs[0] =", "return"] {
            for eol in ["\n", "\r\n"] {
                let src =
                    format!("on_run proc() {{\n  {head} $ {command}\n}}\n").replace('\n', eol);
                let value = shell_lines(&src);
                let statement = match eol {
                    "\n" => statement.clone(),
                    _ => shell_lines(
                        &format!("on_run proc() {{\n  $ {command}\n}}\n").replace('\n', eol),
                    ),
                };
                assert_eq!(value, statement, "{src:?}");
            }
        }
    }
    // The value takes no blank to follow its operator, and a destructuring's too.
    assert_eq!(shell_lines("x :=$ ls\na, b = $ ls\n"), [["ls"], ["ls"]]);
}

#[test]
fn a_paren_right_after_the_dollar_is_the_commands_text() {
    // Each is one `Shell` token that starts at its `$`, with no diagnostic, and no token
    // after it but the line's end (`shell_lines` checks the file lexed cleanly).
    for (src, text) in [
        ("$(cd web && make)\n", "(cd web && make)"),
        ("r := $(timeout=1m) ls\n", "(timeout=1m) ls"),
        (
            "$(timeout=1m cargo test \"a)\"\n",
            "(timeout=1m cargo test \"a)\"",
        ),
        (
            "$(timeout=1m cargo test \\\r\n  --workspace \\\n  --locked\nx :: 1\n",
            "(timeout=1m cargo test \\\n  --workspace \\\n  --locked",
        ),
        ("$(cwd=`web`) make\n", "(cwd=`web`) make"),
    ] {
        assert_eq!(shell_lines(src), [[text]], "{src:?}");
        let lexed = lex(src);
        let shell: Vec<_> = lexed
            .tokens
            .iter()
            .filter(|t| matches!(t.kind, TokenKind::Shell(_)))
            .collect();
        assert_eq!(shell.len(), 1, "{src:?}");
        assert_eq!(
            &src[shell[0].span.start..][..1],
            "$",
            "its span starts at the `$`: {src:?}"
        );
    }
}
