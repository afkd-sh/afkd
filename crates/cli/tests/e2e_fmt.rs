//! End-to-end **`afkd fmt`** tests: the real binary formatting real files, directories and
//! stdin, observed through what it writes to disk, its two streams and its exit code.
//!
//! Every expected text is the printer's own output (`afkd_lang::format`) over
//! the same input, so these pin the command — which files it picks, which printer, what it
//! writes and prints — rather than restating the style. To keep the printer from being the only
//! judge, each fixture is also checked to need formatting at all, and one hand-written line of
//! the canonical text (the joined `env` map) is asserted outright. A test that pins one rule of
//! the style through the binary, comments inside an empty list, writes its whole text by hand.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use crate::common::*;

/// A package file the printer changes in three ways at once: misaligned trailing comments, a
/// `;`-joined pair of settings it splits, and a multi-line `env` map it joins. Wide glyphs and
/// an emoji sit in strings and comments alike, ahead of the columns being aligned, and the slot
/// holds a `$` line and a multi-line backtick string the printer must leave alone.
const MESSY: &str = r#"// 夜間ビルド — the nightly build for 媒体 ✓
BRANCH :: "main" // the branch 🚀 to build
RETRIES :: 3    // tries before giving up

nightly :: agent(claude) {
  timeout 30m
  model "sonnet"; permission_mode Accept_Edits
}

build :: service(interval) {
  every 1h

  work_dir "/srv/媒体"
  jail unconfined
  env {
    DEPLOY_ENV: "staging",
    LABEL:      "媒体 ✓ ingest",
  }

  on_run proc(run: afkd.Run) {
    $ ./scripts/build.sh #{BRANCH}
    _ = ask nightly(`
      Fix the build on #{BRANCH} 🚀.
      Keep the change minimal.
    `
    )
  }
}
"#;

/// The line [`MESSY`]'s `env` map becomes, written out by hand.
const JOINED_ENV: &str = "  env      { DEPLOY_ENV: \"staging\", LABEL: \"媒体 ✓ ingest\" }\n";

/// A plugin's config file the printer changes: its trailing comments are out of column. It is
/// not a package — `token "…"` has no `::` — so it only formats when `fmt` picks the settings
/// printer for it.
const MESSY_SETTINGS: &str = r#"// 夜間 web UI settings ✓
token "pa55 ✓ 媒体"
panels {
  board {
    origins   [ "https://ウェブ.example", "https://b.example" ]    // who may embed it
    limit [ 50 ]  // cards shown
  }
}
"#;

/// A file that does not parse: a list left open, with a wide-glyph line above the error so its
/// caret line has to measure in cells.
const BROKEN: &str = "// 媒体 ✓ 夜間ビルド\nTOOLS :: [ \"Bash\",\nA :: 1\n";

/// [`MESSY_SETTINGS`] as `afkd fmt` must write it, checked to differ and to be a fixed point.
fn canonical_settings() -> String {
    let out = afkd_lang::format_settings(MESSY_SETTINGS, afkd_app::agents())
        .expect("MESSY_SETTINGS formats");
    assert_ne!(out, MESSY_SETTINGS, "the fixture is out of style");
    assert_eq!(
        afkd_lang::format_settings(&out, afkd_app::agents()).as_deref(),
        Ok(out.as_str()),
        "a fixed point"
    );
    out
}

/// [`MESSY`] as `afkd fmt` must write it, checked to differ and to be a fixed point.
fn canonical() -> String {
    let out = afkd_lang::format(MESSY, afkd_app::agents()).expect("MESSY formats");
    assert_ne!(out, MESSY, "the fixture must need formatting");
    assert_eq!(
        afkd_lang::format(&out, afkd_app::agents()).as_ref(),
        Ok(&out),
        "a fixed point"
    );
    assert!(out.contains(JOINED_ENV), "{out}");
    out
}

