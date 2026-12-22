//! End-to-end **`afk fmt`** tests: the real binary formatting real files, directories and
//! stdin, observed through what it writes to disk, its two streams and its exit code.
//!
//! Every expected text is the printer's own output (`afkd_lang::format`) over
//! the same input, so these pin the command — which files it picks, which printer, what it
//! writes and prints — rather than restating the style. To keep the printer from being the only
//! judge, each fixture is also checked to need formatting at all, and one hand-written line of
//! the canonical text (the joined `env` map) is asserted outright.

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

/// [`MESSY_SETTINGS`] as `afk fmt` must write it, checked to differ and to be a fixed point.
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

/// [`MESSY`] as `afk fmt` must write it, checked to differ and to be a fixed point.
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

/// Runs `afk fmt <args>` in `dir` with `input` on stdin.
fn afkd_stdin(dir: &Path, args: &[&str], input: &str) -> (Option<i32>, String, String) {
    let mut cmd = Command::new(afk_path());
    let mut child = clear_layout_env(&mut cmd)
        .current_dir(dir)
        .env("HOME", dir)
        .arg("fmt")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn afk fmt");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(input.as_bytes())
        .expect("write stdin");
    let output = child.wait_with_output().expect("wait for afk fmt");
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

/// The directory the `--check` test walks: package files at two depths, a `_test.afk` among
/// them, and everything the walk must leave alone — a `plugins/` tree holding a settings file, a
/// dot directory, a dot file, a file of another extension and a symlink to a directory already
/// walked.
fn messy_tree(root: &Path) {
    write(root, "d/a.afk", MESSY);
    write(root, "d/a_test.afk", MESSY);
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
        err.starts_with("afk fmt: missing.afk: No such file or directory"),
        "{err}"
    );
    assert_eq!(read(root, "messy.afk"), canonical);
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
        assert_eq!(out, "d/a.afk\nd/a_test.afk\nd/sub/b.afk\n", "{args:?}");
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

/// A configuration holding two faults as written before `afk fmt`: a proc that returns `str?`
/// and ends on `return nil`, and a struct whose proc-type field is 137 columns.
const FIXES: &str = r#"import "afkd"

f :: proc(x: int) -> str? { if x > 0 { return "y" }; return nil }

Project :: struct {
  run_tool_command: proc(cmd: str, cwd: str, ~env: map[str, str], ~timeout: duration) -> result[afkd.Process_Result, afkd.Process_Error],
}
"#;

#[test]
fn fmt_output_of_every_bundled_config_loads_and_keeps_the_line_limit() {
    // The shipped examples and the seeded default config, copied beside a file holding both
    // faults, go through the real `afk fmt`; then each entry file must still validate, and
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
