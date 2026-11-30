//! `inspect` and the examples in `///` comments (reference §19.1, §19.5): what a test writes of
//! a value and compares with its `want`, what `Tests::Update` records in place of failing, and
//! the tests a ```` ```afk test ```` block in a description is.

use afkd_lang::Tests;

use crate::support::{config_dir, typecheck_snapshots, typecheck_tests, Snap};

/// Package `shared`: a struct, and a proc whose description holds an example.
const COMMITS: &str = r#"import "std:str"

Commit_Message :: struct {
  subject: str,
  body: str,
}

/// Whether the first line is `type: subject`.
///
/// ```afk test
/// inspect(check_conventional_commit("fix: x"), want="true")
/// ```
///
/// Parameters:
///   message : the commit message
///
/// Returns whether it is conventional.
check_conventional_commit :: proc(message: str) -> bool {
  return str.contains(str.lines(message)[0] ?? "", ": ")
}
"#;

/// Its test file: a constant only its tests see, and a test of the package's own struct.
const COMMITS_TEST: &str = r#"SAMPLE :: "fix: tidy up"

test "own struct" {
  inspect(Commit_Message{ subject: "fix: x", body: "" }, want="Commit_Message{ subject: \"fix: x\", body: \"\" }")
}
"#;

/// The entry file: one test for each kind of value, each passing.
const DAEMON: &str = r#"import "shared"

Build :: enum { Queued, Running(int) }

Job :: struct {
  name: str,
  state: Build,
}

test "a string, unicode and escaped" {
  inspect("日本 \"x\"\n\t\\", want="\"日本 \\\"x\\\"\\n\\t\\\\\"")
}

test "a list" {
  inspect([ "a", "b" ], want="[ \"a\", \"b\" ]")
  inspect([ ], want="[ ]")
}

test "a map" {
  inspect({ b: 2, a: 1, "web-ui": 3 }, want="{ a: 1, b: 2, \"web-ui\": 3 }")
}

test "a struct of another package lists its fields in declaration order" {
  inspect(shared.Commit_Message{ subject: "fix: x", body: "" }, want="shared.Commit_Message{ subject: \"fix: x\", body: \"\" }")
}

test "a member that carries values and one that carries none" {
  inspect(Build.Running(2), want="Running(2)")
  inspect(Build.Queued, want="Queued")
}

test "members nested in a list, a map and a struct" {
  inspect([ Build.Queued, Build.Running(1) ], want="[ Queued, Running(1) ]")
  inspect({ a: Build.Queued }, want="{ a: Queued }")
  inspect(Job{ name: "x", state: Build.Queued }, want="Job{ name: \"x\", state: Queued }")
  inspect(Job{ name: "Queued", state: Build.Queued }, want="Job{ name: \"Queued\", state: Queued }")
  inspect("Queued", want="\"Queued\"")
}

test "scalars, a piped value and nil" {
  inspect(1.5, want="1.5")
  inspect(90m, want="90m")
  inspect(true, want="true")
  inspect(nil, want="nil")
  "a" |> inspect(want="\"a\"")
}
"#;

fn tree() -> tempfile::TempDir {
    config_dir(&[
        ("daemon.afk", DAEMON),
        ("shared/commits.afk", COMMITS),
        ("shared/commits_test.afk", COMMITS_TEST),
    ])
}

/// The line of the first `needle` in `src`, from 1.
fn line_of(src: &str, needle: &str) -> usize {
    let at = src.find(needle).expect("the needle is in the source");
    src[..at].matches('\n').count() + 1
}

/// Loads the tree of `files` as `tests` says: what the load reported, how each test ended, and
/// the snapshots it recorded.
fn load(files: &[(&str, &str)], tests: Tests<'_>) -> (String, Vec<String>, Vec<Snap>) {
    let dir = config_dir(files);
    typecheck_snapshots(dir.path(), tests)
}

/// A one-file tree holding `src`.
fn one(src: &str, tests: Tests<'_>) -> (String, Vec<String>, Vec<Snap>) {
    load(&[("daemon.afk", src)], tests)
}

