//! `"…"` strings and backtick strings (reference §1.8): escapes, interpolation, and the
//! closing fence's dedent, over the spec's own examples and text that breaks naive
//! lexers — nested strings, wide glyphs, blank lines, backticks inside a fence.

use afkd_lang::{lex, parse, Item, Segment, Token, TokenKind};

use crate::support;

/// The segments of the one string-like token `src` starts with, as text or as the
/// `#{…}` source slice, after checking the file lexed cleanly.
fn segments(src: &str) -> Vec<String> {
    let lexed = lex(src);
    assert!(
        lexed.diagnostics.is_empty(),
        "{src:?}: {:?}",
        lexed.diagnostics
    );
    let (TokenKind::Str(segments) | TokenKind::Fenced(segments)) = &lexed.tokens[0].kind else {
        panic!("{src:?} starts with {:?}", lexed.tokens[0].kind);
    };
    segments
        .iter()
        .map(|segment| match segment {
            Segment::Text(text) => text.clone(),
            Segment::Interp(interp) => src[interp.span.start..interp.span.end].to_string(),
        })
        .collect()
}

#[test]
fn the_specs_backtick_examples_dedent_to_their_text() {
    // §2.6 verbatim: a single fence with an interpolation, and a double fence holding
    // single backticks and a ``` fence as content.
    let src = r#"TASK_PROMPT :: `
  Implement task/README.md, try #{attempt}.
  Keep changes minimal.
  `

DISCUSS_PROMPT :: ``
  Say "looks good" when done. Start with `## Problem`.
  ```
  refactor(tui): rip out the sparkline
  ```
  ``
"#;
    let lexed = lex(src);
    assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
    let fenced: Vec<_> = lexed
        .tokens
        .iter()
        .filter(|t| matches!(t.kind, TokenKind::Fenced(_)))
        .collect();
    assert_eq!(fenced.len(), 2);

    let TokenKind::Fenced(task) = &fenced[0].kind else {
        unreachable!("filtered to fenced tokens")
    };
    let [Segment::Text(before), Segment::Interp(attempt), Segment::Text(after)] = &task[..] else {
        panic!("{task:?}");
    };
    assert_eq!(before, "Implement task/README.md, try ");
    assert_eq!(&src[attempt.span.start..attempt.span.end], "#{attempt}");
    assert_eq!(after, ".\nKeep changes minimal.");

    assert_eq!(
        support::text(&fenced[1].kind),
        "Say \"looks good\" when done. Start with `## Problem`.\n```\nrefactor(tui): rip out the sparkline\n```"
    );
}

#[test]
fn a_fence_keeps_blank_lines_and_deeper_indentation() {
    // A whitespace-only line is an empty line whatever its width; indentation past
    // the closing fence's is content. The newline after the opener and the one before
    // the closer are dropped, so a blank first or last line survives as one `\n`.
    let src = "`\n\n    first\n      nested\n  \n\t\n    last\n\n    `\n";
    assert_eq!(segments(src), ["\nfirst\n  nested\n\n\nlast\n"]);
    // A fence with nothing between opener and closer is the empty string.
    assert_eq!(segments("``\n``\n"), Vec::<String>::new());
    // A tab-indented closer strips tabs; blanks around the fences are allowed.
    assert_eq!(
        segments("`  \n\t\talpha\n\t\t\tbeta\n\t\t`  \n"),
        ["alpha\n\tbeta"]
    );
    // CRLF line ends are line ends, not text.
    assert_eq!(segments("`\r\n  one\r\n  two\r\n  `\r\n"), ["one\ntwo"]);
}

#[test]
fn a_run_of_other_backticks_is_content() {
    // Longer and shorter runs, and a run of the right length with text beside it, do
    // not close a double fence; only a line of exactly two does.
    let src = "``\n  `code` and ```\n  ```` four\n  x ``\n  ``\n";
    assert_eq!(segments(src), ["`code` and ```\n```` four\nx ``"]);
}

#[test]
fn wide_and_multi_byte_text_passes_through_untouched() {
    assert_eq!(segments("\"名前 🦀 — ✓ é\""), ["名前 🦀 — ✓ é"]);
    assert_eq!(
        segments("`\n    日本語のテキスト #{n}\n    絵文字 😀🎉\n    `\n"),
        ["日本語のテキスト ", "#{n}", "\n絵文字 😀🎉"]
    );
}

