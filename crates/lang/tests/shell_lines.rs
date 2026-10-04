//! `$` commands (lang-v2 §7.11): the raw rest of the line, `\` continuations, and
//! interpolation, lexed without any of the language's own comment, separator or brace
//! rules, as a statement or as the `core.Process_Result` value of a `:=`, `=` or
//! `return`.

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
        let statement = shell_lines(&format!("on_run() {{\n  $ {command}\n}}\n"));
        for head in ["x :=", "_ =", "m.k =", "rs[0] =", "return"] {
            for eol in ["\n", "\r\n"] {
                let src = format!("on_run() {{\n  {head} $ {command}\n}}\n").replace('\n', eol);
                let value = shell_lines(&src);
                let statement = match eol {
                    "\n" => statement.clone(),
                    _ => {
                        shell_lines(&format!("on_run() {{\n  $ {command}\n}}\n").replace('\n', eol))
                    }
                };
                assert_eq!(value, statement, "{src:?}");
            }
        }
    }
    // The value takes no blank to follow its operator, and a destructuring's too.
    assert_eq!(shell_lines("x :=$ ls\na, b = $ ls\n"), [["ls"], ["ls"]]);
}

#[test]
fn the_cards_example_checks_clean() {
    let dir = support::config_dir(&[(
        "daemon.afkd",
        r#"import "core"; import "core:schedule"
ship :: proc(name: string) -> core.Process_Result {
  status := $ git status --porcelain
  if status.stdout != "" { fail "dirty tree:\n#{status.stdout}" }

  branch := $ git rev-parse --verify HEAD
  branch = $ git rev-parse --abbrev-ref HEAD
  _ = $ docker stop #{name}           // run it, ignore a failure
  return $ cargo test --workspace     // in a proc returning core.Process_Result
}

site :: service(manual) {
  on_run(run: core.Run) {
    r := ship("web 日本")
    $ echo #{r.code} #{r.stdout}
  }
}
"#,
    )]);
    support::assert_typecheck(dir.path(), &[], &[], "");
}

#[test]
fn a_dollar_value_is_a_process_result() {
    let dir = support::config_dir(&[(
        "daemon.afkd",
        r#"import "core"; import "core:schedule"
Repo :: struct { path: string }

names :: proc() -> string {
  return $ ls
}

site :: service(manual) {
  on_run(run: core.Run) {
    s := "日本"
    s = $ ls
    a, b := $ ls
    repo := Repo{ path: "/srv/ünï" }
    r := $ ls #{repo}
  }
}

lint :: service(manual) {
  on_run(run: core.Run) {
    return $ make lint
  }
}
"#,
    )]);
    support::assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:5:10: error: expected string, found core.Process_Result
  return $ ls
         ^^^^
  note: names returns string (daemon.afkd:4)
daemon.afkd:11:9: error: expected string, found core.Process_Result
    s = $ ls
        ^^^^
  note: s is declared here (daemon.afkd:10)
daemon.afkd:12:13: error: 2 names, but $ ls gives 1 value
    a, b := $ ls
            ^^^^
  hint: give one name per value; _ drops one
daemon.afkd:14:17: error: cannot interpolate a Repo
    r := $ ls #{repo}
                ^^^^
  hint: interpolate one of its fields: #{repo.<field>}
daemon.afkd:20:12: error: a slot returns no value
    return $ make lint
           ^^^^^^^^^^^
  hint: a slot returns nothing: write `return` alone, keep the value in a local, or `fail "reason"`
"#,
    );
}