#[test]
fn a_value_that_is_its_want_passes() {
    let dir = tree();
    let (report, ran, snapshots) = typecheck_snapshots(dir.path(), Tests::Run(&[]));
    assert_eq!(report, "");
    assert_eq!(snapshots, []);
    let failed: Vec<&String> = ran.iter().filter(|line| !line.ends_with(": ok")).collect();
    assert_eq!(failed, Vec::<&String>::new(), "{ran:#?}");
    // The entry file's seven, the package's example and its test file's one.
    assert_eq!(ran.len(), 9, "{ran:#?}");
    assert!(
        ran.contains(&"shared own struct: ok".to_owned()),
        "{ran:#?}"
    );
    assert!(
        ran.contains(&"shared check_conventional_commit (commits.afk:10): ok".to_owned()),
        "{ran:#?}"
    );
}

#[test]
fn a_mismatch_fails_showing_both_texts_at_the_inspect() {
    let src = r#"Commit_Message :: struct {
  subject: str,
  body: str,
}

test "a list" {
  names := [ "a", "日本" ]
  inspect(names, want="[ \"a\", \"b\" ]")
}

test "a map" {
  inspect({ b: 2, a: 1 }, want="{ a: 1 }")
}

test "a struct" {
  inspect(Commit_Message{ subject: "x", body: "y" }, want="Commit_Message{ body: \"y\", subject: \"x\" }")
}

test "a string" {
  inspect("tab\there", want="\"tab here\"")
}
"#;
    let (report, ran, snapshots) = one(src, Tests::Run(&[]));
    assert_eq!(report, "");
    assert_eq!(snapshots, []);
    let at = |needle: &str| line_of(src, needle);
    assert_eq!(
        ran,
        [
            format!(
                "main a list: FAIL inspect got [ \"a\", \"日本\" ], want [ \"a\", \"b\" ] (daemon.afk:{})",
                at("inspect(names")
            ),
            format!(
                "main a map: FAIL inspect got {{ a: 1, b: 2 }}, want {{ a: 1 }} (daemon.afk:{})",
                at("inspect({ b: 2")
            ),
            format!(
                "main a struct: FAIL inspect got Commit_Message{{ subject: \"x\", body: \"y\" }}, want Commit_Message{{ body: \"y\", subject: \"x\" }} (daemon.afk:{})",
                at("inspect(Commit_Message")
            ),
            format!(
                "main a string: FAIL inspect got \"tab\\there\", want \"tab here\" (daemon.afk:{})",
                at("inspect(\"tab")
            ),
        ]
    );
}

#[test]
fn an_inspect_without_a_want_fails_and_says_how_to_write_it() {
    let src = "test \"no want\" {\n  inspect([ 1 ])\n  fail(\"not reached\")\n}\n\ntest \"nil want\" {\n  inspect(1, want=nil)\n}\n";
    let (report, ran, _) = one(src, Tests::Run(&[]));
    assert_eq!(report, "");
    let reason = "inspect has no want yet, run afkd test --update";
    assert_eq!(
        ran,
        [
            format!("main no want: FAIL {reason} (daemon.afk:2)"),
            format!("main nil want: FAIL {reason} (daemon.afk:7)"),
        ]
    );
}

#[test]
fn update_records_a_missing_and_a_changed_want_and_the_tests_pass() {
    let src = r#"test "missing" {
  inspect([ 1, 2 ])
}

test "changed" {
  inspect("new", want="\"old\"")
}

test "unchanged" {
  inspect(3, want="3")
}

test "piped" {
  [ "日本" ] |> inspect()
}
"#;
    let (report, ran, snapshots) = one(src, Tests::Update(&[]));
    assert_eq!(report, "");
    assert_eq!(
        ran,
        [
            "main missing: ok",
            "main changed: ok",
            "main unchanged: ok",
            "main piped: ok",
        ]
    );
    assert_eq!(
        snapshots,
        [
            ("daemon.afk".to_owned(), 2, None, "[ 1, 2 ]".to_owned()),
            (
                "daemon.afk".to_owned(),
                6,
                Some("\"\\\"old\\\"\"".to_owned()),
                "\"new\"".to_owned()
            ),
            ("daemon.afk".to_owned(), 14, None, "[ \"日本\" ]".to_owned()),
        ]
    );
}

#[test]
fn a_test_that_fails_after_an_inspect_records_nothing() {
    let src = r#"test "fails after" {
  inspect([ 1 ])
  fail("on purpose")
}

test "stops stuck" {
  inspect([ 2 ])
  zero := 0
  _ = 1 / zero
}

