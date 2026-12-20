//! The language's conformance suite: one folder of small `.afk` cases, each checked by
//! the whole `afk validate` pipeline ([`fence::check`] over an in-memory tree), and
//! this runner of the cases that check, beside the system crate's of the cases that run.
//!
//! A case lives in `tests/conformance/<topic>/`. It is one `.afk` file, the tree's
//! `daemon.afk`, or a directory holding a package tree whose entry is `daemon.afk`.
//! Every case sits in a topic folder: `lexical/`, `syntax/`, `shell/`, `names/`,
//! `packages/`, `constants/`, `types/`, `structs/` (a struct, its constants and settings
//! bodies, §5.3), `calls/`, `procs/`, `agents/` (a session, §7.5), `scopes/`, `slots/`,
//! `services/`, `daemon/`, `config_files/` (a plugin's config file, §13.9),
//! `diagnostics/` (one mistake, one error, and other languages' habits, §16), `run/`
//! (the cases that run), and `adversarial/` (hostile inputs, which
//! `crates/cli/tests/adversarial.rs` runs as child processes under a time and memory
//! bound; its `fuzz/` folder holds the inputs `tests/fuzz.rs` found).
//!
//! Every case sees the same installed plugins: the docs' stand-ins and
//! [`TEST_PLUGINS`], and the zone names of [`TEST_ZONES`]. A directory case may install
//! its own beside them, each as `plugins/@scope/name/afkd-plugin.toml`, where afkd reads
//! a manifest: that plugin is installed for this case alone, in place of a shared one of
//! the same name, with the shape its `shape = "…"` line names. The manifest is not part
//! of the tree checked. Its environment holds only `HOME`, [`fence::DOC_HOME`], and what
//! its `// env:` lines set.
//!
//! The entry's first line says what the case expects:
//!
//! - `// case: check` validates with no diagnostic, warnings included;
//! - `// case: fail` gives exactly the diagnostics its markers name;
//! - `// case: run` validates with no error and exactly the warnings its markers name,
//!   then runs, and its output matches its golden.
//!
//! A run case runs the `on_run` of its one `service(manual)` once, with the real
//! evaluator, the real `/bin/sh` and the real disk in an empty temporary directory, and no
//! daemon; it declares no agent, since none can answer. No plugin runs either: the runner
//! answers an action that returns a handle with the handle its `id`, `key` and field
//! arguments spell, as `@test/items`'s do, and an action that returns a value and takes a
//! `value` with that argument, and faults any other call. Each field and value crosses as
//! the JSON a plugin sends, typed back by the plugin host's rule (`afkd_lang::schema::wire`),
//! at every depth of a struct and a list, so `nil` is `null` and a field sent `null` for a
//! type that is not optional ends the call with an error, as a malformed reply does. Its
//! golden `<name>.out` sits
//! beside the case file or directory `<name>`: the stdout of its commands in the order
//! they wrote it (`$` lines, `$` values and `sh` calls, captured or not; stderr is
//! dropped), then `fail: <reason>` on a line of its own when the run failed, the reason as
//! the run's fault reads, `daemon.afk:<line>: …`. This is Go's `test/` `// run` and its
//! `.out`, and Rust's UI tests' `run-pass` with a `.run.stdout`. `AFKD_BLESS=1` rewrites
//! the goldens instead of comparing them. Those cases run in
//! `crates/system/tests/conformance_run.rs`, where the evaluator and the real shell are
//! reachable (the engine depends on this crate); this file's runner checks the others,
//! and both read cases through `tests/conformance_cases.rs`. A case prints nothing of the
//! host: no path, no shell's own error text.
//!
//! An optional second line, `// spec: 4.10, 1.3`, names the sections of
//! `docs/language/reference.md` the case covers; each must be a heading there. Any number of
//! `// env: NAME=value` lines follow, one after another, each setting a variable for the
//! case, its value the rest of the line, verbatim and possibly empty; one that sets
//! `HOME` replaces the default. A run case has none, as its run reads the real
//! environment. These are compiletest's `//@ rustc-env:` and
//! `//@ aux-build:`.
//!
//! A `fail` case whose own plugin's manifest is refused, which no marker can claim since
//! the tree is never checked, carries `// refused: <text>` after any env line: its own
//! plugins must be refused at install, with `<text>` a substring of the refusal, and the
//! case is not checked further. One whose plugins install, or are refused with other text,
//! is reported. This is how a manifest rule that refuses at load is held to its message and
//! its hint, the clause after its `;`.
//!
//! A case that follows the spec where the code does not yet carries
//! `// skip: <issue id>: <reason>` after its spec line, before any env line, naming the
//! issue that tracks the mismatch, as `ABC-1234`. It is still checked, or run, and
//! its misses are dropped; once it misses nothing it is reported, `a skipped case passes:
//! drop its skip line`, so the skip and the issue close together. A skipped run case's
//! golden is the spec's and is never blessed. This is Go's `test/` `// skip` and
//! compiletest's `//@ ignore-*`, with the tracking issue required.
//!
//! A run case may carry `// zone: <POSIX TZ rule>` after the skip line, before any env line:
//! the daemon's zone for its load and its run, `IST-5:30` for five and a half hours east of
//! UTC. Without one a run case reads the zone of the machine it runs on. The `time`
//! calculators a constant or a proc calls at load read it as a run's do (§14.8), so a case
//! that prints their results has the same output on every machine. Only a run case takes
//! one: a check or fail case reads no zone, as the docs' check has none.
//!
//! A run case may carry `// stop: <line>` after the zone line, before any env line: the run's
//! stop is wound down, as `afk stop` drains a run in flight, once a command writes that line
//! to stdout, and `afkd.is_stopping()` reads true from then on (§17.6). The line is written
//! whole, without its newline. Only a run case takes one: a check or fail case runs nothing.
//!
//! The spec gate holds every numbered section of `docs/language/reference.md` with text
//! of its own to two sides: a `check` or `run` case, and a `fail` case, each naming it on
//! its spec line; a skipped case counts. [`EXEMPT`] excuses one side or both of a section
//! no case can hold, each with why, and an entry that excuses nothing is reported too.
//!
//! The gate also numbers the record's §22, `docs/lang-design.md`, the decision ledger, once
//! each: its subsections run `22.1`, `22.2`, … in written order, and its table rows number
//! the decisions from 1 to the highest, each on exactly one row, in any order. Two issues
//! that land in parallel and both take the next free number then go red, not silently
//! green.
//!
//! A marker claims one diagnostic on its line, as Rust's UI tests and Go's `test/` do:
//!
//! ```text
//! X :: [ 1 2 ] // error: missing `,` between list items // hint: separate list items
//! ```
//!
//! `error:` or `warning:` opens a marker, its text a substring of the message; `hint:`
//! and `note:` after it each claim a substring of one of that diagnostic's labels of the
//! kind, its location included. Two diagnostics on one line are two markers in one
//! comment: `// error: a // error: b`. Where a trailing comment cannot go (a `$` line,
//! whose rest is the shell's; inside a backtick string; an unterminated string) the
//! marker is `// error-next:` (or `// warning-next:`) on a line of its own above, and
//! claims a diagnostic on the next line that is not itself such a line, one past the
//! last line included. A diagnostic at the entry's line 1, which no line above can
//! reach, is claimed by a marker after the kind: `// case: fail // error: …`. Markers
//! are found in the raw text, so they work where lexing does not. The line is compared,
//! never the column; `catalogue.txt` pins each kind's full rendering once. A `warning:`
//! marker claims one of the checker's lint findings, which `afk lint` reports under its
//! rule's name and `afk validate` does not print; the marker matches the message without
//! the name.
//!
//! Markers claim diagnostics greedily in source order, so where two markers on a line
//! could claim the same diagnostic the more specific goes first. Every diagnostic must
//! be claimed and every marker hit; the runner reports every miss of every case at once,
//! each at its path and line.
//!
//! The porting rule: a test whose substance is "this source is valid" or "this source
//! gives this error" is a case here, not Rust. A test of an API rather than the language
//! (a token stream, the syntax tree, spans, how a diagnostic renders) stays Rust.

