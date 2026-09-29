//! `$` lines (lang-v2 §7.11): the raw rest of the line, `\` continuations, and
//! interpolation, lexed without any of the language's own comment, separator or brace
//! rules.

mod support;

use afkd_lang::{lex, Segment, TokenKind};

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
    let src = "on_run(run) {\n  $ echo a // b; c } /* d\n}\n";
    assert_eq!(shell_lines(src), [["echo a // b; c } /* d"]]);
    // The `}` on the `$` line closes nothing: the block ends at the next line's.
    use TokenKind::*;
    let kinds = support::kinds(src);
    assert!(matches!(kinds[6], Shell(_)), "{kinds:?}");
    assert_eq!(
        kinds[..6],
        [
            Ident("on_run".into()),
            LParen,
            Ident("run".into()),
            RParen,
            LBrace,
            Newline
        ]
    );
    assert_eq!(kinds[7..], [Newline, RBrace, Newline, Eof]);
}

#[test]
fn the_specs_on_start_example() {
    // §7.11's example, its file removal swapped for an `ls` of the same shape.
    let src = "on_start() {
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
            vec!["git fetch origin master".to_string()],
            vec!["git reset --hard".to_string()],
            vec![
                "ls -l ".to_string(),
                "#{path}".to_string(),
                " $AFKD_SCRATCH_DIR/*.ok".to_string(),
            ],
            // The `\` and newline reach the shell, with the next line's indentation.
            vec![
                "cd web && \\\n    pnpm install --frozen-lockfile && \\\n    pnpm build"
                    .to_string()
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
    let lexed = lex(src);
    // The inner name is not an identifier; everything else is the shell's text.
    let messages: Vec<_> = lexed
        .diagnostics
        .iter()
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(messages, ["invalid identifier `名前`"]);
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
