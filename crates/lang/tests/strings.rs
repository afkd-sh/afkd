//! `"…"` strings and backtick strings (lang-v2 §2.6): escapes, interpolation, and the
//! closing fence's dedent, over the spec's own examples and text that breaks naive
//! lexers — nested strings, wide glyphs, blank lines, backticks inside a fence.

mod support;

use afkd_lang::{lex, Segment, TokenKind};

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
  Implement task.md, try #{attempt}.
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
    assert_eq!(before, "Implement task.md, try ");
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