use std::collections::BTreeMap;
use std::path::Path;

use afkd_lang::fence::{build_tree, check_types, Found, Plugins, StandIn, DOC_HOME, ENTRY_FILE};
use afkd_lang::{PluginShape, Severity};

use crate::conformance_cases::{
    case, cases, check_case, header, installed, markers, own_plugin, shared, skipped,
    spec_sections, verdict, Case, Kind, Section, RECORD, REFERENCE, ROOT, SHOWN_ROOT,
};

/// The side of the gate an [`EXEMPT`] entry excuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Need {
    /// A `check` or `run` case.
    Pass,
    /// A `fail` case.
    Fail,
    /// Either.
    Both,
}

impl Need {
    fn excuses(self, side: Self) -> bool {
        self == Self::Both || self == side
    }
}

/// The gated sections a case cannot hold to one side, each with why.
const EXEMPT: &[(&str, Need, &str)] = &[
    (
        "16.1",
        Need::Both,
        "which commands run the checks, and what a reload does, are the CLI's and the daemon's",
    ),
    (
        "16.2",
        Need::Pass,
        "a diagnostic's shape: a check case has none, and tests/diag.rs renders it",
    ),
    (
        "16.3",
        Need::Both,
        "an index of areas, whose errors are stated and held in the sections its table names",
    ),
    (
        "16.5",
        Need::Both,
        "the catalogue is a file the catalogue test keeps in step, not a rule a config keeps \
         or breaks",
    ),
    (
        "17.3",
        Need::Fail,
        "where a relative path resolves is a run-time fact; no load rule names it",
    ),
    (
        "17.4",
        Need::Fail,
        "the layers a child sees are run time; env.get's load rules are 14.5's",
    ),
    (
        "17.6",
        Need::Fail,
        "stops, drains and timeouts happen at run time in the daemon, whose e2e tests own them",
    ),
    (
        "17.7",
        Need::Both,
        "the run tree is not stdout, which is all a run case compares; afk trace and the \
         engine's tests own it",
    ),
    (
        "18.3",
        Need::Both,
        "a script's run, its scratch dir, output, exit codes and interrupts, is `afkd FILE`'s, \
         while a run case runs a service",
    ),
    (
        "19.3",
        Need::Fail,
        "a test's errors are raised only by a load that reads tests, `afk test`'s and \
         `afk lint`'s, which a case's is not; tests/test_blocks.rs holds them",
    ),
    (
        "19.4",
        Need::Fail,
        "what `afk test` runs, prints and exits is the CLI's, which crates/cli/tests/e2e_test.rs \
         holds, while a case loads as every other command does, with no test",
    ),
    (
        "19.5",
        Need::Both,
        "a snapshot and an example test are read, run and written only by loads that read tests, \
         `afk test`'s, which a case's is not; tests/inspect.rs and the CLI's e2e_test.rs hold them",
    ),
    (
        "14.28",
        Need::Pass,
        "`test.fake_sh`, `test.fake_http` and `test.fake_fs` are called only in a test block, and a test is read and run only by loads \
         that read tests, `afk test`'s, which a case's is not; tests/fakes.rs and the CLI's \
         e2e_test_fakes.rs hold it",
    ),
    (
        "19.6",
        Need::Pass,
        "a fake answers a command or a URL only as a test runs, which a case's load does not; \
         tests/fakes.rs and the CLI's e2e_test_fakes.rs hold matching, answers and `$` lines",
    ),
];

/// Whether the gate holds `section` to cases: a numbered heading of the reference with text
/// of its own. The reference's `Notation` and `Contents` carry no number, so the reader
/// never yields them.
fn is_gated(section: &Section) -> bool {
    section.has_body
}