test "passes" {
  inspect([ 3 ])
}
"#;
    let (report, ran, snapshots) = one(src, Tests::Update(&[]));
    assert_eq!(report, "");
    assert_eq!(ran.len(), 3, "{ran:?}");
    assert!(
        ran[0].starts_with("main fails after: FAIL on purpose"),
        "{ran:?}"
    );
    assert!(ran[1].starts_with("main stops stuck: FAIL "), "{ran:?}");
    assert_eq!(ran[2], "main passes: ok");
    assert_eq!(
        snapshots,
        [("daemon.afk".to_owned(), 13, None, "[ 3 ]".to_owned())]
    );
}

#[test]
fn a_site_reached_twice_writes_what_it_wrote_the_first_time() {
    let src = "test \"twice\" {\n  for i in 0..<3 {\n    inspect(i)\n  }\n}\n\ntest \"same\" {\n  for _i in 0..<3 {\n    inspect(\"x\")\n  }\n}\n\ntest \"wanted\" {\n  for i in 0..<2 {\n    inspect(i, want=\"0\")\n  }\n}\n";
    let (report, ran, snapshots) = one(src, Tests::Update(&[]));
    assert_eq!(report, "");
    assert_eq!(
        ran,
        [
            "main twice: FAIL inspect got 1, want 0 (daemon.afk:3)",
            "main same: ok",
            "main wanted: FAIL inspect got 1, want 0 (daemon.afk:15)",
        ]
    );
    assert_eq!(
        snapshots,
        [("daemon.afk".to_owned(), 9, None, "\"x\"".to_owned())]
    );
    let (_, ran, _) = one(src, Tests::Run(&[]));
    assert_eq!(
        ran[2],
        "main wanted: FAIL inspect got 1, want 0 (daemon.afk:15)"
    );
}

#[test]
fn a_struct_is_written_by_the_name_its_tests_package_writes_it() {
    let files = [
        ("daemon.afk", "import \"shared\"\n\ntest \"t\" {\n  inspect(shared.make(), want=\"shared.Commit_Message{ subject: \\\"s\\\", body: \\\"b\\\" }\")\n}\n"),
        (
            "shared/commits.afk",
            "Commit_Message :: struct {\n  subject: str,\n  body: str,\n}\n\nmake :: proc() -> Commit_Message {\n  return Commit_Message{ body: \"b\", subject: \"s\" }\n}\n",
        ),
        (
            "shared/commits_test.afk",
            "test \"own\" {\n  inspect(make(), want=\"Commit_Message{ subject: \\\"s\\\", body: \\\"b\\\" }\")\n}\n",
        ),
    ];
    let (report, ran, _) = load(&files, Tests::Run(&[]));
    assert_eq!(report, "");
    assert_eq!(ran, ["main t: ok", "shared own: ok"]);
}

#[test]
fn an_example_that_passes_is_a_test_named_for_its_declaration_and_line() {
    let files = [
        ("daemon.afk", "import \"shared\"\n"),
        ("shared/commits.afk", COMMITS),
    ];
    let (report, ran, _) = load(&files, Tests::Run(&[]));
    assert_eq!(report, "");
    assert_eq!(
        ran,
        ["shared check_conventional_commit (commits.afk:10): ok"]
    );
    assert_eq!(line_of(COMMITS, "/// ```afk test"), 10);
}

#[test]
fn an_example_that_fails_fails_at_its_own_comment_line() {
    let commits = COMMITS.replace("fix: x", "no colon");
    let files = [
        ("daemon.afk", "import \"shared\"\n"),
        ("shared/commits.afk", &commits),
    ];
    let (report, ran, _) = load(&files, Tests::Run(&[]));
    assert_eq!(report, "");
    let at = line_of(&commits, "/// inspect(");
    assert_eq!(
        ran,
        [format!(
            "shared check_conventional_commit (commits.afk:10): FAIL inspect got false, want true (shared/commits.afk:{at})"
        )]
    );
}

