//! `afkd lint`'s rules: what a config should keep that loads and runs all the same. A text rule
//! runs over each file of the closure `validate` checked, a load rule takes the checker's
//! findings, which the load hands to `afkd lint` alone, and a config rule reads the loaded
//! config. `afkd lint` runs after a clean `validate`, and a new rule is one more [`Lint`] and
//! one more entry in [`LINT_RULES`]. A finding is a §18.1 warning, rendered as `validate`
//! renders one, whose message leads with the rule's name.
//!
//! This module holds the rules, their order and the text rules' checks, and [`lint_tree`]
//! lints a tree held in memory. A config rule's check reads what this crate does not hold, so
//! its caller runs it and places its findings with [`placed`].

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use crate::diag::{Diagnostic, Lint, SourceFile, Span};
use crate::fence::{self, Found, Plugins};
use crate::lexer::{self, Segment, Token, TokenKind};
use crate::package::Tests;
use crate::report::LintFinding;
use crate::resolve::Evaluation;

/// The longest line, in characters, the `line-length` rule passes.
pub const MAX_LINE_CHARS: usize = 100;

/// One rule: the [`Lint`] its findings name, what it checks, and where its findings come from.
#[derive(Debug, Clone, Copy)]
pub struct LintRule {
    /// The rule, whose kebab-case name leads every finding it makes.
    pub lint: Lint,
    /// What the rule checks, as one sentence on one line.
    pub description: &'static str,
    /// Where its findings come from.
    check: Check,
}

impl LintRule {
    /// The rule's kebab-case name.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        self.lint.name()
    }

    /// Where the rule's findings come from.
    #[must_use]
    pub const fn source(&self) -> Source {
        match self.check {
            Check::Text(_) => Source::Text,
            Check::Load => Source::Load,
            Check::Config => Source::Config,
        }
    }
}

/// Where a rule's findings come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// A check over one file's text, which [`text_findings`] runs.
    Text,
    /// The checker's findings of the rule, which the load carries already named.
    Load,
    /// A check over the loaded config, which the caller runs and places with [`placed`].
    Config,
}

/// Where a rule's findings come from, with a text rule's check.
#[derive(Debug, Clone, Copy)]
enum Check {
    /// A check over one file's text, whose findings the runner names.
    Text(fn(&SourceFile) -> Vec<Diagnostic>),
    /// The checker's findings of the rule, which the load carries already named.
    Load,
    /// A check over the loaded config, which the caller holds.
    Config,
}

/// A config rule's finding: the line of `file` it is about, the text on that line the caret
/// goes under, and its words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFinding {
    /// The file the finding is in.
    pub file: PathBuf,
    /// Its 1-based line in `file`.
    pub line: usize,
    /// The text on `line` the caret goes under; the line's first character when it is not
    /// there.
    pub needle: String,
    /// The finding's message, without the rule's name.
    pub message: String,
    /// What to do about it, when there is something to suggest.
    pub hint: Option<String>,
}