/// Runs `afkd` in `dir` and collects `(exit code, stdout, stderr)`.
fn afkd(dir: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let output = run_subcommand_args(dir, args);
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Runs `afkd fmt <args>` in `dir` with `input` on stdin.
fn afkd_stdin(dir: &Path, args: &[&str], input: &str) -> (Option<i32>, String, String) {
    let mut cmd = Command::new(bin_path());
    let mut child = clear_layout_env(&mut cmd)
        .current_dir(dir)
        .env("HOME", dir)
        .arg("fmt")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn afkd fmt");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(input.as_bytes())
        .expect("write stdin");
    let output = child.wait_with_output().expect("wait for afkd fmt");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Writes `body` to `root/rel`, creating its directories.
fn write(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().expect("has parent")).expect("mkdir");
    fs::write(path, body).expect("write fixture");
}

fn read(root: &Path, rel: &str) -> String {
    fs::read_to_string(root.join(rel)).expect("read fixture")
}

/// The directory the `--check` test walks: package files at two depths, and everything the walk
/// must leave alone — a `plugins/` tree holding a settings file, a dot directory, a dot file, a
/// file of another extension and a symlink to a directory already walked.
fn messy_tree(root: &Path) {
    write(root, "d/a.afk", MESSY);
    write(root, "d/sub/b.afk", MESSY);
    write(root, "d/plugins/@s/n.afk", MESSY_SETTINGS);
    write(root, "d/.hidden/c.afk", MESSY);
    write(root, "d/.d.afk", MESSY);
    write(root, "d/notes.txt", MESSY);
    std::os::unix::fs::symlink(root.join("d/sub"), root.join("d/link")).expect("dir symlink");
}

#[test]
fn formats_named_files_in_place_and_lists_only_the_changed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let canonical = canonical();
    write(root, "messy.afk", MESSY);
    write(root, "clean.afk", &canonical);
    // An mtime far in the past, so a rewrite of the same bytes would still show.
    let old = SystemTime::now() - Duration::from_hours(24);
    fs::File::options()
        .write(true)
        .open(root.join("clean.afk"))
        .and_then(|file| file.set_modified(old))
        .expect("backdate clean.afk");

    let (code, out, err) = afkd(root, &["fmt", "messy.afk", "clean.afk"]);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(0), "messy.afk\n", "")
    );
    assert_eq!(read(root, "messy.afk"), canonical);
    assert_eq!(read(root, "clean.afk"), canonical);
    let mtime = fs::metadata(root.join("clean.afk"))
        .and_then(|meta| meta.modified())
        .expect("mtime");
    assert_eq!(mtime, old, "an already-formatted file was written");

    // A second pass has nothing to do.
    let (code, out, err) = afkd(root, &["fmt", "messy.afk", "clean.afk"]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));

    // A path that does not exist faults by name, and the files beside it are still formatted.
    write(root, "messy.afk", MESSY);
    let (code, out, err) = afkd(root, &["fmt", "missing.afk", "messy.afk"]);
    assert_eq!(code, Some(1), "stderr=\n{err}");
    assert_eq!(out, "messy.afk\n");
    assert!(
        err.starts_with("afkd fmt: missing.afk: No such file or directory"),
        "{err}"
    );
    assert_eq!(read(root, "messy.afk"), canonical);
}

#[test]
fn a_test_file_formats_as_any_afk_file_does() {
    // `commits_test.afk` beside `commits.afk` holds test blocks (§3.8), which the walk picks
    // up as it does every `.afk` file, and the printer writes by its own rules.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    // A test file may hold no settings body, so its struct literal constant stays a literal.
    let commits = "Commit :: struct { subject: str, body: str }\n\ncheck_commit :: proc(message: str) -> bool {\n  message != \"\"\n}\n";
    let fixture = "FIXTURE :: Commit{ subject: \"fix: 日本\", body: \"\" }\n\n";
    let messy = format!("{fixture}// 検査\ntest   \"rejects a full stop 日本\"   {{\n\n  _ = check_commit(\"fix: 日本.\")    // ✓\n\n\n  _ = check_commit(FIXTURE.subject)\n}}\n");
    let canonical = format!("{fixture}// 検査\ntest \"rejects a full stop 日本\" {{\n  _ = check_commit(\"fix: 日本.\") // ✓\n\n  _ = check_commit(FIXTURE.subject)\n}}\n");
    let daemon = "import \"afkd\"\nimport \"svc:manual\"\nimport \"shared\"\n\nsite :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    if shared.check_commit(\"x\") {\n      $ echo ok\n    }\n  }\n}\n";
    write(root, "shared/commits.afk", commits);
    write(root, "shared/commits_test.afk", &messy);
    write(root, "daemon.afk", daemon);

    let (code, out, err) = afkd(root, &["fmt", "--check", "shared"]);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(1), "shared/commits_test.afk\n", "")
    );
    let (code, out, err) = afkd(root, &["fmt", "shared"]);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(0), "shared/commits_test.afk\n", "")
    );
    let formatted = read(root, "shared/commits_test.afk");
    assert_eq!(formatted, canonical);
    assert!(formatted.contains(fixture.trim_end()), "{formatted}");
    assert_eq!(read(root, "shared/commits.afk"), commits);

    // The literal is no finding of the rule, and the tree still validates.
    let (_, _, err) = afkd(root, &["lint", "daemon.afk"]);
    assert!(!err.contains("struct-constant-body"), "{err}");
    let (code, out, err) = afkd(root, &["validate", "daemon.afk"]);
    assert_eq!(code, Some(0), "stdout=\n{out}stderr=\n{err}");
}

/// A config whose one constant is a struct literal holding a nested literal, a list, a map and
/// an `fn.partial` call, with comments in and around it.
const LITERAL_CONSTANT: &str = r#"import "afkd"
import "std:fn"
import "std:int"
import "svc:manual"

Remote :: struct { name: str, url: str }

Team :: struct {
  key: str,
  remote: Remote,
  labels: list[str],
  limits: map[str, int],
  hook: proc(x: int) -> int,
}

scale :: proc(x: int, ~by: int) -> int {
  x * by
}