/// Every way the cases, as `(kind, the sections their spec line names)`, fall short of
/// the gated `sections`, given what `exempt` excuses: a side of a section no case names
/// and no entry excuses, an entry for no gated section, and an entry that excuses a side
/// a case covers.
fn gaps(
    sections: &[Section],
    cases: &[(Kind, &[String])],
    exempt: &[(&str, Need, &str)],
) -> Vec<String> {
    let covers = |number: &str, side: Need| {
        cases.iter().any(|(kind, spec)| {
            let on_side = match side {
                Need::Pass => matches!(kind, Kind::Check | Kind::Run),
                _ => *kind == Kind::Fail,
            };
            on_side && spec.iter().any(|named| named == number)
        })
    };
    let excused = |number: &str, side: Need| {
        exempt
            .iter()
            .any(|&(exempt, need, _)| exempt == number && need.excuses(side))
    };
    let mut gaps = Vec::new();
    for section in sections.iter().filter(|section| is_gated(section)) {
        for (side, case) in [(Need::Pass, "check or run case"), (Need::Fail, "fail case")] {
            if !covers(&section.number, side) && !excused(&section.number, side) {
                gaps.push(format!(
                    "docs/language/reference.md §{} {}: no {case} names it in its `// spec:` line",
                    section.number, section.title
                ));
            }
        }
    }
    for &(number, need, _) in exempt {
        if !sections
            .iter()
            .any(|section| section.number == number && is_gated(section))
        {
            gaps.push(format!(
                "EXEMPT names §{number}, which is not a gated section"
            ));
            continue;
        }
        for (side, case) in [(Need::Pass, "check or run case"), (Need::Fail, "fail case")] {
            if need.excuses(side) && covers(number, side) {
                gaps.push(format!(
                    "§{number} is exempt from a {case} but has one: take that side out of EXEMPT"
                ));
            }
        }
    }
    gaps
}

/// Every case under [`ROOT`] that reads, as `(kind, spec)`; one that does not is the
/// other entry points' to report.
fn spec_lines() -> Vec<(Kind, Vec<String>)> {
    cases(Path::new(ROOT))
        .into_iter()
        .flatten()
        .map(|case| (case.kind, case.spec))
        .collect()
}

/// The [`gaps`] of `cases` against the real reference and [`EXEMPT`].
fn real_gaps(cases: &[(Kind, Vec<String>)]) -> Vec<String> {
    let cases: Vec<(Kind, &[String])> = cases
        .iter()
        .map(|(kind, spec)| (*kind, spec.as_slice()))
        .collect();
    gaps(&spec_sections(REFERENCE), &cases, EXEMPT)
}

/// Every way §22 of the spec `text` numbers its entries other than once each: a `22.N`
/// subsection that is not one more than the one above it, and a decision number that two
/// rows share or no row has, from 1 to the highest. A decision row is a line of §22 that
/// opens `| <number> |`; the rows sit by topic, so only their numbers are held, not their
/// order.
fn ledger_faults(text: &str) -> Vec<String> {
    let mut faults = Vec::new();
    let mut above = 0;
    for section in spec_sections(text) {
        let Some(n) = section
            .number
            .strip_prefix("22.")
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if n != above + 1 {
            let want = if above == 0 {
                "§22's first subsection is §22.1".to_owned()
            } else {
                format!("the subsection after §22.{above} is §22.{}", above + 1)
            };
            faults.push(format!(
                "docs/lang-design.md §22.{n} {}: {want}",
                section.title
            ));
        }
        above = n;
    }
    let mut rows: BTreeMap<u32, usize> = BTreeMap::new();
    for line in text
        .lines()
        .skip_while(|line| !line.starts_with("## 22."))
        .skip(1)
        .take_while(|line| !line.starts_with("## "))
    {
        let number = line
            .strip_prefix("| ")
            .and_then(|rest| rest.split_once(" |"))
            .and_then(|(number, _)| number.parse::<u32>().ok());
        if let Some(number) = number {
            *rows.entry(number).or_default() += 1;
        }
    }
    let highest = rows.last_key_value().map_or(0, |(&number, _)| number);
    for n in 1..=highest {
        match rows.get(&n).copied().unwrap_or(0) {
            0 => faults.push(format!(
                "docs/lang-design.md §22: no row numbers decision {n}, below the highest, {highest}"
            )),
            1 => {}
            count => faults.push(format!(
                "docs/lang-design.md §22: {count} rows number decision {n}"
            )),
        }
    }
    faults
}