/// Every rule `afkd lint` runs, in [`Lint::ALL`]'s order, which is the order its findings
/// print within a file.
pub const LINT_RULES: &[LintRule] = &[
    LintRule {
        lint: Lint::LineLength,
        description: "No line is longer than 100 characters.",
        check: Check::Text(line_length),
    },
    LintRule {
        lint: Lint::FmtMarker,
        description: "Every `// fmt: off` and `// fmt: on` sits where `afkd fmt` reads it, and each \
                      `// fmt: on` ends a `// fmt: off`.",
        check: Check::Text(fmt_marker),
    },
    LintRule {
        lint: Lint::DigitGrouping,
        description: "A number of five or more digits before any `.` groups them with `_`, \
                      as in `20_000`.",
        check: Check::Text(digit_grouping),
    },
    load_rule(
        Lint::StructConstantBody,
        "A top-level constant of a struct is written as a settings body, not a struct literal.",
    ),
    load_rule(
        Lint::UnusedValue,
        "A call's value is used, or dropped on purpose with `_ =`.",
    ),
    load_rule(
        Lint::NeverRuns,
        "No statement follows one that ends every path.",
    ),
    load_rule(
        Lint::NeedlessReturn,
        "No proc ends its body, or a branch or arm that ends it, on a return that afkd fmt takes out.",
    ),
    load_rule(
        Lint::ShDuplicatesStd,
        "No `sh` or `exec` command does what a std call does.",
    ),
    load_rule(
        Lint::SplitDuplicatesLines,
        "No `str.split` cuts a text at a literal `\"\\n\"` or `\"\\r\\n\"`, which `str.lines` does.",
    ),
    load_rule(
        Lint::PushLoop,
        "No list is built by `list.push` in a `for` where one `list.map` or `list.filter` call gives it.",
    ),
    load_rule(
        Lint::RebuiltArm,
        "No `match` arm takes a member apart only to build the same value again, where a last `<name> => <name>` arm gives it back.",
    ),
    load_rule(
        Lint::ShInterpolation,
        "No `sh` command holds a `#{…}`, written in the call or given to a local the call runs.",
    ),
    load_rule(
        Lint::RedundantAs,
        "No `as` renames an import to the name it binds without it.",
    ),
    load_rule(
        Lint::TooManyPositionals,
        "A proc declares at most three positional parameters; the rest are named-only.",
    ),
    load_rule(
        Lint::TooManyLines,
        "A proc body is at most 100 lines, blank and comment lines not counted.",
    ),
    load_rule(
        Lint::ShadowedName,
        "No proc or slot reads a name that one of its own locals or parameters shadows.",
    ),
    load_rule(
        Lint::UnusedMut,
        "Every name declared `mut` is changed in its scope.",
    ),
    load_rule(
        Lint::UnusedVariable,
        "Every local, loop variable and arm binding is read in its scope.",
    ),
    load_rule(
        Lint::UnusedParameter,
        "Every parameter of a proc, a slot and `main` is read in its body.",
    ),
    load_rule(
        Lint::UnusedDeclaration,
        "Every constant, proc, struct, enum, type alias, jail and queue is named outside its own body.",
    ),
    load_rule(
        Lint::UnusedImport,
        "Every import is named in its file, or loads a package that declares a service.",
    ),
    load_rule(
        Lint::ProcReadsNoLocals,
        "A proc written inline after `:=` reads a local or parameter of the code around it.",
    ),
    load_rule(
        Lint::ProcDescription,
        "A described proc has an item for each parameter and a Returns paragraph when it returns a value, in order.",
    ),
    load_rule(
        Lint::ScratchDirBound,
        "No jail lists the run's scratch dir, which every jail binds.",
    ),
    load_rule(
        Lint::WorkDirUnbound,
        "A jailed service's `work_dir` is under a path its jail binds.",
    ),
    load_rule(
        Lint::PausedQueue,
        "No queue is declared at capacity 0, which pauses it.",
    ),
    load_rule(
        Lint::InstancesPool,
        "An `instances` pool of more than one copy is on a service that claims work, on a lane that admits more than one run.",
    ),
    load_rule(
        Lint::MonthlyDay,
        "No `monthly` day is one some months lack: a day past 28 or a fifth weekday.",
    ),
    load_rule(
        Lint::ShortWebhookSecret,
        "Every webhook `secret` is at least 32 characters long.",
    ),
    load_rule(
        Lint::PasswordNil,
        "No `daemon` block binds its TCP endpoint unauthenticated with `password nil`.",
    ),
    load_rule(
        Lint::UnknownSkill,
        "Every skill an agent names is provided by an installed plugin.",
    ),
    load_rule(
        Lint::UnreadFile,
        "Every plugin config file is read by an installed plugin with a config schema.",
    ),
    load_rule(
        Lint::SkippedService,
        "A file with a `main` proc declares no service, which running it by hand skips.",
    ),
    LintRule {
        lint: Lint::UnknownModel,
        description: "Every agent's `model` is one its worker knows, for a worker whose models afkd lists.",
        check: Check::Config,
    },
];

/// A rule whose findings the load carries.
const fn load_rule(lint: Lint, description: &'static str) -> LintRule {
    LintRule {
        lint,
        description,
        check: Check::Load,
    }
}

/// Every text rule's findings in `file`, rule by rule in [`LINT_RULES`]' order, each rule's
/// in the order it finds them. Each names its rule in [`Diagnostic::lint`].
#[must_use]
pub fn text_findings(file: &SourceFile) -> Vec<Diagnostic> {
    LINT_RULES
        .iter()
        .filter_map(|rule| match rule.check {
            Check::Text(check) => Some(check(file)),
            Check::Load | Check::Config => None,
        })
        .flatten()
        .collect()
}

