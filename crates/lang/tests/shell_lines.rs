//! `$` commands (reference §4.10): the raw rest of the line, `\` continuations, and
//! interpolation, lexed without any of the language's own comment, separator or brace
//! rules, as a statement or as the `afkd.Process_Result` value of a `:=`, `=` or
//! `return`, after the `$(…)` options a line may take.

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
fn options_after_the_dollar_are_code_and_the_rest_is_the_command() {
    // The options close at their own `)`, past a string's and a call's; the command after
    // them is raw as ever, `#{…}` and all.
    let src = "$(timeout=10m, env={ A: \"x)y\" }, cwd=dir(\"w\")) cargo test #{n}\n";
    assert_eq!(shell_lines(src), [["cargo test ", "#{n}"]]);
    let expected = r##"1:1 ShellOptions "$(timeout=10m, env={ A: \"x)y\" }, cwd=dir(\"w\"))"
    1:3 Ident(timeout) "timeout"
    1:10 Eq "="
    1:11 Duration(10m) "10m"
    1:14 Comma ","
    1:16 Ident(env) "env"
    1:19 Eq "="
    1:20 LBrace "{"
    1:22 Ident(A) "A"
    1:23 Colon ":"
    1:25 Str "\"x)y\""
      text "x)y"
    1:31 RBrace "}"
    1:32 Comma ","
    1:34 Ident(cwd) "cwd"
    1:37 Eq "="
    1:38 Ident(dir) "dir"
    1:41 LParen "("
    1:42 Str "\"w\""
      text "w"
    1:45 RParen ")"
1:47 Shell " cargo test #{n}"
  text "cargo test "
  interp "#{n}"
    1:61 Ident(n) "n"
1:63 Newline "\n"
2:1 Eof ""
"##;
    assert_eq!(support::dump(src), expected);
}

#[test]
fn options_go_on_a_dollar_value_and_before_a_continued_command() {
    let src = "r := $(capture=false) ls\n$(cwd=\"w\") make \\\n  all\n";
    assert_eq!(shell_lines(src), [vec!["ls"], vec!["make \\\n  all"]]);
    let options = lex(src)
        .tokens
        .iter()
        .filter(|t| matches!(t.kind, TokenKind::ShellOptions(_)))
        .count();
    assert_eq!(options, 2);
}

#[test]
fn a_blank_after_the_dollar_keeps_a_subshell_a_command() {
    let src = "$ (cd web && make)\n";
    assert_eq!(shell_lines(src), [["(cd web && make)"]]);
    assert!(!support::kinds(src)
        .iter()
        .any(|kind| matches!(kind, TokenKind::ShellOptions(_))));
}

#[test]
fn unclosed_options_are_one_error_and_take_the_line() {
    let src = "$(timeout=1m cargo test \"a)\"\nx :: 1\n";
    let lexed = lex(src);
    let messages: Vec<(&str, Vec<&str>)> = lexed
        .diagnostics
        .iter()
        .map(|d| {
            let labels = d.labels.iter().map(|l| l.message.as_str()).collect();
            (d.message.as_str(), labels)
        })
        .collect();
    assert_eq!(
        messages,
        [(
            "unterminated `$(`",
            vec![
                "close the options with `)` on the `$`'s line, as in `$(timeout=1h) make`; \
                 a command that starts with a subshell is written `$ (…)`, with a blank"
            ]
        )]
    );
    // The rest of the line is neither code nor a command, and the next line lexes as ever.
    let kinds = support::kinds(src);
    assert!(matches!(&kinds[0], TokenKind::ShellOptions(_)), "{kinds:?}");
    assert_eq!(kinds[1], TokenKind::Shell(Vec::new()));
    assert_eq!(
        kinds[2..4],
        [TokenKind::Newline, TokenKind::Ident("x".into())]
    );

    // So do the lines a trailing `\` continues the command onto, a CRLF's too: still one error.
    let continued = "$(timeout=1m cargo test \\\r\n  --workspace \\\n  --locked\nx :: 1\n";
    assert_eq!(lex(continued).diagnostics.len(), 1, "{continued:?}");
    let kinds = support::kinds(continued);
    assert_eq!(kinds[1], TokenKind::Shell(Vec::new()));
    assert_eq!(
        kinds[2..4],
        [TokenKind::Newline, TokenKind::Ident("x".into())]
    );
}

#[test]
fn a_backtick_string_in_options_is_refused_naming_them() {
    // A backtick string spans lines, and options close on the `$`'s line, as a `#{…}` does.
    let lexed = lex("$(cwd=`web`) make\n");
    let messages: Vec<(&str, Vec<&str>)> = lexed
        .diagnostics
        .iter()
        .map(|d| {
            let labels = d.labels.iter().map(|l| l.message.as_str()).collect();
            (d.message.as_str(), labels)
        })
        .collect();
    // Each backtick of the pair is one, as in a `#{…}`.
    let refused = (
        "a backtick string cannot appear inside `$(...)`",
        vec!["bind the text to a local first, then pass the local"],
    );
    assert_eq!(messages, [refused.clone(), refused]);
}