#[test]
fn every_escape_and_nothing_else_is_resolved() {
    assert_eq!(segments(r#""q\" b\\ n\n t\t""#), ["q\" b\\ n\n t\t"]);
    // Backtick strings have no escapes.
    assert_eq!(segments("`\n  a\\n \\\" b\n  `\n"), ["a\\n \\\" b"]);
}

#[test]
fn interpolation_nests_strings_and_stops_at_its_own_brace() {
    // A `}` inside a nested string does not close the interpolation; a map literal's
    // braces do not either.
    let src = r##""#{env.get("X") ?? "}"} and #{len({ a: 1 })}!""##;
    assert_eq!(
        segments(src),
        [
            r#"#{env.get("X") ?? "}"}"#,
            " and ",
            "#{len({ a: 1 })}",
            "!"
        ]
    );
    let TokenKind::Str(parts) = &lex(src).tokens[0].kind else {
        unreachable!("checked by `segments`")
    };
    let Segment::Interp(first) = &parts[0] else {
        unreachable!("checked by `segments`")
    };
    let kinds: Vec<_> = first.tokens.iter().map(|t| &t.kind).collect();
    assert_eq!(kinds.len(), 8, "env . get ( \"X\" ) ?? \"}}\": {kinds:?}");
    assert_eq!(support::text(kinds[7]), "}");
}

#[test]
fn a_literal_hash_brace_and_the_rest_of_the_specs_string_examples() {
    // §2.6's examples, one per line.
    assert_eq!(segments(r##""#{HOME}/.cargo/""##), ["#{HOME}", "/.cargo/"]);
    assert_eq!(
        segments(r#""try #{attempt + 1} of #{tries}""#),
        ["try ", "#{attempt + 1}", " of ", "#{tries}"]
    );
    assert_eq!(segments(r#""git log HEAD@{1}""#), ["git log HEAD@{1}"]);
    assert_eq!(segments(r#""literal ##{x}""#), ["literal #{x}"]);
    assert_eq!(
        segments(r#""cat $AFKD_SCRATCH_DIR/plan.md""#),
        ["cat $AFKD_SCRATCH_DIR/plan.md"]
    );
    // `##{` in a fence too, and a lone `#` is text everywhere.
    assert_eq!(segments("`\n  ##{x} # #{y}\n  `\n"), ["#{x} # ", "#{y}"]);
}

/// `n` interpolations, each in a string of its own, around `inside`.
fn nest(n: usize, inside: &str) -> String {
    "\"#{".repeat(n) + inside + &"}\"".repeat(n)
}

/// The segments of the string `wrappers` interpolations into the first string in
/// `tokens`, each wrapper an interpolation that is a whole string's first segment.
fn innermost(tokens: &[Token], wrappers: usize) -> &[Segment] {
    let mut kind = tokens
        .iter()
        .map(|t| &t.kind)
        .find(|kind| matches!(kind, TokenKind::Str(_)))
        .expect("a string");
    for level in 0..wrappers {
        let TokenKind::Str(segments) = kind else {
            panic!("level {level} is {kind:?}");
        };
        let Some(Segment::Interp(interp)) = segments.first() else {
            panic!("level {level} starts with {:?}", segments.first());
        };
        kind = &interp.tokens[0].kind;
    }
    let TokenKind::Str(segments) = kind else {
        panic!("the innermost level is {kind:?}");
    };
    segments
}

/// Runs `f` on a thread with the stack a config load gets, which a tree nested to the
/// bound needs in a debug build.
fn on_a_load_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(afkd_lang::parser::LOAD_STACK)
        .spawn(f)
        .expect("spawn the lexing thread")
        .join()
        .expect("the lexer stayed inside its stack")
}

#[test]
fn an_interpolation_nested_past_the_bound_is_one_error_and_the_next_line_lexes() {
    on_a_load_stack(|| {
        let src = format!("X :: {}\nY :: 1\n", nest(300, "\"a\""));
        // The `#{` that opens level 256, the parser's bound.
        let (crossing, _) = src.match_indices("#{").nth(255).unwrap();
        let lexed = lex(&src);
        let [diag] = lexed.diagnostics.as_slice() else {
            panic!("{:?}", lexed.diagnostics);
        };
        assert_eq!(diag.message, "nesting deeper than 256");
        assert_eq!((diag.span.start, diag.span.end), (crossing, crossing + 2));
        assert!(lexed.too_deep);
        let after: Vec<_> = lexed.tokens[3..].iter().map(|t| &t.kind).collect();
        assert_eq!(
            after,
            [
                &TokenKind::Newline,
                &TokenKind::Ident("Y".into()),
                &TokenKind::ColonColon,
                &TokenKind::Int(1),
                &TokenKind::Newline,
                &TokenKind::Eof,
            ]
        );

        let parsed = parse(&src, support::agents());
        assert_eq!(parsed.diagnostics, lexed.diagnostics);
        let names: Vec<_> = parsed
            .file
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Decl(decl) => Some(decl.name.name.as_str()),
                Item::Daemon(_) | Item::Test(_) => None,
            })
            .collect();
        assert_eq!(names, ["X", "Y"]);

        // In brackets, which an unterminated `#{` would cascade through, and with a
        // second nest and a bracket nest past the bound after it: still the one error,
        // the lexer's, at the first nest.
        let deep = nest(300, "\"a\"");
        for src in [
            format!("X :: [ {deep}, 1 ]\nY :: {deep}\nZ :: 1\n"),
            format!("X :: len({deep}, 1)\nY :: {deep}\nZ :: 1\n"),
            format!(
                "X :: len({deep})\nY :: {}{}\n",
                "[".repeat(300),
                "]".repeat(300)
            ),
        ] {
            let (crossing, _) = src.match_indices("#{").nth(255).unwrap();
            let parsed = parse(&src, support::agents());
            let [diag] = parsed.diagnostics.as_slice() else {
                panic!("{:?}", parsed.diagnostics);
            };
            assert_eq!(diag.message, "nesting deeper than 256");
            assert_eq!(diag.span.start, crossing);
            assert_eq!(parsed.file.items.len(), src.lines().count());
        }
    });
}

#[test]
fn the_skipped_interpolation_ends_where_the_lexer_would_end_it() {
    // What the skip past the bound reads as code without lexing it, beside what the
    // lexer makes of the same text one level deep: where a `}` closes, and whether one
    // does on the line.
    let closed = [
        "name",
        r#"env.get("X") ?? "}""#,
        "len({ a: 1 })",
        r#""a \" } b""#,
        r###""##{ not }""###,
        r#""日本 #{"✓}"} 😀""#,
        "x /* } /* } */ */ + 1",
        "'}'",
        "`",
    ];
    let unclosed = ["f( }", "x // }", "$ echo }", "# }", "\"open"];
    on_a_load_stack(move || {
        for (inside, closes) in closed
            .iter()
            .map(|s| (s, true))
            .chain(unclosed.iter().map(|s| (s, false)))
        {
            let string = format!("\"#{{{inside}}} tail\"");
            for wrappers in [0, 255] {
                let src = format!("X :: {}\n", nest(wrappers, &string));
                let lexed = lex(&src);
                let errors: Vec<_> = lexed.diagnostics.iter().map(|d| &d.message).collect();
                if !closes {
                    assert_eq!(
                        errors,
                        ["unterminated interpolation"],
                        "{inside:?} in {wrappers}"
                    );
                    assert_eq!(
                        lexed.diagnostics[0].span.start, 6,
                        "{inside:?} in {wrappers}"
                    );
                    continue;
                }
                let segments = innermost(&lexed.tokens, wrappers);
                let [Segment::Interp(interp), Segment::Text(tail)] = segments else {
                    panic!("{inside:?} in {wrappers}: {segments:?}");
                };
                let span = &src[interp.span.start..interp.span.end];
                assert_eq!(span, format!("#{{{inside}}}"), "in {wrappers}");
                assert_eq!(tail, " tail", "{inside:?} in {wrappers}");
                if wrappers > 0 {
                    assert_eq!(errors, ["nesting deeper than 256"], "{inside:?}");
                }
            }
        }
    });
}