/// `finding` of the config rule `lint` as `afkd lint` prints it: rendered against `file`, the
/// text of the file it is in, with the caret under its needle on its line, else under the
/// line's first non-blank character.
#[must_use]
pub fn placed(file: &SourceFile, lint: Lint, finding: ConfigFinding) -> LintFinding {
    let mut diagnostic = Diagnostic::warning(lint, needle_span(file, &finding), finding.message);
    if let Some(hint) = finding.hint {
        diagnostic = diagnostic.hint(hint);
    }
    let named = diagnostic.named();
    LintFinding {
        lint,
        file: finding.file,
        rendered: named.render(file),
        json: named.to_json(file),
    }
}

/// Where `lint`'s findings print among a file's: its rule's place in [`LINT_RULES`].
#[must_use]
pub fn rule_rank(lint: Lint) -> usize {
    LINT_RULES
        .iter()
        .position(|rule| rule.lint == lint)
        .unwrap_or(LINT_RULES.len())
}

/// The verdict line: `✓ <root>: no findings — 1 rule over 3 files`, or `✗` with the count.
#[must_use]
pub fn lint_verdict(root: &str, findings: usize, files: usize) -> String {
    let rules = LINT_RULES.len();
    let (glyph, found) = if findings == 0 {
        ('✓', "no findings".to_owned())
    } else {
        ('✗', format!("{findings} finding{}", plural(findings)))
    };
    format!(
        "{glyph} {root}: {found} — {rules} rule{} over {files} file{}",
        plural(rules),
        plural(files)
    )
}

/// Every finding of the text and load rules in the tree `files`, loaded as
/// [`fence::build_tree`] loads it with `plugins` installed and `env` the environment: the text
/// rules over each file the load loaded, the load's own findings, and the `skipped-service`
/// findings of a load of the entry file by hand, the one load that raises them. They come
/// back file by file in the load's order, a file outside it last, then in rule order, then by
/// where each starts. Each diagnostic names its rule in [`Diagnostic::lint`], its message
/// without the rule's name; [`Diagnostic::named`] gives it as `afkd lint` prints it.
///
/// No config rule runs, since each reads what this crate does not hold, and the tree's errors
/// are not among the findings: `afkd lint` lints a tree that loads.
#[must_use]
pub fn lint_tree(
    files: &[(String, String)],
    plugins: &Plugins,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<Found> {
    let files: BTreeMap<String, String> = files.iter().cloned().collect();
    // No rule reads a value the zone gives, so the load reads none, as the docs' check.
    // The test files and test blocks are loaded and linted, and no test runs (§3.8).
    let (program, diagnostics, _, unused) = fence::run(
        &files,
        plugins,
        env,
        None,
        false,
        Evaluation::Load,
        Tests::Check,
    );
    // Run by hand, a file with `main` skips its services. The rest of that load is the
    // script's, which `validate` does not ask about, and reads no test.
    let (script, by_hand, _, _) = fence::run(
        &files,
        plugins,
        env,
        None,
        true,
        Evaluation::Load,
        Tests::Skip,
    );
    let mut shared: BTreeMap<String, Arc<SourceFile>> = BTreeMap::new();
    let mut source = |file: &SourceFile| {
        Arc::clone(
            shared
                .entry(file.path().to_owned())
                .or_insert_with(|| Arc::new(file.clone())),
        )
    };
    let mut found = Vec::new();
    for loaded in program.loaded_files() {
        let file = source(program.source(loaded.id));
        for diagnostic in text_findings(&file) {
            found.push(Found {
                file: Arc::clone(&file),
                diagnostic,
            });
        }
    }
    let load = diagnostics
        .iter()
        .filter(|d| d.diagnostic.lint.is_some())
        .chain(&unused)
        .map(|d| (program.source(d.file), d));
    let skipped = by_hand
        .iter()
        .filter(|d| d.diagnostic.lint == Some(Lint::SkippedService))
        .map(|d| (script.source(d.file), d));
    for (file, d) in load.chain(skipped) {
        found.push(Found {
            file: source(file),
            diagnostic: d.diagnostic.clone(),
        });
    }
    // A file the load read but did not load, such as a plugin config file, sorts after the
    // loaded ones, in the order it was read.
    let loaded: Vec<&str> = program
        .loaded_files()
        .map(|file| program.source(file.id).path())
        .collect();
    let read: Vec<&str> = program.sources.iter().map(SourceFile::path).collect();
    let rank = |f: &Found| {
        let path = f.file.path();
        let file = loaded.iter().position(|p| *p == path);
        (
            file.unwrap_or(loaded.len()),
            f.diagnostic.lint.map_or(LINT_RULES.len(), rule_rank),
            read.iter().position(|p| *p == path),
            f.diagnostic.span.start,
        )
    };
    found.sort_by_key(rank);
    found
}

/// The plural `s` for a count.
fn plural(count: usize) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

/// The `line-length` rule: one finding per line longer than [`MAX_LINE_CHARS`] characters,
/// at the first character past the limit. A line ends at `\n`, and a `\r` before it is the
/// line ending too, so neither counts.
fn line_length(file: &SourceFile) -> Vec<Diagnostic> {
    let mut findings = Vec::new();
    let mut start = 0;
    for raw in file.text().split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some((over, _)) = line.char_indices().nth(MAX_LINE_CHARS) {
            let chars = MAX_LINE_CHARS + line[over..].chars().count();
            let at = start + over;
            findings.push(Diagnostic::warning(
                Lint::LineLength,
                Span::new(at, at),
                format!("line is {chars} characters long, over the limit of {MAX_LINE_CHARS}"),
            ));
        }
        start += raw.len() + 1;
    }
    findings
}

