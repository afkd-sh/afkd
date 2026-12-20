//! The reference §16.2 diagnostic shape: the text form, byte for byte against the
//! example of lang-design §18.1, and the JSON form read back against the text form of the
//! same diagnostic.

use afkd_lang::{lex, Diagnostic, Lint, SourceFile, Span};

use crate::support::PATH;

/// The spec, for its §18.1 example.
const SPEC: &str = include_str!("../../../docs/lang-design.md");

/// The first fenced block after `### 18.1`, without its fences.
fn spec_example() -> &'static str {
    let section = SPEC
        .split_once("### 18.1 Error shape")
        .expect("lang-design.md has a §18.1")
        .1;
    let block = section
        .split_once("```\n")
        .expect("§18.1 opens an example")
        .1;
    block.split_once("```").expect("§18.1's example closes").0
}

#[test]
fn the_specs_example_renders_byte_for_byte() {
    // A file where line 41 defines `builder` and line 112 misspells it, as the example
    // has it.
    let mut text = String::new();
    for line in 1..=120 {
        text.push_str(match line {
            41 => "builder :: agent(claude) { model \"opus\" }\n",
            112 => "    buidler(prompt(build))\n",
            _ => "// filler\n",
        });
    }
    let file = SourceFile::new("selfdev/selfdev.afk", text);
    let at = |word: &str| {
        let start = file.text().find(word).expect("in the fixture");
        Span::new(start, start + word.len())
    };
    let diag = Diagnostic::error(at("buidler"), "unknown name \"buidler\"")
        .hint_at("did you mean \"builder\"?", at("builder"));
    assert_eq!(diag.render(&file), spec_example());
}

#[test]
fn a_warning_and_labels_with_and_without_a_location() {
    let src = "poll :: 1m\nevery :: 2m\n";
    let file = SourceFile::new(PATH, src);
    let at = |needle: &str| {
        let start = src.find(needle).expect("in the fixture");
        Span::new(start, start + needle.len())
    };
    let diag = Diagnostic::warning(Lint::MonthlyDay, at("2m"), "every is shorter than poll")
        .note_at("poll is set here.", at("1m"))
        .hint("raise it");
    assert_eq!(
        diag.render(&file),
        "kanban/kanban.afk:2:10: warning: every is shorter than poll
every :: 2m
         ^^
  note: poll is set here (kanban/kanban.afk:1).
  hint: raise it
"
    );
}

#[test]
fn carets_sit_under_the_span_past_tabs_and_wide_glyphs() {
    // A tab is reproduced as a tab; a CJK glyph and an emoji take two columns each; an
    // underlined wide glyph takes two carets.
    let src = "\t名前 := 🦀 + x\n";
    let file = SourceFile::new(PATH, src);
    let x = src.find('x').unwrap();
    let crab = src.find('🦀').unwrap();
    assert_eq!(
        Diagnostic::error(Span::new(x, x + 1), "m").render(&file),
        "kanban/kanban.afk:1:12: error: m\n\t名前 := 🦀 + x\n\t             ^\n"
    );
    assert_eq!(
        Diagnostic::error(Span::new(crab, crab + '🦀'.len_utf8()), "m").render(&file),
        "kanban/kanban.afk:1:8: error: m\n\t名前 := 🦀 + x\n\t        ^^\n"
    );
}

#[test]
fn a_span_past_its_line_is_clipped_and_an_empty_one_gets_one_caret() {
    let src = "a :: \"open\nb :: 1\n";
    let file = SourceFile::new(PATH, src);
    // Across the newline: underlined to the end of the first line only.
    assert_eq!(
        Diagnostic::error(Span::new(5, 14), "m").render(&file),
        "kanban/kanban.afk:1:6: error: m\na :: \"open\n     ^^^^^\n"
    );
    // A point mid-line, at a line end, and at the end of the file.
    assert_eq!(
        Diagnostic::error(Span::new(2, 2), "m").render(&file),
        "kanban/kanban.afk:1:3: error: m\na :: \"open\n  ^\n"
    );
    assert_eq!(
        Diagnostic::error(Span::new(10, 10), "m").render(&file),
        "kanban/kanban.afk:1:11: error: m\na :: \"open\n          ^\n"
    );
    assert_eq!(
        Diagnostic::error(Span::new(src.len(), src.len()), "m").render(&file),
        "kanban/kanban.afk:3:1: error: m\n\n^\n"
    );
}

#[test]
fn positions_count_characters_and_clamp() {
    let file = SourceFile::new(PATH, "é🦀\nx");
    let at = |offset| {
        let p = file.position(offset);
        (p.line, p.col, p.byte)
    };
    assert_eq!(at(0), (1, 1, 0));
    assert_eq!(at(2), (1, 2, 2));
    // Inside the crab: its start.
    assert_eq!(at(4), (1, 2, 2));
    assert_eq!(at(6), (1, 3, 6));
    assert_eq!(at(7), (2, 1, 7));
    assert_eq!(at(99), (2, 2, 8));
}

/// The fields a text render shows, parsed back out of it: `file`, `line`, `col`,
/// `severity`, `message`, the `source` line, and each label's rendered text.
fn read_text(text: &str) -> serde_json::Value {
    let mut lines = text.lines();
    let headline = lines.next().expect("a headline");
    let mut parts = headline.splitn(3, ": ");
    let place = parts.next().expect("a place");
    let severity = parts.next().expect("a severity");
    let message = parts.next().expect("a message");
    let mut place = place.rsplitn(3, ':');
    let col: usize = place.next().expect("a column").parse().expect("a number");
    let line: usize = place.next().expect("a line").parse().expect("a number");
    let file = place.next().expect("a file");
    let source = lines.next().expect("a source line");
    let _carets = lines.next().expect("a caret line");
    let labels: Vec<_> = lines.collect();
    let of = |kind: &str| -> Vec<String> {
        labels
            .iter()
            .filter_map(|l| l.strip_prefix(&format!("  {kind}: ")))
            .map(str::to_owned)
            .collect()
    };
    serde_json::json!({
        "file": file,
        "line": line,
        "col": col,
        "severity": severity,
        "message": message,
        "source": source,
        "hints": of("hint"),
        "notes": of("note"),
    })
}

#[test]
fn the_json_form_reads_the_same_values_as_the_text_form() {
    // Real lexer diagnostics over wide text, a tab, a hint with `: ` in it and a note
    // with a location: each one's JSON must agree with its own text render, field by
    // field.
    let src = "\t名前 :: \"値 \\q\"\n\
               wait :: 30m1h\n\
               prompt :: `\n    🦀 one\n  two\n    `\n\
               open :: \"no end\n";
    let file = SourceFile::new(PATH, src);
    let lexed = lex(src);
    assert_eq!(lexed.diagnostics.len(), 5, "{:?}", lexed.diagnostics);
    for diag in &lexed.diagnostics {
        let text = diag.render(&file);
        let json: serde_json::Value = serde_json::from_str(&diag.to_json(&file)).unwrap();
        let mut expected = read_text(&text);
        let end = file.position(diag.span.end);
        expected["end_line"] = end.line.into();
        expected["end_col"] = end.col.into();
        assert_eq!(json, expected, "for\n{text}");
    }
}
