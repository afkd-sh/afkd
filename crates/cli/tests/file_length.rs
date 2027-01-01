//! The length of a source file: **no Rust file under `crates/` has more than [`MAX_LINES`]
//! lines of its own.** The lines of its tests do not count, so a unit test stays in the file
//! of the code it tests. [`LONG_FILES`] lists the files that were longer when the limit came,
//! each with its length. An entry only goes down, until the file fits and the entry goes.
//!
//! Test code here is:
//!
//! - a file under a crate's `tests/` directory;
//! - a file module declared under a test gate, and the files under its directory;
//! - from a file's first inline `mod` under `#[cfg(test)]` to the end of the file. Clippy's
//!   `items_after_test_module` holds that no other code comes after it.
//!
//! A test gate on any other item, such as one function, is counted with the code around it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::core_names_no_vendor::{scan, test_files};
use crate::source_conventions::{rust_sources, REPO_ROOT};

/// The most lines of its own that a Rust file may have.
const MAX_LINES: usize = 800;

/// The files longer than [`MAX_LINES`], in path order, each with the number of lines it has.
const LONG_FILES: &[(&str, usize)] = &[
    ("crates/app/src/autoscale.rs", 1097),
    ("crates/app/src/cloud.rs", 1993),
    ("crates/app/src/cloud/feed.rs", 1141),
    ("crates/app/src/factories.rs", 847),
    ("crates/app/src/headless.rs", 2465),
    ("crates/app/src/host.rs", 2489),
    ("crates/app/src/lib.rs", 1737),
    ("crates/app/src/selfuninstall.rs", 1345),
    ("crates/app/src/selfupdate.rs", 886),
    ("crates/cli/src/args.rs", 863),
    ("crates/cli/src/lib.rs", 1111),
    ("crates/cli/src/render.rs", 1567),
    ("crates/client/src/cloud.rs", 1033),
    ("crates/client/src/top.rs", 1755),
    ("crates/drive/src/spine.rs", 1170),
    ("crates/engine/src/eval.rs", 1811),
    ("crates/engine/src/eval/agent.rs", 824),
    ("crates/engine/src/eval/scope.rs", 962),
    ("crates/engine/src/eval/stdlib.rs", 1675),
    ("crates/engine/src/jail/proxy.rs", 944),
    ("crates/engine/src/jail/server.rs", 895),
    ("crates/engine/src/queue.rs", 1025),
    ("crates/engine/src/supervisor.rs", 1861),
    ("crates/lang/src/ast.rs", 2179),
    ("crates/lang/src/check.rs", 11398),
    ("crates/lang/src/check/instance.rs", 837),
    ("crates/lang/src/check/settings.rs", 2852),
    ("crates/lang/src/check/sh_interp.rs", 1259),
    ("crates/lang/src/collection.rs", 1378),
    ("crates/lang/src/consts.rs", 2869),
    ("crates/lang/src/consts/library.rs", 879),
    ("crates/lang/src/consts/run.rs", 3160),
    ("crates/lang/src/consts/run/fakes/fs.rs", 1017),
    ("crates/lang/src/highlight.rs", 825),
    ("crates/lang/src/ir.rs", 1084),
    ("crates/lang/src/ir/build.rs", 3196),
    ("crates/lang/src/lexer.rs", 1515),
    ("crates/lang/src/lower.rs", 1057),
    ("crates/lang/src/manifest.rs", 1716),
    ("crates/lang/src/package.rs", 2214),
    ("crates/lang/src/parser.rs", 5517),
    ("crates/lang/src/printer/canon.rs", 1262),
    ("crates/lang/src/printer/print.rs", 2056),
    ("crates/lang/src/resolve.rs", 5858),
    ("crates/lang/src/schema.rs", 3236),
    ("crates/lang/src/stdlib.rs", 3315),
    ("crates/lang/src/types.rs", 1677),
    ("crates/plugin-host/src/install.rs", 1555),
    ("crates/plugin-host/src/plugins.rs", 838),
    ("crates/plugin-host/src/plugintrigger.rs", 2402),
    ("crates/sandbox/src/lib.rs", 900),
    ("crates/system/src/jail.rs", 923),
    ("crates/system/src/service.rs", 829),
    ("crates/system/src/subprocess.rs", 1030),
    ("crates/tui/src/layout.rs", 1967),
    ("crates/tui/src/model.rs", 3265),
    ("crates/tui/src/shell.rs", 3047),
    ("crates/tui/src/treeview.rs", 927),
    ("crates/wire/src/proto.rs", 1053),
];

/// The number of lines in `source` before its first inline test module.
fn own_lines(source: &str) -> usize {
    let lines: Vec<&str> = source.lines().collect();
    (0..lines.len())
        .find(|&at| opens_test_module(&lines[at..]))
        .unwrap_or(lines.len())
}

/// Whether the first of `lines` is a `#[cfg(test)]` at the margin that gates an inline `mod`,
/// with any other attributes and comments between the two.
fn opens_test_module(lines: &[&str]) -> bool {
    let Some((&"#[cfg(test)]", rest)) = lines.split_first() else {
        return false;
    };
    rest.iter()
        .find(|line| !line.starts_with("#[") && !line.starts_with("//"))
        .is_some_and(|item| {
            // The first word, or the second after a visibility.
            item.split(' ').take(2).any(|word| word == "mod") && item.ends_with('{')
        })
}