/// The `fmt-marker` rule: one finding per `// fmt: off` or `// fmt: on` that `afkd fmt` reads
/// as a plain comment, at the marker.
fn fmt_marker(file: &SourceFile) -> Vec<Diagnostic> {
    crate::printer::fmt_markers(file.text())
}

/// The `digit-grouping` rule: one finding per integer or float written with no `_` whose whole
/// part, the digits before any `.`, is five or more long, over the literal. It reads the
/// literal as written, which the checker no longer holds, so it lexes the file and walks every
/// token, those inside a `#{…}` too.
fn digit_grouping(file: &SourceFile) -> Vec<Diagnostic> {
    let text = file.text();
    let mut findings = Vec::new();
    group_digits(&lexer::lex(text).tokens, text, &mut findings);
    findings
}

/// The `digit-grouping` findings among `tokens`, in source order, in `text`.
fn group_digits(tokens: &[Token], text: &str, findings: &mut Vec<Diagnostic>) {
    for token in tokens {
        match &token.kind {
            TokenKind::Int(_) | TokenKind::Float(_) => {
                let literal = &text[token.span.start..token.span.end];
                let whole = literal.split('.').next().unwrap_or(literal);
                if !literal.contains('_') && whole.len() >= 5 {
                    findings.push(
                        Diagnostic::warning(
                            Lint::DigitGrouping,
                            token.span,
                            format!("{literal} has no _ between its thousands"),
                        )
                        .hint(format!("write {}", grouped(literal))),
                    );
                }
            }
            TokenKind::Str(segments) | TokenKind::Fenced(segments) | TokenKind::Shell(segments) => {
                for segment in segments {
                    if let Segment::Interp(interp) = segment {
                        group_digits(&interp.tokens, text, findings);
                    }
                }
            }
            _ => {}
        }
    }
}

/// `literal`, an integer or a float with no `_`, with its whole part grouped in threes from
/// the right and its fraction as written: `1500000` is `1_500_000`, `12345.5` is `12_345.5`.
fn grouped(literal: &str) -> String {
    let (whole, fraction) = literal
        .split_once('.')
        .map_or((literal, ""), |(whole, _)| (whole, &literal[whole.len()..]));
    let mut out = String::with_capacity(literal.len() + whole.len() / 3);
    for (at, digit) in whole.chars().enumerate() {
        if at > 0 && (whole.len() - at) % 3 == 0 {
            out.push('_');
        }
        out.push(digit);
    }
    out.push_str(fraction);
    out
}