// The ingest team 日本.
DEV_TEAM :: Team{
  key: "DEV", // the key
  remote: Remote{ name: "origin", url: "git@example.com:ing.git" },
  labels: [ "基盤", "夜間" ],
  limits: { small: 1, "wide key": 2 },
  hook: fn.partial(scale, by=4),
  // done
}

site :: service(manual) {
  on_run proc(_run: afkd.Run) {
    $ echo #{DEV_TEAM.key} #{int.to_str(DEV_TEAM.hook(2))}
  }
}
"#;

/// [`LITERAL_CONSTANT`]'s constant as `afkd fmt` must write it, by hand.
const LITERAL_CONSTANT_BODY: &str = r#"// The ingest team 日本.
DEV_TEAM :: Team {
  key    "DEV" // the key
  remote Remote{ name: "origin", url: "git@example.com:ing.git" }
  labels "基盤", "夜間"
  limits { small: 1, "wide key": 2 }
  hook   fn.partial(scale, by=4)
  // done
}
"#;

#[test]
fn a_struct_literal_constant_is_rewritten_as_a_body_that_lints_clean_and_validates() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write(root, "daemon.afk", LITERAL_CONSTANT);

    // Before: the lint asks for the body, and the file still loads.
    let (code, _, err) = afkd(root, &["lint", "daemon.afk"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(
        err.contains(
            "daemon.afk:21:1: warning: struct-constant-body: write DEV_TEAM as a settings body"
        ),
        "{err}"
    );
    let (code, out, err) = afkd(root, &["fmt", "--check", "daemon.afk"]);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(1), "daemon.afk\n", "")
    );

    let (code, out, err) = afkd(root, &["fmt", "daemon.afk"]);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(0), "daemon.afk\n", "")
    );
    let formatted = read(root, "daemon.afk");
    let literal = LITERAL_CONSTANT.find("// The ingest").expect("the comment")
        ..LITERAL_CONSTANT.find("\nsite ::").expect("the service");
    let mut expected = LITERAL_CONSTANT.to_owned();
    expected.replace_range(literal, LITERAL_CONSTANT_BODY);
    assert_eq!(formatted, expected);

    // After: nothing left to format, no finding of the rule, and the config validates.
    let (code, out, err) = afkd(root, &["fmt", "--check", "daemon.afk"]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));
    let (_, _, err) = afkd(root, &["lint", "daemon.afk"]);
    assert!(!err.contains("struct-constant-body"), "{err}");
    let (code, out, err) = afkd(root, &["validate", "daemon.afk"]);
    assert_eq!(code, Some(0), "stdout=\n{out}stderr=\n{err}");
}

/// A config with two returns `afkd fmt` takes out: a block arm's of a tail `match`, and the
/// bare one that ends a proc returning nothing, with a comment on its line.
const NEEDLESS_RETURNS: &str = r#"import "afkd"
import "std:int"
import "svc:manual"

parse_port :: proc(s: str) -> result[int, str] {
  Ok(len(s))
}

port :: proc(s: str) -> int {
  match parse_port(s) {
    Ok(v) => v
    Err(e) => {
      note(e)
      return -1
    }
  }
}

note :: proc(lane: str) {
  $ echo "レーン #{lane}"
  return // 済み
}

site :: service(manual) {
  on_run proc(_run: afkd.Run) {
    n := port("80")
    $ echo "ポート #{int.to_str(n)}"
  }
}
"#;

/// [`NEEDLESS_RETURNS`] as `afkd fmt` must write it, by hand: the value alone, and the comment
/// on a line of its own.
const NEEDLESS_RETURNS_TAKEN_OUT: &str = r#"import "afkd"
import "std:int"
import "svc:manual"

parse_port :: proc(s: str) -> result[int, str] {
  Ok(len(s))
}

port :: proc(s: str) -> int {
  match parse_port(s) {
    Ok(v) => v
    Err(e) => {
      note(e)
      -1
    }
  }
}

note :: proc(lane: str) {
  $ echo "レーン #{lane}"
  // 済み
}

site :: service(manual) {
  on_run proc(_run: afkd.Run) {
    n := port("80")
    $ echo "ポート #{int.to_str(n)}"
  }
}
"#;

#[test]
fn a_needless_return_is_flagged_taken_out_by_fmt_and_the_config_validates() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write(root, "daemon.afk", NEEDLESS_RETURNS);

    // Before: the lint finds both returns, and the file still loads.
    let (code, _, err) = afkd(root, &["lint", "daemon.afk"]);
    assert_eq!(code, Some(1), "{err}");
    for headline in [
        "daemon.afk:14:7: warning: needless-return: this return is the body's last value; write \
         the value alone",
        "daemon.afk:21:3: warning: needless-return: this return is the body's last value; write \
         the value alone",
    ] {
        assert!(err.contains(headline), "{err}");
    }
    let (code, out, err) = afkd(root, &["fmt", "--check", "daemon.afk"]);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(1), "daemon.afk\n", "")
    );

    let (code, out, err) = afkd(root, &["fmt", "daemon.afk"]);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(0), "daemon.afk\n", "")
    );
    assert_eq!(read(root, "daemon.afk"), NEEDLESS_RETURNS_TAKEN_OUT);

    // After: nothing left to format, no finding of the rule, and the config validates.
    let (code, out, err) = afkd(root, &["fmt", "--check", "daemon.afk"]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));
    let (_, _, err) = afkd(root, &["lint", "daemon.afk"]);
    assert!(!err.contains("needless-return"), "{err}");
    let (code, out, err) = afkd(root, &["validate", "daemon.afk"]);
    assert_eq!(code, Some(0), "stdout=\n{out}stderr=\n{err}");
}

