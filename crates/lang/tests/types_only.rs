//! A check that only types (reference §5.2, §14.5): a tree resolved and checked with
//! [`Evaluation::TypesOnly`], or by [`check_types`], computes no constant, calls no proc and
//! no std function and reads no variable, so a host whose environment and name panic when
//! asked, and whose zone panics when read, checks it. It reports every error that needs no
//! value, and leaves one only a value shows, a `fail(…)` fallback that trips or a key a
//! constant map lacks, to the load, which still reports it.

use std::collections::BTreeMap;
use std::path::Path;

use afkd_lang::consts::Zone;
use afkd_lang::fence::{check_types, Plugins, ENTRY_FILE};
use afkd_lang::{
    check, load_config_from, load_from, resolve, CheckOptions, ConfigOptions, Evaluation,
    LoadOptions, ResolveOptions, Severity, Tree,
};

use crate::support::{self, TestSchemas};

/// A zone that panics when read: a types-only check reads none.
struct PanicZone;

impl Zone for PanicZone {
    fn rfc3339(&self, seconds: i64) -> String {
        panic!("the zone writes second {seconds}")
    }

    fn format(&self, seconds: i64, layout: &str) -> String {
        panic!("the zone formats second {seconds} by {layout:?}")
    }

    fn parse(&self, text: &str, layout: &str) -> Result<i64, String> {
        panic!("the zone parses {text:?} by {layout:?}")
    }

    fn weekday(&self, seconds: i64) -> u8 {
        panic!("the zone reads the weekday of second {seconds}")
    }
}

/// The tree: a variable, a constant map read by the machine's name, a time written by the
/// zone, and a proc that fails, each read at load.
const TREE: &str = r#"import "std:env"; import "std:os"; import "std:time"

HOME :: env.get("HOME") ?? fail("HOME is not set")
MACHINES :: { builder: 1 }
THIS :: MACHINES[os.hostname()] ?? fail("no settings")
STAMP :: time.format(time.from_unix(0), "%F %Z")
N :: count()

/// Counts, and fails.
///
/// Returns the count, which it never gets to.
count :: proc() -> int {
  fail("counted")
}
"#;

/// [`TREE`] with a constant whose value is a type error: a `str?` plus an int.
fn with_a_type_error() -> String {
    format!("{TREE}\nX :: env.get(\"HOME\") + 1\n")
}

/// The line, from 1, of the first line of `text` that starts with `start`.
fn line_of(text: &str, start: &str) -> usize {
    let at = text.lines().position(|line| line.starts_with(start));
    at.expect("the line is in the text") + 1
}

/// The entry file `daemon`, the tree's only file, held in memory.
fn tree(daemon: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(ENTRY_FILE.to_owned(), daemon.to_owned())])
}

/// The errors of the tree whose entry file is `daemon`, loaded, resolved and checked only for
/// its types with the plugin schemas of [`TestSchemas`], each as its line and message, under a
/// host whose environment and name panic when asked.
fn types_only(daemon: &str) -> Vec<(usize, String)> {
    let files = tree(daemon);
    let load = LoadOptions {
        installed: &[],
        by_hand: false,
        agents: support::agents(),
        tests: afkd_lang::Tests::Skip,
    };
    let program = load_from(Tree::Memory(&files), Path::new(ENTRY_FILE), &load);
    let env = |name: &str| -> Option<String> { panic!("env.get({name:?}) is read") };
    let hostname = || -> String { panic!("os.hostname() is asked") };
    let schemas = TestSchemas::new();
    let resolve_opts = ResolveOptions {
        installed: &[],
        schemas: &schemas,
        env: &env,
        hostname: &hostname,
        zone: Some(&PanicZone),
        evaluation: Evaluation::TypesOnly,
        tests: afkd_lang::Tests::Skip,
    };
    let resolved = resolve(&program, &resolve_opts);
    let check_opts = CheckOptions {
        installed: &[],
        schemas: &schemas,
        env: &env,
        evaluation: Evaluation::TypesOnly,
    };
    let checked = check(&program, &resolved, &check_opts);
    program
        .diagnostics
        .iter()
        .chain(&resolved.diagnostics)
        .chain(&checked.diagnostics)
        .filter(|d| d.diagnostic.severity == Severity::Error)
        .map(|d| {
            let line = program
                .source(d.file)
                .position(d.diagnostic.span.start)
                .line;
            (line, d.diagnostic.message.clone())
        })
        .collect()
}

/// The errors [`check_types`] finds in the tree whose entry file is `daemon`, with no plugin
/// installed, each as its line and message.
fn fence_types_only(daemon: &str) -> Vec<(usize, String)> {
    let plugins = Plugins::new(&[], support::agents()).expect("no stand-in to read");
    let files: Vec<(String, String)> = tree(daemon).into_iter().collect();
    check_types(&files, &plugins)
        .iter()
        .filter(|f| f.diagnostic.severity == Severity::Error)
        .map(|f| {
            let line = f.file.position(f.diagnostic.span.start).line;
            (line, f.diagnostic.message.clone())
        })
        .collect()
}

#[test]
fn a_tree_that_reads_the_machine_at_load_types_clean_and_reads_nothing() {
    assert_eq!(types_only(TREE), Vec::<(usize, String)>::new());
}

#[test]
fn a_type_error_in_a_constant_is_reported_at_its_place() {
    let daemon = with_a_type_error();
    assert_eq!(
        types_only(&daemon),
        [(
            line_of(&daemon, "X ::"),
            "cannot apply + to str? and int".to_owned()
        )]
    );
}

#[test]
fn a_key_a_constant_map_lacks_is_left_to_the_load() {
    let daemon = format!("{TREE}\nTHAT :: MACHINES[\"nope\"] ?? fail(\"no such machine\")\n");
    assert_eq!(types_only(&daemon), Vec::<(usize, String)>::new());
}

#[test]
fn check_types_gives_the_same_verdicts() {
    assert_eq!(fence_types_only(TREE), Vec::<(usize, String)>::new());
    let daemon = with_a_type_error();
    assert_eq!(fence_types_only(&daemon), types_only(&daemon));
}

#[test]
fn a_machines_load_still_fails_at_the_fallback() {
    let files = tree(TREE);
    let env = |_: &str| None;
    let schemas = TestSchemas::new();
    let outcome = load_config_from(
        Tree::Memory(&files),
        Path::new(ENTRY_FILE),
        &ConfigOptions {
            installed: &[],
            schemas: &schemas,
            env: &env,
            hostname: &|| "builder".to_owned(),
            zone: None,
            by_hand: false,
            tests: afkd_lang::Tests::Skip,
        },
    );
    assert!(outcome.config.is_none(), "the load fails");
    let home = line_of(TREE, "HOME ::");
    assert!(
        outcome.errors.iter().any(|finding| {
            finding.error.line() == Some(home)
                && finding.error.card_message() == "failed at load: HOME is not set"
        }),
        "{:#?}",
        outcome.errors
    );
}