/// Where `finding`'s caret goes in `file`: under its needle on its line, else under the
/// line's first non-blank character.
fn needle_span(file: &SourceFile, finding: &ConfigFinding) -> Span {
    let text = file.text();
    let start: usize = text
        .split_inclusive('\n')
        .take(finding.line.saturating_sub(1))
        .map(str::len)
        .sum();
    let line = text[start..].split('\n').next().unwrap_or_default();
    if let Some(at) = line.find(&finding.needle) {
        Span::new(start + at, start + at + finding.needle.len())
    } else {
        let lead = start + line.len() - line.trim_start().len();
        Span::new(lead, lead)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The 1-based `(line, col)` of each `line-length` finding in `text`.
    fn positions(text: &str) -> Vec<(usize, usize)> {
        let file = SourceFile::new("daemon.afk", text);
        line_length(&file)
            .iter()
            .map(|d| {
                let at = file.position(d.span.start);
                (at.line, at.col)
            })
            .collect()
    }

    #[test]
    fn line_length_counts_characters_not_bytes() {
        let ascii = |n: usize| "x".repeat(n);
        assert_eq!(positions(&ascii(100)), vec![], "100 ASCII characters pass");
        assert_eq!(
            positions(&ascii(101)),
            vec![(1, 101)],
            "101 ASCII characters"
        );
        // Two bytes each: a byte count would flag 100 of them.
        assert_eq!(positions(&"å".repeat(100)), vec![], "100 å pass");
        assert_eq!(positions(&"å".repeat(101)), vec![(1, 101)], "101 å");
        // The line ending is not counted, a CRLF one included.
        assert_eq!(positions(&format!("{}\r\n", ascii(100))), vec![], "CRLF");
        assert_eq!(positions(&format!("{}\n", ascii(100))), vec![], "LF");
        // A last line with no newline is a line.
        assert_eq!(
            positions(&format!("short\n{}", ascii(101))),
            vec![(2, 101)],
            "an unterminated last line"
        );
        // A tab is one character.
        assert_eq!(positions(&format!("\t{}", ascii(99))), vec![], "a tab");
        assert_eq!(
            positions(&format!("\t{}", ascii(100))),
            vec![(1, 101)],
            "a tab"
        );

        // A wide glyph is one character, and the caret sits under the 101st as a terminal
        // shows it: two columns for each of the 100 before it.
        let wide = "日".repeat(101);
        let file = SourceFile::new("daemon.afk", wide.as_str());
        let found = line_length(&file);
        assert_eq!(found.len(), 1, "one finding: {found:?}");
        assert_eq!(file.position(found[0].span.start).col, 101, "at col 101");
        let rendered = found[0].render(&file);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(
            lines,
            vec![
                "daemon.afk:1:101: warning: line is 101 characters long, over the limit of 100",
                wide.as_str(),
                &format!("{}^", " ".repeat(200)),
            ],
            "{rendered}"
        );
    }

    #[test]
    fn every_kind_of_line_counts() {
        // One over-long line in a comment, a string, a prose block and code, each among
        // short lines that pass.
        let long = "w".repeat(90);
        let sum = vec!["1"; 50].join(" + ");
        let text = [
            "import \"afkd\"; import \"svc:manual\"",
            "",
            &format!("// A comment that runs past the margin {long}"),
            "notes :: service(manual) {",
            "  on_run proc(run: afkd.Run) {",
            &format!("    $ echo \"a string that runs past the margin {long}\""),
            "    brief := `",
            &format!("      prose that runs past the margin, inside a block {long}"),
            "    `",
            &format!("    total := {sum}"),
            "  }",
            "}",
            "",
        ]
        .join("\n");
        let lines: Vec<usize> = positions(&text).into_iter().map(|(line, _)| line).collect();
        assert_eq!(lines, vec![3, 6, 8, 10], "{text}");
    }

    #[test]
    fn a_config_finding_off_its_needle_sits_under_the_lines_first_character() {
        let file = SourceFile::new("daemon.afk", "a\n\t  model=MODEL\r\n");
        let at = |needle: &str| {
            let span = needle_span(
                &file,
                &ConfigFinding {
                    file: PathBuf::from("daemon.afk"),
                    line: 2,
                    needle: needle.to_owned(),
                    message: String::new(),
                    hint: None,
                },
            );
            (file.position(span.start).col, span.end - span.start)
        };
        assert_eq!(at("MODEL"), (10, 5), "on the needle");
        assert_eq!(
            at("\"MODEL\""),
            (4, 0),
            "under the first non-blank character"
        );
    }

    #[test]
    fn rules_are_named_and_described() {
        let lints: Vec<Lint> = LINT_RULES.iter().map(|rule| rule.lint).collect();
        assert_eq!(lints, Lint::ALL, "one rule per lint, in its order");
        for rule in LINT_RULES {
            assert_eq!(rule.name(), rule.lint.name());
            assert!(
                !rule.description.contains('\n') && rule.description.ends_with('.'),
                "{}'s description is one sentence on one line",
                rule.name()
            );
        }
        let line_length = LINT_RULES.iter().find(|rule| rule.name() == "line-length");
        assert!(
            line_length.is_some_and(|rule| rule.description.contains(&MAX_LINE_CHARS.to_string())),
            "line-length's description names the limit"
        );
    }

    #[test]
    fn lint_verdict_counts_findings_rules_and_files() {
        assert_eq!(
            lint_verdict("/h/daemon.afk", 0, 1),
            "✓ /h/daemon.afk: no findings — 34 rules over 1 file"
        );
        assert_eq!(
            lint_verdict("/h/daemon.afk", 1, 3),
            "✗ /h/daemon.afk: 1 finding — 34 rules over 3 files"
        );
        assert_eq!(
            lint_verdict("daemon.afk", 2, 2),
            "✗ daemon.afk: 2 findings — 34 rules over 2 files"
        );
    }

    /// Each `digit-grouping` finding in `text` as `(literal, hint)`.
    fn grouping(text: &str) -> Vec<(String, String)> {
        let file = SourceFile::new("daemon.afk", text);
        digit_grouping(&file)
            .iter()
            .map(|d| {
                let hint = d.labels.first().map(|label| label.message.clone());
                (
                    text[d.span.start..d.span.end].to_owned(),
                    hint.unwrap_or_default(),
                )
            })
            .collect()
    }

    #[test]
    fn a_long_number_with_no_underscore_is_asked_to_group() {
        for (text, literal, hint) in [
            ("X :: 20000", "20000", "write 20_000"),
            ("X :: 1500000", "1500000", "write 1_500_000"),
            ("X :: 12345.5", "12345.5", "write 12_345.5"),
            ("X :: -20000", "20000", "write 20_000"),
            ("X :: 123456", "123456", "write 123_456"),
            (
                "X :: 1234567.123456",
                "1234567.123456",
                "write 1_234_567.123456",
            ),
            ("X :: \"a #{20000} b\"", "20000", "write 20_000"),
        ] {
            assert_eq!(
                grouping(text),
                vec![(literal.to_owned(), hint.to_owned())],
                "{text}"
            );
        }
        let file = SourceFile::new("daemon.afk", "X :: 20000");
        assert_eq!(
            digit_grouping(&file)[0].clone().named().message,
            "digit-grouping: 20000 has no _ between its thousands"
        );
    }

    #[test]
    fn a_number_inside_a_shell_line_is_found_in_order() {
        let text = "X :: 10000\n    $(sleep 30000) echo #{50000}\n";
        let literals: Vec<String> = grouping(text).into_iter().map(|(l, _)| l).collect();
        assert_eq!(literals, ["10000", "50000"], "{text}");
    }

    #[test]
    fn a_short_or_grouped_number_or_other_text_is_passed() {
        for text in [
            "X :: 2026",
            "X :: 1000",
            "X :: 9999",
            "X :: 20_000",
            "X :: 20_00",
            "X :: 1_0000",
            "X :: 1_250.50",
            "X :: 12345.5_5",
            "X :: 0.123456",
            "X :: 86400000ms",
            "X :: 20000_",
            "// 20000 in a comment\nX :: 1",
            "/* 20000 */ X :: 1",
            "X :: \"plain 20000 text\"",
            "    $ echo 20000 and 12345.5\n",
        ] {
            assert_eq!(grouping(text), vec![], "{text}");
        }
    }

    #[test]
    fn digit_grouping_puts_the_caret_under_the_literal_after_wide_glyphs() {
        let text = "X :: \"上限 #{20000}\"";
        let file = SourceFile::new("daemon.afk", text);
        let found = digit_grouping(&file);
        assert_eq!(found.len(), 1, "{found:?}");
        let rendered = found[0].clone().named().render(&file);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(
            lines,
            vec![
                "daemon.afk:1:12: warning: digit-grouping: 20000 has no _ between its thousands",
                text,
                // Two columns for each of the 2 wide glyphs, one for each other character.
                &format!("{}^^^^^", " ".repeat(13)),
                "  hint: write 20_000",
            ],
            "{rendered}"
        );
    }

    #[test]
    fn grouped_counts_threes_from_the_right() {
        for (literal, want) in [
            ("12345", "12_345"),
            ("123456", "123_456"),
            ("1234567", "1_234_567"),
            ("12345.5", "12_345.5"),
            ("12345.678901", "12_345.678901"),
        ] {
            assert_eq!(grouped(literal), want);
        }
    }
}