/// The entry file of a tree whose literals only some of the structs' declarations place: a
/// generic `Box` of the package and of `team`, and a plain `Team` of each.
const TREE_DAEMON: &str = r#"import "afkd"
import "std:int"
import "svc:manual"

import "team"

G :: Box{ value: 7 }

H :: team.Box{ value: 7 }

DEV :: Team{ key: "DEV" }

OPS :: team.Team{ key: "OPS" }

site :: service(manual) {
  on_run proc(_run: afkd.Run) {
    $ echo #{int.to_str(G.value)} #{int.to_str(H.value)} #{DEV.key} #{OPS.key}
  }
}
"#;

/// The structs of the entry file's package, a generic alias and a literal through it.
const TREE_TYPES: &str = r"Box[T] :: struct {
  value: T,
}

Team :: struct {
  key: str,
}

Slot[T] :: Box[T]

S :: Slot{ value: 1 }
";

/// Package `team`: its own generic `Box` and plain `Team`.
const TREE_TEAM: &str = r"Box[T] :: struct {
  value: T,
}

Team :: struct {
  key: str,
}
";

#[test]
fn a_file_argument_rewrites_only_the_literals_the_trees_declarations_place() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write(root, "daemon.afk", TREE_DAEMON);
    write(root, "types.afk", TREE_TYPES);
    write(root, "team/team.afk", TREE_TEAM);

    // The lint asks for the two bodies a load reads, and not for a generic struct's literal.
    let (_, _, err) = afkd(root, &["lint", "daemon.afk"]);
    let asked: Vec<&str> = err
        .lines()
        .filter(|line| line.contains("struct-constant-body"))
        .collect();
    assert_eq!(asked.len(), 2, "{err}");
    assert!(asked[0].contains("write DEV as a settings body"), "{err}");
    assert!(asked[1].contains("write OPS as a settings body"), "{err}");

    let (code, out, err) = afkd(root, &["fmt", "daemon.afk"]);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(0), "daemon.afk\n", "")
    );
    let expected = TREE_DAEMON
        .replace("DEV :: Team{ key: \"DEV\" }", "DEV :: Team { key \"DEV\" }")
        .replace(
            "OPS :: team.Team{ key: \"OPS\" }",
            "OPS :: team.Team { key \"OPS\" }",
        );
    assert_eq!(read(root, "daemon.afk"), expected);
    assert_eq!(read(root, "types.afk"), TREE_TYPES);
    assert_eq!(read(root, "team/team.afk"), TREE_TEAM);

    // The rewritten tree validates, formats to itself and no longer draws the rule.
    let (code, out, err) = afkd(root, &["validate", "daemon.afk"]);
    assert_eq!(code, Some(0), "stdout=\n{out}stderr=\n{err}");
    for args in [
        &["fmt", "--check", "daemon.afk"][..],
        &["fmt", "--check"][..],
    ] {
        let (code, out, err) = afkd(root, args);
        assert_eq!(
            (code, out.as_str(), err.as_str()),
            (Some(0), "", ""),
            "{args:?}"
        );
    }
    let (_, _, err) = afkd(root, &["lint", "daemon.afk"]);
    assert!(!err.contains("struct-constant-body"), "{err}");

    // Standard input is read alone: it declares no struct, so all four literals stay.
    let (code, out, err) = afkd_stdin(root, &["-"], TREE_DAEMON);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(0), TREE_DAEMON, "")
    );
}

#[test]
fn check_lists_what_would_change_exits_1_and_writes_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    messy_tree(root);
    write(root, "d/clean.afk", &canonical());

    // `--check` is position-free: both spellings are the same invocation.
    for args in [&["fmt", "--check", "d"][..], &["fmt", "d", "--check"]] {
        let (code, out, err) = afkd(root, args);
        assert_eq!(code, Some(1), "{args:?}; stderr=\n{err}");
        assert_eq!(out, "d/a.afk\nd/sub/b.afk\n", "{args:?}");
        assert_eq!(err, "", "{args:?}");
    }
    assert_eq!(read(root, "d/a.afk"), MESSY);
    assert_eq!(read(root, "d/sub/b.afk"), MESSY);
    assert_eq!(read(root, "d/plugins/@s/n.afk"), MESSY_SETTINGS);
}