/// Each way the files of `lengths`, by path, break the limit or differ from their entry in
/// `long_files`, as a line that says what to do.
fn length_faults(lengths: &BTreeMap<String, usize>, long_files: &[(&str, usize)]) -> Vec<String> {
    let listed: BTreeMap<&str, usize> = long_files.iter().copied().collect();
    let off_limit = lengths.iter().filter_map(|(path, &lines)| {
        let fault = match listed.get(path.as_str()) {
            None if lines > MAX_LINES => {
                format!("over the limit of {MAX_LINES}: split it by what its parts do")
            }
            Some(_) if lines <= MAX_LINES => {
                format!("within the limit of {MAX_LINES}: remove its entry")
            }
            Some(&entry) if lines > entry => {
                format!("over the {entry} of its entry: put the new code in a file of its own")
            }
            Some(&entry) if lines < entry => {
                format!("under the {entry} of its entry: lower the entry to {lines}")
            }
            None | Some(_) => return None,
        };
        Some(format!("{path}: {lines} lines, {fault}"))
    });
    let gone = listed
        .keys()
        .filter(|path| !lengths.contains_key(**path))
        .map(|path| format!("{path}: no such source file: remove its entry"));
    off_limit.chain(gone).collect()
}

/// The number of lines of its own that each Rust file outside test code has, by path.
fn source_lengths() -> BTreeMap<String, usize> {
    let root = Path::new(REPO_ROOT);
    let sources: Vec<(String, String)> = rust_sources()
        .into_iter()
        .filter(|(path, _)| path.split('/').nth(2) != Some("tests"))
        .collect();
    let test_paths: Vec<PathBuf> = sources
        .iter()
        .flat_map(|(path, source)| {
            let scan = scan(source).unwrap_or_else(|e| panic!("{path} does not lex: {e}"));
            test_files(&root.join(path), &scan.test_mods)
        })
        .collect();
    sources
        .into_iter()
        .filter(|(path, _)| {
            let file = root.join(path);
            !test_paths.iter().any(|test| file.starts_with(test))
        })
        .map(|(path, source)| (path, own_lines(&source)))
        .collect()
}

#[test]
fn no_source_file_is_longer_than_its_limit() {
    let lengths = source_lengths();
    for file in ["crates/cli/src/args.rs", "crates/lang/src/check.rs"] {
        assert!(lengths.contains_key(file), "the check did not read {file}");
    }
    for file in [
        "crates/client/src/parity.rs",
        "crates/engine/src/eval/tests/parity.rs",
        "crates/wire/src/testutil.rs",
    ] {
        assert!(!lengths.contains_key(file), "the check read {file} as code");
    }
    assert!(
        LONG_FILES.is_sorted_by(|(a, _), (b, _)| a < b),
        "LONG_FILES is in path order, each file once"
    );
    let faults = length_faults(&lengths, LONG_FILES);
    assert!(
        faults.is_empty(),
        "a source file has at most {MAX_LINES} lines, its tests not counted, and \
         LONG_FILES in crates/cli/tests/file_length.rs only shrinks \
         (docs/agents/10-code.md § Modules, files and visibility):\n{}",
        faults.join("\n")
    );
}

/// The faults of one file `a.rs` with `lines` lines, where `long_files` is the list.
fn faults_of(lines: usize, long_files: &[(&str, usize)]) -> Vec<String> {
    length_faults(&BTreeMap::from([("a.rs".to_owned(), lines)]), long_files)
}

#[test]
fn a_file_over_the_limit_is_a_fault_and_one_at_the_limit_is_not() {
    assert_eq!(faults_of(800, &[]), [] as [&str; 0]);
    assert_eq!(
        faults_of(801, &[]),
        ["a.rs: 801 lines, over the limit of 800: split it by what its parts do"]
    );
}

#[test]
fn a_listed_file_may_not_grow() {
    assert_eq!(faults_of(1000, &[("a.rs", 1000)]), [] as [&str; 0]);
    assert_eq!(
        faults_of(1001, &[("a.rs", 1000)]),
        ["a.rs: 1001 lines, over the 1000 of its entry: put the new code in a file of its own"]
    );
}

#[test]
fn a_listed_file_that_shrank_has_its_entry_lowered_or_removed() {
    assert_eq!(
        faults_of(999, &[("a.rs", 1000)]),
        ["a.rs: 999 lines, under the 1000 of its entry: lower the entry to 999"]
    );
    assert_eq!(
        faults_of(800, &[("a.rs", 1000)]),
        ["a.rs: 800 lines, within the limit of 800: remove its entry"]
    );
}

#[test]
fn an_entry_with_no_file_is_removed() {
    assert_eq!(
        faults_of(10, &[("b.rs", 1000)]),
        ["b.rs: no such source file: remove its entry"]
    );
}

#[test]
fn the_lines_of_a_test_module_do_not_count() {
    assert_eq!(own_lines("fn a() {}\n\nfn b() {}\n"), 3);
    assert_eq!(
        own_lines("fn a() {}\n\n#[cfg(test)]\nmod tests {\n    fn b() {}\n}\n"),
        2
    );
    assert_eq!(
        own_lines(
            "fn a() {}\n#[cfg(test)]\n// why\n#[expect(dead_code, reason = \"why\")]\n\
             pub(crate) mod testkit {\n}\n\n#[cfg(test)]\nmod tests {\n}\n"
        ),
        1,
        "the first test module starts the tests, whatever is between its gate and its name"
    );
}

#[test]
fn a_test_gate_on_another_item_does_not_end_the_code() {
    let source = "#[cfg(test)]\nuse a::b;\n#[cfg(test)]\nmod fixture;\nfn a() {}\n\
                  fn b() {\n    #[cfg(test)]\n    mod c {}\n}\n";
    assert_eq!(own_lines(source), 9);
}