#[test]
fn an_example_without_a_want_is_recorded_under_update_at_its_comment_line() {
    let commits = COMMITS.replace(", want=\"true\"", "");
    let files = [
        ("daemon.afk", "import \"shared\"\n"),
        ("shared/commits.afk", &commits),
    ];
    let (report, ran, snapshots) = load(&files, Tests::Update(&[]));
    assert_eq!(report, "");
    assert_eq!(
        ran,
        ["shared check_conventional_commit (commits.afk:10): ok"]
    );
    let at = line_of(&commits, "/// inspect(");
    assert_eq!(
        snapshots,
        [("shared/commits.afk".to_owned(), at, None, "true".to_owned())]
    );
}

#[test]
fn an_example_sees_what_a_test_file_declares() {
    let commits = COMMITS.replace(
        "check_conventional_commit(\"fix: x\")",
        "check_conventional_commit(SAMPLE)",
    );
    let files = [
        ("daemon.afk", "import \"shared\"\n"),
        ("shared/commits.afk", &commits),
        ("shared/commits_test.afk", COMMITS_TEST),
    ];
    let (report, ran, _) = load(&files, Tests::Run(&[]));
    assert_eq!(report, "");
    assert!(
        ran.contains(&"shared check_conventional_commit (commits.afk:10): ok".to_owned()),
        "{ran:?}"
    );
}

#[test]
fn a_syntax_error_in_an_example_lands_in_the_comment() {
    let commits = COMMITS.replace(
        "/// inspect(check_conventional_commit(\"fix: x\"), want=\"true\")",
        "/// x := [ 1,\n/// inspect(x, want=\"true\")",
    );
    let files = [
        ("daemon.afk", "import \"shared\"\n"),
        ("shared/commits.afk", &commits),
    ];
    let dir = config_dir(&files);
    let (report, ran) = typecheck_tests(dir.path(), Tests::Run(&[]));
    let at = line_of(&commits, "/// x := [ 1,");
    assert!(
        report.starts_with(&format!("shared/commits.afk:{at}:")),
        "{report}"
    );
    assert!(report.contains(": error: "), "{report}");
    assert_eq!(
        ran,
        Vec::<String>::new(),
        "a load with an error runs nothing"
    );
}

#[test]
fn a_load_that_skips_tests_has_no_examples() {
    // The example would be a syntax error if it were read.
    let commits = COMMITS.replace(
        "/// inspect(check_conventional_commit(\"fix: x\"), want=\"true\")",
        "/// x := [ 1,",
    );
    let files = [
        ("daemon.afk", "import \"shared\"\n"),
        ("shared/commits.afk", &commits),
    ];
    let dir = config_dir(&files);
    let (report, ran) = typecheck_tests(dir.path(), Tests::Skip);
    assert_eq!(report, "");
    assert_eq!(ran, Vec::<String>::new());
}

#[test]
fn an_example_open_at_the_end_of_its_comment_closes_there() {
    let src = "import \"std:str\"\n\n/// Counts.\n///\n/// ```afk test\n/// inspect(str.lower(\"AB\"), want=\"\\\"ab\\\"\")\ncount :: proc() {\n}\n";
    let (report, ran, _) = one(src, Tests::Run(&[]));
    assert_eq!(report, "");
    assert_eq!(ran, ["main count (daemon.afk:5): ok"]);
}

#[test]
fn a_block_of_another_kind_in_a_description_is_no_test() {
    let src = "/// Counts.\n///\n/// ```afk\n/// inspect(1)\n/// ```\ncount :: proc() {\n}\n";
    let (report, ran, _) = one(src, Tests::Run(&[]));
    assert_eq!(report, "");
    assert_eq!(ran, Vec::<String>::new());
}

#[test]
fn inspect_in_a_test_files_proc_is_only_for_tests() {
    let files = [
        ("daemon.afk", "import \"shared\"\n"),
        ("shared/commits.afk", "fine :: proc() {\n}\n"),
        (
            "shared/commits_test.afk",
            "helper :: proc() {\n  inspect(1)\n}\n\ntest \"t\" {\n  helper()\n}\n",
        ),
    ];
    let dir = config_dir(&files);
    let (report, ran) = typecheck_tests(dir.path(), Tests::Check);
    assert!(
        report.contains(
            "shared/commits_test.afk:2:3: error: inspect is only for tests\n  inspect(1)\n  ^^^^^^^\n  hint: call inspect in a test block\n"
        ),
        "{report}"
    );
    assert_eq!(report.matches(": error: ").count(), 1, "{report}");
    assert_eq!(ran, Vec::<String>::new());
}