#[test]
fn fmt_formats_a_named_plugin_config_file_with_the_settings_printer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write(root, "plugins/@s/n.afk", MESSY_SETTINGS);
    let (code, out, err) = afkd(root, &["fmt", "plugins/@s/n.afk"]);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(0), "plugins/@s/n.afk\n", "")
    );
    assert_eq!(read(root, "plugins/@s/n.afk"), canonical_settings());

    // The same text beside the entry file is a file of package main, whatever its name: the
    // package printer refuses it, and the file stays as written.
    write(root, "client.afk", MESSY_SETTINGS);
    let (code, out, err) = afkd(root, &["fmt", "client.afk"]);
    assert_eq!((code, out.as_str()), (Some(1), ""), "stderr=\n{err}");
    assert!(err.starts_with("client.afk:"), "{err}");
    assert_eq!(read(root, "client.afk"), MESSY_SETTINGS);
}

#[test]
fn stdin_formats_to_stdout() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let canonical = canonical();

    let (code, out, err) = afkd_stdin(root, &["-"], MESSY);
    assert_eq!((code, err.as_str()), (Some(0), ""));
    assert_eq!(out, canonical);
    // Canonical input comes back unchanged, so an editor can always take the output.
    let (code, out, _) = afkd_stdin(root, &["-"], &canonical);
    assert_eq!((code, out.as_str()), (Some(0), canonical.as_str()));

    // `--check -` writes no text: it names stdin when it would change.
    let (code, out, err) = afkd_stdin(root, &["--check", "-"], MESSY);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(1), "<stdin>\n", "")
    );
    let (code, out, err) = afkd_stdin(root, &["--check", "-"], &canonical);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));

    // Broken input: the diagnostics name `<stdin>`, and nothing reaches stdout.
    let (code, out, err) = afkd_stdin(root, &["-"], BROKEN);
    assert_eq!((code, out.as_str()), (Some(1), ""));
    assert!(err.starts_with("<stdin>:3:3: error: "), "{err}");
}

#[test]
fn stdin_keeps_a_files_description_at_the_top_with_one_blank_line_after_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let messy =
        "/// Daily jobs, 日本 ✓.\n/// A second line of text here.\n\n\n\nimport \"svc:daily\"\n\nA :: 1\n";
    let canonical =
        "/// Daily jobs, 日本 ✓.\n/// A second line of text here.\n\nimport \"svc:daily\"\n\nA :: 1\n";
    let (code, out, err) = afkd_stdin(root, &["-"], messy);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), canonical, ""));
    let (code, out, err) = afkd_stdin(root, &["-"], canonical);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), canonical, ""));
}

#[test]
fn stdin_lays_the_imports_out_in_sections() {
    // Written by hand: the std packages with `afkd` first, the plugins, then the config's
    // own packages, a blank line between sections and none inside one.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let before = "import \"shop_fsm\"\nimport \"std:git\"\n\nimport \"@afkd/linear\"\nimport \"afkd\"\nimport \"ai:claude\"\nimport \"std:env\"\n\nA :: 1\n";
    let after = "import \"afkd\"\nimport \"ai:claude\"\nimport \"std:env\"\nimport \"std:git\"\n\nimport \"@afkd/linear\"\n\nimport \"shop_fsm\"\n\nA :: 1\n";

    let (code, out, err) = afkd_stdin(root, &["-"], before);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), after, ""));

    let (code, out, err) = afkd_stdin(root, &["--check", "-"], before);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(1), "<stdin>\n", "")
    );
    let (code, out, err) = afkd_stdin(root, &["--check", "-"], after);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));
}

#[test]
fn stdin_keeps_a_short_pipe_chain_on_one_line_and_breaks_a_long_one() {
    // Written by hand, so the printer is not the judge of its own output: one space each side
    // of `|>`, a short chain joined onto one line, and a long one broken before each `|>`, a
    // step a line one level in, the wide glyphs counting two columns each.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let messy = "go :: proc(text: str) {\n  n := text|>str.trim\n    |>len\n  \
                 parts := text |> str.trim |> str.split(\"、日本語の区切り文字、\") |> list.sort |> list.unique |> list.slice(0, 10) |> str.join(\"・\")\n}\n";
    let canonical = "go :: proc(text: str) {\n  n := text |> str.trim |> len\n  \
                     parts := text\n    |> str.trim\n    |> str.split(\"、日本語の区切り文字、\")\n    \
                     |> list.sort\n    |> list.unique\n    |> list.slice(0, 10)\n    |> str.join(\"・\")\n}\n";
    let (code, out, err) = afkd_stdin(root, &["-"], messy);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), canonical, ""));
    let (code, out, err) = afkd_stdin(root, &["--check", "-"], canonical);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));
}