/// Checks every case of `kind`, which does not run, and reports every case that could not be read,
/// panicking with every failure at once.
fn run(kind: Kind) {
    let shared = shared();
    let plugins = installed(&shared, &[]).unwrap_or_else(|err| panic!("{err}"));
    let mut failures = Vec::new();
    let mut ran = 0;
    for case in cases(Path::new(ROOT)) {
        match case {
            Ok(case) if case.kind == kind => {
                ran += 1;
                let found = if case.plugins.is_empty() && case.refused.is_none() {
                    check_case(&case, &plugins)
                } else {
                    match plugins_of(&case, &shared, &mut failures) {
                        Some(own) => check_case(&case, &own),
                        None => continue,
                    }
                };
                failures.extend(skipped(&case, verdict(&case, &found)));
            }
            Ok(_) => {}
            Err(problem) => failures.push(problem),
        }
    }
    assert!(ran > 0, "no {kind:?} case under {SHOWN_ROOT}");
    assert!(
        failures.is_empty(),
        "{} failure(s) in {ran} {kind:?} case(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The plugins `case` is checked under: `shared` with its own installed. `None` when its own
/// are refused, or when its `// refused:` line expects a refusal: either way it is not
/// checked, and each way it misses is pushed onto `failures`.
fn plugins_of(case: &Case, shared: &[StandIn], failures: &mut Vec<String>) -> Option<Plugins> {
    let shown = &case.shown;
    match (installed(shared, &case.plugins), &case.refused) {
        (Ok(own), None) => return Some(own),
        (Err(problem), None) => failures.push(format!("{shown}: {problem}")),
        (Err(problem), Some(text)) if problem.contains(text.as_str()) => {}
        (Err(problem), Some(text)) => failures.push(format!(
            "{shown}: its own plugin is refused otherwise: {problem}; the case expects: {text}"
        )),
        (Ok(_), Some(text)) => {
            failures.push(format!("{shown}: its own plugin is not refused: {text}"));
        }
    }
    None
}

#[test]
fn check_cases() {
    run(Kind::Check);
}

#[test]
fn fail_cases() {
    run(Kind::Fail);
}

/// A case's errors, each as its file, where it starts and its message.
fn errors(found: &[Found]) -> Vec<(String, usize, String)> {
    found
        .iter()
        .filter(|f| f.diagnostic.severity == Severity::Error)
        .map(|f| {
            let at = f.diagnostic.span.start;
            (f.file.path().to_owned(), at, f.diagnostic.message.clone())
        })
        .collect()
}

/// A check that only types reports no error the check that evaluates does not: each error
/// [`check_types`] finds in a case that does not run is among [`check_case`]'s for it, in the
/// same file, at the same place, with the same message. So a check case types clean.
#[test]
fn checking_only_types_reports_no_error_a_load_would_not() {
    let shared = shared();
    let plugins = installed(&shared, &[]).unwrap_or_else(|err| panic!("{err}"));
    let mut failures = Vec::new();
    let mut ran = 0;
    for case in cases(Path::new(ROOT)).into_iter().flatten() {
        if case.kind == Kind::Run {
            continue;
        }
        let own;
        let plugins = if case.plugins.is_empty() && case.refused.is_none() {
            &plugins
        } else {
            // A case whose own plugins are refused is never checked, as [`run`] reports.
            match plugins_of(&case, &shared, &mut Vec::new()) {
                Some(installed) => {
                    own = installed;
                    &own
                }
                None => continue,
            }
        };
        ran += 1;
        let typed = errors(&check_types(&case.files, plugins));
        if case.kind == Kind::Check && case.skip.is_none() {
            failures.extend(typed.iter().map(|(path, at, message)| {
                format!(
                    "{}: a check case types with an error: {path}@{at}: {message}",
                    case.shown
                )
            }));
            continue;
        }
        let evaluated = errors(&check_case(&case, plugins));
        failures.extend(typed.iter().filter(|error| !evaluated.contains(error)).map(
            |(path, at, message)| {
                format!(
                    "{}: only the check that types reports {path}@{at}: {message}",
                    case.shown
                )
            },
        ));
    }
    assert!(ran > 0, "no case under {SHOWN_ROOT}");
    assert!(
        failures.is_empty(),
        "{} failure(s) in {ran} case(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The failures of the in-memory case `text`, shown as `tests/conformance/t/x.afk`.
fn failures_of(text: &str) -> Vec<String> {
    let shown = "tests/conformance/t/x.afk";
    let header = match header(shown, text) {
        Ok(header) => header,
        Err(problem) => return vec![problem],
    };
    let case = Case::new(
        Path::new(ROOT).join("t/x.afk"),
        shown.to_owned(),
        vec![(ENTRY_FILE.to_owned(), text.to_owned())],
        header,
        Vec::new(),
    );
    skipped(&case, verdict(&case, &check_case(&case, &plugins())))
}

/// Every case's plugins, installed.
fn plugins() -> Plugins {
    installed(&shared(), &[]).unwrap_or_else(|err| panic!("{err}"))
}

#[test]
fn a_wrong_marker_and_an_unclaimed_diagnostic_are_both_reported() {
    let failures = failures_of("// case: fail\n\nX :: 1_ // error: invalid duration\n");
    assert_eq!(
        failures,
        [
            "tests/conformance/t/x.afk:3: marker not hit: error: invalid duration",
            "tests/conformance/t/x.afk:3: unclaimed: error: invalid number `1_` \
             // hint: `_` goes between two digits, as in `1_000`",
        ]
    );
    // Right text, wrong line: a line is compared, not just the message.
    let failures = failures_of("// case: fail\n// error-next: invalid number\n\nX :: 1_\n");
    assert_eq!(failures.len(), 2, "{failures:#?}");
    assert!(failures[0].starts_with("tests/conformance/t/x.afk:3: marker not hit"));
    assert!(failures[1].starts_with("tests/conformance/t/x.afk:4: unclaimed"));
}

#[test]
fn a_refused_line_holds_a_cases_own_plugin_to_its_refusal() {
    let shown = "tests/conformance/t/x";
    let chat = include_str!("conformance_plugins/@test/chat/afkd-plugin.toml");
    let misspelt = chat.replace("returns = \"Message\"", "returns = \"Mesage\"");
    let refusal = "declares action `send` returning type `Mesage`; a type is int, float, bool, \
                   str, duration, time, list[T], map[str, T], T? or a handle type it declares \
                   (Message)";
    let failures_of = |manifest: &str, refused: &str| {
        let entry = format!("// case: fail\n// refused: {refused}\nX :: 1\n");
        let header = header(&format!("{shown}/{ENTRY_FILE}"), &entry).expect("the header reads");
        let plugin = own_plugin(shown, "plugins/@test/chat/afkd-plugin.toml", manifest)
            .expect("a manifest under plugins/")
            .expect("it reads");
        let case = Case::new(
            Path::new(ROOT).join("t/x"),
            shown.to_owned(),
            vec![(ENTRY_FILE.to_owned(), entry)],
            header,
            vec![plugin],
        );
        let mut failures = Vec::new();
        let plugins = plugins_of(&case, &shared(), &mut failures);
        assert!(
            plugins.is_none(),
            "a refused case is not checked: {refused}"
        );
        failures
    };

    assert_eq!(failures_of(&misspelt, refusal), Vec::<String>::new());
    assert_eq!(
        failures_of(chat, refusal),
        [format!("{shown}: its own plugin is not refused: {refusal}")]
    );
    assert_eq!(
        failures_of(&misspelt, "a handle type it declares (Card)"),
        [format!(
            "{shown}: its own plugin is refused otherwise: the stand-in @test/chat {refusal}; \
             the case expects: a handle type it declares (Card)"
        )]
    );

    // Only a fail case, whose tree is never checked once refused, carries the line.
    assert_eq!(
        header("t/x.afk", "// case: check\n// refused: twice\n"),
        Err("t/x.afk:2: only a fail case expects its own plugin refused".to_owned())
    );
    assert_eq!(
        header("t/x.afk", "// case: fail\n// refused:\n"),
        Err("t/x.afk:2: a refused line is // refused: <refusal text>".to_owned())
    );
}

#[test]
fn next_markers_hints_and_two_markers_on_a_line_claim_their_diagnostics() {
    // An `error-next` above a `$` line, whose rest is the shell's; two errors on one
    // line, each with its hint; and an `error-next` on the last line, claiming the line
    // past it, where an expression cut off by the end of the file is reported.
    let clean = "// case: fail
import \"afkd\"; import \"svc:manual\"

s :: service(manual) {
  on_run proc(run: afkd.Run) {
    // error-next: invalid identifier `名前` // hint: ASCII letters
    $ echo \"日本 🦀 #{名前}\"
    _x := run & run @ run // error: unexpected `&` // hint: `&&` // error: unexpected character `@`
  }
}

X :: (1 +
// error-next: expected an expression, found the end of the file
";
    assert_eq!(
        failures_of(clean),
        Vec::<String>::new(),
        "{:#?}",
        build_tree(
            &[(ENTRY_FILE.into(), clean.into())],
            &plugins(),
            &|name| (name == "HOME").then(|| DOC_HOME.to_owned()),
            None
        )
        .0
        .iter()
        .map(|f| f.diagnostic.render(&f.file))
        .collect::<Vec<_>>()
    );
    // A wrong hint fragment misses, and leaves its diagnostic unclaimed.
    let failures = failures_of(&clean.replace("// hint: `&&`", "// hint: `||`"));
    assert_eq!(failures.len(), 2, "{failures:#?}");
    assert!(failures[0].starts_with(
        "tests/conformance/t/x.afk:8: marker not hit: error: unexpected `&` // hint: `||`"
    ));
    assert!(
        failures[1].starts_with("tests/conformance/t/x.afk:8: unclaimed: error: unexpected `&`")
    );
    // A file ending in no line break: the `-next` marker's line is the last one.
    let failures = failures_of("// case: fail\n// error-next: unterminated string\nX :: \"open");
    assert_eq!(failures, Vec::<String>::new());
}

#[test]
fn a_check_case_with_a_diagnostic_or_a_marker_and_a_bad_header_fail() {
    assert_eq!(
        failures_of("// case: check\nX :: 1\n"),
        Vec::<String>::new()
    );
    assert_eq!(
        failures_of("// case: check\nX :: 1_\n"),
        [
            "tests/conformance/t/x.afk:2: unclaimed: error: invalid number `1_` \
          // hint: `_` goes between two digits, as in `1_000`"
        ]
    );
    assert_eq!(
        failures_of("// case: check\nX :: 1 // error: nothing\n"),
        ["tests/conformance/t/x.afk:2: a check case carries a marker: error: nothing"]
    );
    assert_eq!(
        failures_of("// case: fail\nX :: 1\n"),
        ["tests/conformance/t/x.afk:1: a fail case carries no marker"]
    );
    assert_eq!(
        failures_of("// case: walk\nX :: 1\n"),
        ["tests/conformance/t/x.afk:1: unknown case kind `walk`"]
    );
    assert_eq!(
        failures_of("X :: 1\n"),
        ["tests/conformance/t/x.afk:1: no `// case: check|fail|run` line"]
    );
    assert_eq!(
        failures_of("// case: check\n// spec: 4.10, 99.9\nX :: 1\n"),
        ["tests/conformance/t/x.afk:2: docs/language/reference.md has no section `99.9`"]
    );
    assert_eq!(
        failures_of("// case: fail\nX :: 1_ // hint: digits // error:\n"),
        [
            "tests/conformance/t/x.afk:2: `hint:` follows no `error:` or `warning:`",
            "tests/conformance/t/x.afk:2: `error:` has no text",
            "tests/conformance/t/x.afk:2: unclaimed: error: invalid number `1_` \
             // hint: `_` goes between two digits, as in `1_000`",
        ]
    );
}

#[test]
fn an_env_line_sets_a_variable_for_its_case() {
    let daemon = |password_line: &str| {
        format!(
            "import \"std:env\"\n\ndaemon {{\n  listen   \"0.0.0.0:8788\"\n  {password_line}\n}}\n"
        )
    };
    let read = "password env.get(\"P\")";
    // Unset, as every variable but HOME is.
    let unset = format!(
        "// case: fail\n{}",
        daemon(&format!("{read} // error: password is nil: P is unset"))
    );
    assert_eq!(failures_of(&unset), Vec::<String>::new());
    // Set, the value the rest of the line, spaces and all.
    let set = format!("// case: check\n// env: P=s3cret ✓ 日本\n{}", daemon(read));
    assert_eq!(failures_of(&set), Vec::<String>::new());
    assert_eq!(
        failures_of(&set.replace("// env: P=s3cret ✓ 日本\n", "")),
        [
            "tests/conformance/t/x.afk:6: unclaimed: error: password is nil: P is unset \
          // note: only password nil, written as the value, binds unauthenticated, so no \
          environment variable can open the endpoint \
          // hint: set P, or write password nil to bind unauthenticated"
        ]
    );
    // Set but empty, after a spec line.
    let empty = format!(
        "// case: fail\n// spec: 15.1\n// env: P=\n{}",
        daemon(&format!(
            "{read} // error: password is empty: P is set but empty"
        ))
    );
    assert_eq!(failures_of(&empty), Vec::<String>::new());
}

#[test]
fn a_marker_on_the_case_line_claims_line_one() {
    // A one-file case's line 1 is its header, so no check can report there; a directory
    // case's `config_files/a_required_key_with_no_config_file/` claims a real one.
    let text = "// case: fail // error: x // hint: y\nX :: 1\n";
    let header = header("t.afk", text).expect("the header reads");
    assert_eq!((header.kind, header.env), (Kind::Fail, Vec::new()));
    let markers = markers(text).expect("the markers read");
    assert_eq!(markers.len(), 1, "{markers:#?}");
    assert_eq!(markers[0].line, 1);
    assert_eq!(markers[0].written(), "error: x // hint: y");
    assert_eq!(
        failures_of("// case: check // error: x\nX :: 1\n"),
        ["tests/conformance/t/x.afk:1: a check case carries a marker: error: x"]
    );
}

#[test]
fn a_malformed_env_line_is_reported() {
    for line in ["// env: =x", "// env: NOEQUALS"] {
        assert_eq!(
            failures_of(&format!("// case: check\n// spec: 15.1\n{line}\nX :: 1\n")),
            ["tests/conformance/t/x.afk:3: an env line is NAME=value"],
            "{line}"
        );
    }
}

#[test]
fn a_cases_own_plugin_is_named_by_its_path_and_shaped_by_its_manifest() {
    let shown = "tests/conformance/t/x";
    let companion = "version = \"1.0.0\"\nproto = 2\nshape = \"companion\"\n";
    let plugin = own_plugin(shown, "plugins/@local/日本/afkd-plugin.toml", companion)
        .expect("a manifest under plugins/")
        .expect("it reads");
    assert_eq!(
        (plugin.install.as_str(), plugin.shape),
        ("@local/日本", PluginShape::Companion)
    );
    // Any other file is the tree's.
    assert!(own_plugin(shown, "plugins/@local/quiet.afk", "port 1\n").is_none());
    assert!(own_plugin(shown, "afkd-plugin.toml", companion).is_none());
    for path in [
        "plugins/local/quiet/afkd-plugin.toml",
        "plugins/@local/afkd-plugin.toml",
        "plugins/@local/a/b/afkd-plugin.toml",
    ] {
        assert_eq!(
            own_plugin(shown, path, companion).map(Result::err),
            Some(Some(format!(
                "{shown}/{path}: a case's own plugin is plugins/@scope/name/afkd-plugin.toml"
            ))),
            "{path}"
        );
    }
    for manifest in ["version = \"1.0.0\"\n", "shape = \"engine\"\n"] {
        assert!(
            own_plugin(shown, "plugins/@local/quiet/afkd-plugin.toml", manifest)
                .is_some_and(|plugin| plugin.is_err()),
            "{manifest}"
        );
    }
}

#[test]
fn a_golden_sits_beside_its_run_case_and_nowhere_else() {
    let root = tempfile::tempdir().expect("a temp dir");
    let topic = root.path().join("run");
    std::fs::create_dir_all(topic.join("in_a_tree")).unwrap();
    let write = |name: &str, text: &str| std::fs::write(topic.join(name), text).unwrap();
    let run = "// case: run\nX :: 1\n";
    write("prints.afk", run);
    write("prints.out", "日本 ✓\n");
    write("in_a_tree/daemon.afk", run);
    write("in_a_tree.out", "");
    write("checks.afk", "// case: check\nX :: 1\n");
    write("checks.out", "");
    write("gone.out", "");
    let read = cases(root.path());
    let problems: Vec<&String> = read.iter().filter_map(|case| case.as_ref().err()).collect();
    assert_eq!(
        problems,
        [
            "tests/conformance/run/checks.out: a golden beside a case that does not run: \
             only a run case has one",
            "tests/conformance/run/gone.out: a golden with no case beside it",
        ]
    );
    let goldens: Vec<_> = read
        .iter()
        .flatten()
        .filter(|case| case.kind == Kind::Run)
        .map(Case::golden)
        .collect();
    assert_eq!(
        goldens,
        [topic.join("in_a_tree.out"), topic.join("prints.out")]
    );
    // One case read, not one per file: the golden is no case of its own.
    assert_eq!(read.len(), 5, "{problems:#?}");
    assert!(case(root.path(), &topic.join("prints.out")).is_err());
}

#[test]
fn a_zone_line_is_a_run_cases_and_a_posix_rule() {
    let text = "// case: run\n// spec: 14.8\n// zone: IST-5:30\nX :: 1\n";
    let read = header("t/x.afk", text).expect("a run case's zone line reads");
    assert_eq!(read.zone.as_deref(), Some("IST-5:30"));
    // It follows the skip line and precedes the env lines.
    let skip = "// skip: ABC-1234: the spec differs";
    let text = format!("// case: run\n{skip}\n// zone: CET-1\nX :: 1\n");
    let read = header("t/x.afk", &text).expect("it follows a skip line");
    assert_eq!(read.zone.as_deref(), Some("CET-1"));
    assert_eq!(
        header("t/x.afk", "// case: run\nX :: 1\n").map(|read| read.zone),
        Ok(None)
    );
    // A check reads no zone, so neither a check case nor a fail case takes the line.
    for kind in ["check", "fail"] {
        assert_eq!(
            header("t/x.afk", &format!("// case: {kind}\n// zone: IST-5:30\n")),
            Err("t/x.afk:2: only a run case takes a zone line: a check reads no zone".to_owned()),
            "{kind}"
        );
    }
    assert_eq!(
        header("t/x.afk", "// case: run\n// zone:\n"),
        Err("t/x.afk:2: a zone line is // zone: <POSIX TZ rule>".to_owned())
    );
}

#[test]
fn a_stop_line_is_a_run_cases_and_a_line_it_writes() {
    let text = "// case: run\n// spec: 4.12\n// zone: IST-5:30\n// stop: up ✓\nX :: 1\n";
    let read = header("t/x.afk", text).expect("a run case's stop line reads");
    assert_eq!(read.stop.as_deref(), Some("up ✓"));
    assert_eq!(
        header("t/x.afk", "// case: run\nX :: 1\n").map(|read| read.stop),
        Ok(None)
    );
    // A check runs nothing, so neither a check case nor a fail case takes the line.
    for kind in ["check", "fail"] {
        assert_eq!(
            header("t/x.afk", &format!("// case: {kind}\n// stop: up\n")),
            Err("t/x.afk:2: only a run case takes a stop line: a check runs nothing".to_owned()),
            "{kind}"
        );
    }
    assert_eq!(
        header("t/x.afk", "// case: run\n// stop:\n"),
        Err("t/x.afk:2: a stop line is // stop: <a line the run writes>".to_owned())
    );
}

#[test]
fn a_run_case_takes_warnings_but_no_error_and_no_env_line() {
    let site = |body: &str| {
        format!(
            "import \"afkd\"; import \"svc:manual\"\n\nsite :: service(manual) {{\n  \
             on_run proc(_run: afkd.Run) {{\n    {body}\n  }}\n}}\n"
        )
    };
    // No marker, and a claimed warning: both read clean.
    assert_eq!(
        failures_of(&format!("// case: run\n{}", site("$ echo 日本"))),
        Vec::<String>::new()
    );
    let bare = "len(\"日本\") // warning: is never used";
    assert_eq!(
        failures_of(&format!("// case: run\n{}", site(bare))),
        Vec::<String>::new()
    );
    // An unclaimed warning is a miss, as in a fail case.
    let failures = failures_of(&format!("// case: run\n{}", site("len(\"日本\")")));
    assert_eq!(failures.len(), 1, "{failures:#?}");
    assert!(
        failures[0].starts_with("tests/conformance/t/x.afk:6: unclaimed: warning: "),
        "{failures:#?}"
    );
    // An error marker is no run case's, even where it is hit.
    let failures = failures_of(&format!(
        "// case: run\n{}",
        site("_x := 1 + 0.5 // error: cannot apply +")
    ));
    assert_eq!(
        failures[0],
        "tests/conformance/t/x.afk:6: a run case expects no error, so make it a fail case: \
         error: cannot apply +"
    );
    assert_eq!(
        failures_of("// case: run\n// spec: 4.10\n// env: P=1\nX :: 1\n"),
        [
            "tests/conformance/t/x.afk:3: a run case takes no env line: its run reads the \
             real environment"
        ]
    );
}

#[test]
fn every_section_has_a_passing_and_a_failing_case() {
    let gaps = real_gaps(&spec_lines());
    assert!(
        gaps.is_empty(),
        "{} gap(s) between docs/language/reference.md and the cases:\n{}",
        gaps.len(),
        gaps.join("\n")
    );
}

#[test]
fn removing_a_sections_only_case_reddens_the_gate_with_its_number() {
    let all = spec_lines();
    let sections = spec_sections(REFERENCE);
    let before = real_gaps(&all);
    for (side, kinds, case) in [
        (Need::Fail, &[Kind::Fail][..], "fail case"),
        (
            Need::Pass,
            &[Kind::Check, Kind::Run][..],
            "check or run case",
        ),
    ] {
        // The first gated section exactly one case of the side names, picked by data.
        let naming = |section: &Section| -> Vec<usize> {
            all.iter()
                .enumerate()
                .filter(|(_, (kind, spec))| kinds.contains(kind) && spec.contains(&section.number))
                .map(|(at, _)| at)
                .collect()
        };
        let (section, only) = sections
            .iter()
            .filter(|section| is_gated(section))
            .filter(|section| {
                !EXEMPT
                    .iter()
                    .any(|&(number, need, _)| number == section.number && need.excuses(side))
            })
            .find_map(|section| match naming(section).as_slice() {
                [only] => Some((section, *only)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no gated section is named by exactly one {case}"));
        let mut fewer = all.clone();
        fewer.remove(only);
        let new: Vec<String> = real_gaps(&fewer)
            .into_iter()
            .filter(|gap| !before.contains(gap))
            .collect();
        assert_eq!(
            new,
            [format!(
                "docs/language/reference.md §{} {}: no {case} names it in its `// spec:` line",
                section.number, section.title
            )]
        );
    }
}

#[test]
fn the_gate_holds_only_gated_sections_and_honest_exemptions() {
    let spec = "\
## Notation
How to read this.
## Contents
1. [Lexical structure](#1-lexical-structure)
## 1. Lexical structure

### 1.1 `日本` ✓
A file is UTF-8.
### 1.2 Comments
`//` to the end of the line.
## 2. Types
Every value has a type.
";
    let sections = spec_sections(spec);
    // Notation and Contents carry no number, so they are no sections.
    assert_eq!(
        sections
            .iter()
            .map(|section| (
                section.number.as_str(),
                section.title.as_str(),
                section.has_body
            ))
            .collect::<Vec<_>>(),
        [
            ("1", "Lexical structure", false),
            ("1.1", "`日本` ✓", true),
            ("1.2", "Comments", true),
            ("2", "Types", true),
        ]
    );
    let (first, second, intro) = (["1.1".to_owned()], ["1.2".to_owned()], ["2".to_owned()]);
    // §1 has no text of its own, so nothing is asked of it; §2's intro is held to both
    // sides.
    assert_eq!(
        gaps(
            &sections,
            &[
                (Kind::Check, &first),
                (Kind::Fail, &first),
                (Kind::Run, &second),
                (Kind::Fail, &second),
                (Kind::Check, &intro),
                (Kind::Fail, &intro)
            ],
            &[]
        ),
        Vec::<String>::new()
    );
    assert_eq!(
        gaps(&sections, &[], &[]),
        [
            "docs/language/reference.md §1.1 `日本` ✓: no check or run case names it in its `// spec:` line",
            "docs/language/reference.md §1.1 `日本` ✓: no fail case names it in its `// spec:` line",
            "docs/language/reference.md §1.2 Comments: no check or run case names it in its `// spec:` line",
            "docs/language/reference.md §1.2 Comments: no fail case names it in its `// spec:` line",
            "docs/language/reference.md §2 Types: no check or run case names it in its `// spec:` line",
            "docs/language/reference.md §2 Types: no fail case names it in its `// spec:` line",
        ]
    );
    // Each side is asked for on its own, and the title is quoted as written.
    assert_eq!(
        gaps(
            &sections,
            &[
                (Kind::Check, &first),
                (Kind::Fail, &second),
                (Kind::Check, &intro),
                (Kind::Fail, &intro)
            ],
            &[]
        ),
        [
            "docs/language/reference.md §1.1 `日本` ✓: no fail case names it in its `// spec:` line",
            "docs/language/reference.md §1.2 Comments: no check or run case names it in its `// spec:` line",
        ]
    );
    // An entry excuses only the side it names.
    assert_eq!(
        gaps(
            &sections,
            &[(Kind::Check, &intro), (Kind::Fail, &intro)],
            &[("1.1", Need::Fail, "why"), ("1.2", Need::Both, "why")]
        ),
        [
            "docs/language/reference.md §1.1 `日本` ✓: no check or run case names it in its `// spec:` line"
        ]
    );
    // An entry for a side a case covers, or for a section the gate does not hold, is
    // reported.
    assert_eq!(
        gaps(
            &sections,
            &[
                (Kind::Check, &first),
                (Kind::Fail, &first),
                (Kind::Check, &intro),
                (Kind::Fail, &intro)
            ],
            &[
                ("1.1", Need::Fail, "why"),
                ("1.2", Need::Both, "why"),
                ("1", Need::Pass, "why"),
                ("99.1", Need::Fail, "why"),
            ]
        ),
        [
            "§1.1 is exempt from a fail case but has one: take that side out of EXEMPT",
            "EXEMPT names §1, which is not a gated section",
            "EXEMPT names §99.1, which is not a gated section",
        ]
    );
}

#[test]
fn a_spec_line_naming_a_section_only_the_record_has_is_reported() {
    for section in ["19.8", "7.11"] {
        assert_eq!(
            header(
                "t/x.afk",
                &format!("// case: check\n// spec: {section}\nX :: 1\n")
            ),
            Err(format!(
                "t/x.afk:2: docs/language/reference.md has no section `{section}`"
            ))
        );
    }
    // 2.7 and 13.5 are sections the reference has and the record lacks.
    let read = header("t/x.afk", "// case: check\n// spec: 2.7, 13.5\nX :: 1\n")
        .expect("the reference has both sections");
    assert_eq!(read.spec, ["2.7", "13.5"]);
}

#[test]
fn the_gate_holds_the_references_language_sections() {
    let sections = spec_sections(REFERENCE);
    let gated: Vec<&str> = sections
        .iter()
        .filter(|section| is_gated(section))
        .map(|section| section.number.as_str())
        .collect();
    for number in [
        "2.7", "13.5", "14.22", "14.24", "18.4", "2", "4", "12", "13", "14", "15", "16", "18",
    ] {
        assert!(gated.contains(&number), "§{number} is gated");
    }
    // These chapters have no text of their own, and Notation and Contents have no number.
    for number in ["1", "3", "5", "6", "7", "8", "9", "10", "11", "17"] {
        assert!(!gated.contains(&number), "§{number} is not gated");
    }
    assert!(sections
        .iter()
        .all(|section| section.title != "Notation" && section.title != "Contents"));
    // Nothing names a section yet, and the reference's own §2.7 is asked for.
    assert!(gaps(&sections, &[], &[]).contains(
        &"docs/language/reference.md §2.7 Proc types: no fail case names it in its \
              `// spec:` line"
            .to_owned()
    ));
}

#[test]
fn the_ledger_numbers_each_subsection_and_decision_once() {
    let faults = ledger_faults(RECORD);
    assert!(
        faults.is_empty(),
        "{} numbering fault(s) in docs/lang-design.md §22:\n{}",
        faults.len(),
        faults.join("\n")
    );
}

#[test]
fn a_repeated_or_skipped_ledger_number_is_reported() {
    let spec = "\
## 21. Checklist
| # | Item |
| --- | --- |
| 7 | not a decision |
## 22. Decisions

### 22.1 A
| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 2 | `日本` first | 2.1 | none |
### 22.2 B
| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 1 | second | 2.2 | none |
### 22.2 C
| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 2 | taken twice | 2.3 | none |
### 22.4 D
| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 5 | past a gap | 2.4 | none |
## 23. Parked
### 23.1 E
| 9 | not a decision |
";
    // One break is one fault, and the subsections after it are judged from it.
    assert_eq!(
        ledger_faults(spec),
        [
            "docs/lang-design.md §22.2 C: the subsection after §22.2 is §22.3",
            "docs/lang-design.md §22.4 D: the subsection after §22.2 is §22.3",
            "docs/lang-design.md §22: 2 rows number decision 2",
            "docs/lang-design.md §22: no row numbers decision 3, below the highest, 5",
            "docs/lang-design.md §22: no row numbers decision 4, below the highest, 5",
        ]
    );
    // Rows sit in any order: only their numbers are held.
    let sorted_by_topic = "\
## 22. Decisions
### 22.1 A
| 2 | a |
### 22.2 B
| 3 | b |
### 22.3 C
| 1 | c |
## 23. Parked
";
    assert_eq!(ledger_faults(sorted_by_topic), Vec::<String>::new());
    assert_eq!(
        ledger_faults("## 22. Decisions\n### 22.2 B\n| 1 | b |\n"),
        ["docs/lang-design.md §22.2 B: §22's first subsection is §22.1"]
    );
}

#[test]
fn a_skip_line_names_its_issue_and_a_reason() {
    for line in [
        "// skip: no",
        "// skip: ABC-1234:",
        "// skip: ABC-: x",
        "// skip: -1234: x",
        "// skip: abc-12: x",
        "// skip: ABC-12a: x",
        "// skip: AbCd1234: x",
        "// skip:",
    ] {
        assert_eq!(
            failures_of(&format!("// case: check\n// spec: 2.2\n{line}\nX :: 1\n")),
            ["tests/conformance/t/x.afk:3: a skip line is // skip: <issue id>: <reason>"],
            "{line}"
        );
    }
    let skip = "// skip: ABC-1234: the code gives no error where §2.2 says it does ✗";
    let read = header("t.afk", &format!("// case: fail\n{skip}\nX :: 1\n")).expect("it reads");
    assert_eq!(
        read.skip,
        Some((
            2,
            "ABC-1234: the code gives no error where §2.2 says it does ✗".to_owned()
        ))
    );
    // A skipped case that passes is stale; one that misses is quiet.
    assert_eq!(
        failures_of(&format!("// case: check\n// spec: 2.2\n{skip}\nX :: 1\n")),
        ["tests/conformance/t/x.afk:3: a skipped case passes: drop its skip line"]
    );
    assert_eq!(
        failures_of(&format!("// case: fail\n// spec: 2.2\n{skip}\nX :: 1\n")),
        Vec::<String>::new()
    );
    // The env lines follow it.
    assert_eq!(
        failures_of(&format!(
            "// case: fail\n// spec: 2.2\n{skip}\n// env: P=日本\nX :: 1 // error: nothing\n"
        )),
        Vec::<String>::new()
    );
}