#[test]
fn stdin_keeps_an_arm_value_on_the_line_after_its_arrow() {
    // Written by hand, so the printer is not the judge of its own output: a value the
    // author put on the line after an arm's `=>` stays there, one step past the pattern, a
    // block under it lined up, and is never joined to the `=>`; a same-line arm stays put.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let messy =
        "go :: proc(n: int) -> str? {\n  card: str? = match cards(n) {\n  Ok(c) =>\n            \
                 if len(c)>0 {\n      c[0]\n        } else {\n   nil\n    }\n  \
                 Err(e) =>   fail(\"取得できません: #{e}\")\n  }\n  card\n}\n";
    let canonical =
        "go :: proc(n: int) -> str? {\n  card: str? = match cards(n) {\n    Ok(c) =>\n      \
                     if len(c) > 0 {\n        c[0]\n      } else {\n        nil\n      }\n    \
                     Err(e) => fail(\"取得できません: #{e}\")\n  }\n  card\n}\n";
    let (code, out, err) = afkd_stdin(root, &["-"], messy);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), canonical, ""));
    let (code, out, err) = afkd_stdin(root, &["--check", "-"], canonical);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));
}

#[test]
fn stdin_keeps_a_bare_return_list_on_a_proc_an_alias_and_an_inline_proc() {
    // Written by hand: the return types of a proc declaration, of a proc type alias and of an
    // inline proc held in a local are a bare list, `-> int, str`, which `afkd fmt` spaces after
    // each comma and never wraps in parentheses.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let messy = "Pair_Source :: proc()->int,str\n\n\
                 convert_all_webms_to_mp4 :: proc(root: str)->int,list[str],Pair_Source {\n  \
                 split:=proc(n: str)->int,str {\n    return len(n),n\n  }\n  \
                 _ = split(root)\n  return 0,[ root ],Pair_Source\n}\n";
    let canonical = "Pair_Source :: proc() -> int, str\n\n\
                     convert_all_webms_to_mp4 :: proc(root: str) -> int, list[str], Pair_Source {\n  \
                     split := proc(n: str) -> int, str {\n    return len(n), n\n  }\n  \
                     _ = split(root)\n  return 0, [root], Pair_Source\n}\n";
    let (code, out, err) = afkd_stdin(root, &["-"], messy);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), canonical, ""));
    let (code, out, err) = afkd_stdin(root, &["--check", "-"], canonical);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));
}

#[test]
fn fmt_writes_an_empty_block_and_map_as_empty_braces() {
    // Written by hand: `{ }` in a match arm, an `if` and a map is out of style, and `afkd
    // fmt` writes `{}` in its place, which `--check` then accepts.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let spaced = "go :: proc(r: result[int, str]) {\n  match r {\n    Ok(_) => { }\n    Err(_) => return\n  }\n  if r == r { } else {\n    return\n  }\n  counts: map[str, int] = { }\n}\n";
    let tight = "go :: proc(r: result[int, str]) {\n  match r {\n    Ok(_) => {}\n    Err(_) => return\n  }\n  if r == r {} else {\n    return\n  }\n  counts: map[str, int] = {}\n}\n";
    write(root, "d/empty.afk", spaced);
    let (code, out, err) = afkd(root, &["fmt", "--check", "d/empty.afk"]);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(1), "d/empty.afk\n", "")
    );
    assert_eq!(read(root, "d/empty.afk"), spaced);
    let (code, out, err) = afkd(root, &["fmt", "d/empty.afk"]);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(0), "d/empty.afk\n", "")
    );
    assert_eq!(read(root, "d/empty.afk"), tight);
    let (code, out, err) = afkd(root, &["fmt", "--check", "d/empty.afk"]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));
}

#[test]
fn fmt_writes_a_list_literal_with_no_space_inside_its_brackets() {
    // Written by hand: a one-line list is `["a", "b"]` and an empty one `[]`, however the
    // author spaced them; a list too long for a line stays one item a line with a trailing comma.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let long = [
        "\"Review the tree and write review.ok to the scratch dir\"",
        "\"then stop and say why if one of the checks does not pass\"",
    ];
    let broken = format!("LONG :: [\n  {},\n  {},\n]\n", long[0], long[1]);
    let spaced =
        format!("SPACED :: [ \"a\", \"b\" ]\nEMPTY :: [ ]\nONE :: [\"a\"]\nNONE :: []\n{broken}");
    let tight = format!(
        "SPACED :: [\"a\", \"b\"]\nEMPTY  :: []\nONE    :: [\"a\"]\nNONE   :: []\n{broken}"
    );
    write(root, "d/lists.afk", &spaced);
    let (code, out, err) = afkd(root, &["fmt", "--check", "d/lists.afk"]);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(1), "d/lists.afk\n", "")
    );
    assert_eq!(read(root, "d/lists.afk"), spaced);
    let (code, out, err) = afkd(root, &["fmt", "d/lists.afk"]);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(0), "d/lists.afk\n", "")
    );
    assert_eq!(read(root, "d/lists.afk"), tight);
    let (code, out, err) = afkd(root, &["fmt", "--check", "d/lists.afk"]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));

    // A file already in the tight form passes `--check` and is not touched.
    write(root, "d/tight.afk", &tight);
    let (code, out, err) = afkd(root, &["fmt", "--check", "d/tight.afk"]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));
    assert_eq!(read(root, "d/tight.afk"), tight);
}

#[test]
fn fmt_prints_a_block_agent_as_a_block() {
    // The real binary keeps a block agent a block: its reply type after `->`, one setting a
    // line lined up as any body's, and a bare list kept bare; `--check` takes its own output.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let messy = "import \"ai:claude\"\n\nVerdict :: struct { ok: bool, notes: str }\n\ncritic :: agent(claude)->Verdict {\n  model \"opus — 日本\"\n  effort High\n  timeout 30m\n  allow \"Read\", \"Grep\"\n}\nquick :: agent(claude)\n";
    let canonical = "import \"ai:claude\"\n\nVerdict :: struct { ok: bool, notes: str }\n\ncritic :: agent(claude) -> Verdict {\n  model   \"opus — 日本\"\n  effort  High\n  timeout 30m\n  allow   \"Read\", \"Grep\"\n}\nquick :: agent(claude)\n";
    write(root, "d/agents.afk", messy);
    let (code, out, err) = afkd(root, &["fmt", "d/agents.afk"]);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(0), "d/agents.afk\n", "")
    );
    assert_eq!(read(root, "d/agents.afk"), canonical);
    let (code, out, err) = afkd(root, &["fmt", "--check", "d/agents.afk"]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));
}

#[test]
fn fmt_refuses_an_old_form_slot_and_leaves_the_file() {
    // A slot written without its proc is an error, and `afkd fmt` names it with the hint
    // that writes the proc in, rather than rewrite the file: every byte stays as written.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let old = "import \"afkd\"; import \"svc:manual\"\n\n// 毎晩 ✓ 夜間ビルド\ngo :: service(manual) {\n  on_run(run: afkd.Run) {\n    $ echo 日本 🚀\n  }\n}\n";
    write(root, "d/old.afk", old);
    let (code, out, err) = afkd(root, &["fmt", "d/old.afk"]);
    assert_eq!((code, out.as_str()), (Some(1), ""), "stderr=\n{err}");
    assert!(
        err.starts_with("d/old.afk:5:9: error: slot \"on_run\" needs proc before its parameters\n"),
        "{err}"
    );
    assert!(
        err.contains("  hint: write on_run proc(run: afkd.Run) { … }\n"),
        "{err}"
    );
    assert_eq!(read(root, "d/old.afk"), old);
}

#[test]
fn fmt_keeps_comments_inside_an_empty_list() {
    // The two comments of an empty list read back inside it: the expected text is written by
    // hand, so the printer is not the judge of its own output.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write(root, "y.afk", "Y :: [ // c\n  // d\n]\n");
    let (code, out, err) = afkd(root, &["fmt", "y.afk"]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "y.afk\n", ""));
    assert_eq!(read(root, "y.afk"), "Y :: [\n  // c\n  // d\n]\n");

    // A second pass has nothing to do.
    let (code, out, err) = afkd(root, &["fmt", "y.afk"]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));
    assert_eq!(read(root, "y.afk"), "Y :: [\n  // c\n  // d\n]\n");
}

/// A package file in `afkd fmt`'s style but for three stretches between `// fmt: off` and
/// `// fmt: on`: a top-level table aligned by hand in columns of wide glyphs, items of a
/// list laid out two to a line, and slot statements the printer would otherwise rewrite,
/// an `sh("…")` call among them.
const KEPT: &str = r#"// 夜間ビルド — the nightly build for 媒体 ✓
import "svc:interval"

RETRIES :: 3 // tries before giving up

// fmt: off
TIERS :: [
  // model     tier    tokens
  [ "opus",    "高",   200000 ],
  [ "sonnet",  "中",   200000 ],
  [ "haiku",   "低",    48000 ],
]
// fmt: on

MODELS :: [
  "opus",
  // fmt: off
  "sonnet",  "haiku",  // 速い
  "fable",   "日本",
  // fmt: on
  "mistral",
]

build :: service(interval) {
  every 1h

  on_run proc(run: afkd.Run) {
    // fmt: off
    tag   :=  sh("git describe --tags")
    count :=  len(TIERS)
    // fmt: on
    $ ./scripts/build.sh #{tag} #{count}
  }
}
"#;

/// The lines of `text` strictly between each `// fmt: off` line and the line that ends it.
fn kept_lines(text: &str) -> Vec<&str> {
    let mut kept = Vec::new();
    let mut off = false;
    for line in text.lines() {
        match line.trim() {
            "// fmt: off" => off = true,
            "// fmt: on" => off = false,
            _ if off => kept.push(line),
            _ => {}
        }
    }
    kept
}

#[test]
fn fmt_keeps_the_lines_between_fmt_off_and_on() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    // Without its markers the file is out of style in the kept lines.
    let unmarked: String = KEPT
        .split_inclusive('\n')
        .filter(|line| !line.trim().starts_with("// fmt: o"))
        .collect();
    let reflowed = afkd_lang::format(&unmarked, afkd_app::agents()).expect("formats");
    for line in [
        "  [\"opus\", \"高\", 200000],\n",
        "    tag := $ git describe --tags\n",
        "  \"sonnet\",\n  \"haiku\", // 速い\n",
    ] {
        assert!(reflowed.contains(line), "{line:?} in {reflowed}");
    }

    // As written, the file is canonical: `--check` reports nothing and writes nothing.
    write(root, "kept.afk", KEPT);
    let (code, out, err) = afkd(root, &["fmt", "--check", "kept.afk"]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));
    assert_eq!(read(root, "kept.afk"), KEPT);

    // Out of style outside the markers, it is formatted there and the kept lines stay.
    let messy = KEPT
        .replace("RETRIES :: 3 // tries", "RETRIES   ::   3       // tries")
        .replace("  \"mistral\",", "  \"mistral\"   ,");
    assert_ne!(messy, KEPT, "the fixture must need formatting");
    write(root, "kept.afk", &messy);
    let (code, out, err) = afkd(root, &["fmt", "kept.afk"]);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(0), "kept.afk\n", "")
    );
    let formatted = read(root, "kept.afk");
    assert_eq!(formatted, KEPT);
    assert_eq!(kept_lines(&formatted), kept_lines(&messy));
    assert_eq!(kept_lines(&formatted).len(), 10, "{formatted}");

    // A second pass has nothing to do.
    let (code, out, err) = afkd(root, &["fmt", "--check", "kept.afk"]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));
}

/// Copies the directory `from` into `to`, files and subdirectories alike.
fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("mkdir");
    for entry in fs::read_dir(from).expect("read dir") {
        let path = entry.expect("a dir entry").path();
        let target = to.join(path.file_name().expect("has a name"));
        if path.is_dir() {
            copy_tree(&path, &target);
        } else {
            fs::copy(&path, &target).expect("copy");
        }
    }
}

/// Every `daemon.afk` under `dir`, at any depth.
fn entries_under(dir: &Path, into: &mut Vec<std::path::PathBuf>) {
    for entry in fs::read_dir(dir).expect("read dir") {
        let path = entry.expect("a dir entry").path();
        if path.is_dir() {
            entries_under(&path, into);
        } else if path.file_name().is_some_and(|name| name == "daemon.afk") {
            into.push(path);
        }
    }
}

/// A configuration holding both faults of the issue, as written before `afkd fmt`: a proc that
/// returns `str?` and ends on `return nil`, and a struct whose proc-type field is 137 columns.
const FIXES: &str = r#"import "afkd"

f :: proc(x: int) -> str? { if x > 0 { return "y" }; return nil }

Project :: struct {
  run_tool_command: proc(cmd: str, cwd: str, ~env: map[str, str], ~timeout: duration) -> result[afkd.Process_Result, afkd.Process_Error],
}
"#;

#[test]
fn fmt_output_of_every_bundled_config_loads_and_keeps_the_line_limit() {
    // The shipped examples and the seeded default config, copied beside a file holding both
    // faults, go through the real `afkd fmt`; then each entry file must still validate, and
    // lint must find no line over the width in what fmt wrote.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples"),
        &root.join("examples"),
    );
    let default = Path::new(env!("CARGO_MANIFEST_DIR")).join("../app/assets/default-config.afk");
    write(
        root,
        "examples/default/daemon.afk",
        &fs::read_to_string(default).expect("read the default config"),
    );
    write(root, "examples/fixes/daemon.afk", FIXES);

    let (code, out, err) = afkd(root, &["fmt", "examples"]);
    assert_eq!(code, Some(0), "stdout=\n{out}stderr=\n{err}");
    assert_eq!(err, "");
    assert!(
        out.lines().any(|line| line == "examples/fixes/daemon.afk"),
        "fmt must have rewritten the fixture: {out}"
    );
    let fixed = read(root, "examples/fixes/daemon.afk");
    assert_ne!(fixed, FIXES);
    assert!(fixed.contains("\n  nil\n}"), "{fixed}");

    let mut entries = Vec::new();
    entries_under(&root.join("examples"), &mut entries);
    entries.sort();
    assert!(
        entries.len() >= 26 + 2,
        "the walk found only {} entry files, so it is broken",
        entries.len()
    );
    let secrets = doc_secret_env();
    for entry in &entries {
        let shown = entry.display().to_string();
        let out = run_subcommand_args_with_env(root, &["validate", &shown], &secrets);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{shown} does not load after fmt.\n{}{stderr}",
            String::from_utf8_lossy(&out.stdout)
        );
        let out = run_subcommand_args_with_env(root, &["lint", &shown], &secrets);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let long: Vec<&str> = stderr
            .lines()
            .filter(|line| line.contains(": warning: line-length: "))
            .collect();
        assert!(
            long.is_empty(),
            "{shown} has a line over the width:\n{stderr}"
        );
    }
}
