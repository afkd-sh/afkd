//! End-to-end **`afkd fmt`** tests: the real binary formatting real files, directories and
//! stdin, observed through what it writes to disk, its two streams and its exit code.
//!
//! Every expected text is the printer's own output (`afkd_lang::format`/`format_settings`) over
//! the same input, so these pin the command — which files it picks, which printer, what it
//! writes and prints — rather than restating the style. To keep the printer from being the only
//! judge, each fixture is also checked to need formatting at all, and one hand-written line of
//! the canonical text (the joined `env` map) is asserted outright.

mod common;

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use afkd_lang::SourceFile;
use common::*;

/// A package file the printer changes in three ways at once: misaligned trailing comments, a
/// `;`-joined pair of settings it splits, and a multi-line `env` map it joins. Wide glyphs and
/// an emoji sit in strings and comments alike, ahead of the columns being aligned, and the slot
/// holds a `$` line and a multi-line backtick string the printer must leave alone.
const MESSY: &str = r#"// 夜間ビルド — the nightly build for 媒体 ✓
BRANCH :: "main" // the branch 🚀 to build
RETRIES :: 3    // tries before giving up

nightly :: agent(claude) {
  timeout 30m
  model   "sonnet"; permission_mode accept_edits
}

build :: service(interval) {
  every 1h

  work_dir "/srv/媒体"
  env {
    DEPLOY_ENV: "staging",
    LABEL:      "媒体 ✓ ingest",
  }

  on_run(run: core.Run) {
    $ ./scripts/build.sh #{BRANCH}
    nightly <- `
      Fix the build on #{BRANCH} 🚀.
      Keep the change minimal.
    `
  }
}
"#;

/// The line [`MESSY`]'s `env` map becomes, written out by hand.
const JOINED_ENV: &str = "  env      { DEPLOY_ENV: \"staging\", LABEL: \"媒体 ✓ ingest\" }\n";

/// A settings file (`top.afkd`, or a plugin's config file) the printer changes: its trailing
/// comments are out of column. It is not a package — `password "…"` has no `::` — so it only
/// formats when `fmt` picks the settings printer for it.
const MESSY_SETTINGS: &str = r#"// 夜間 client settings ✓
password "pa55 ✓ 媒体"
keys {
  global {
    quit   [ "q", "ctrl-c" ]    // quit afkd top
    help [ "?" ]  // toggle the help overlay
  }
}
"#;

/// A file that does not parse: a list left open, with a wide-glyph line above the error so its
/// caret line has to measure in cells.
const BROKEN: &str = "// 媒体 ✓ 夜間ビルド\nTOOLS :: [ \"Bash\",\nA :: 1\n";

/// [`MESSY`] as `afkd fmt` must write it, checked to differ and to be a fixed point.
fn canonical() -> String {
    let out = afkd_lang::format(MESSY).expect("MESSY formats");
    assert_ne!(out, MESSY, "the fixture must need formatting");
    assert_eq!(afkd_lang::format(&out).as_ref(), Ok(&out), "a fixed point");
    assert!(out.contains(JOINED_ENV), "{out}");
    out
}

/// [`MESSY_SETTINGS`] as `afkd fmt` must write it.
fn canonical_settings() -> String {
    let out = afkd_lang::format_settings(MESSY_SETTINGS).expect("MESSY_SETTINGS formats");
    assert_ne!(out, MESSY_SETTINGS, "the fixture must need formatting");
    assert!(
        afkd_lang::format(MESSY_SETTINGS).is_err(),
        "the fixture must not also be a package"
    );
    out
}

/// Run `afkd` in `dir` and collect `(exit code, stdout, stderr)`.
fn afkd(dir: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let output = run_subcommand_args(dir, args);
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Run `afkd fmt <args>` in `dir` with `input` on stdin.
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

/// Write `body` to `root/rel`, creating its directories.
fn write(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().expect("has parent")).expect("mkdir");
    fs::write(path, body).expect("write fixture");
}

fn read(root: &Path, rel: &str) -> String {
    fs::read_to_string(root.join(rel)).expect("read fixture")
}

/// The directory every walk test uses: package files at two depths, a settings file, and
/// everything the walk must leave alone — a `plugins/` tree, a dot directory, a dot file, a
/// file of another extension and a symlink to a directory already walked.
fn messy_tree(root: &Path) {
    write(root, "d/a.afkd", MESSY);
    write(root, "d/sub/b.afkd", MESSY);
    write(root, "d/top.afkd", MESSY_SETTINGS);
    write(root, "d/plugins/@s/n.afkd", MESSY_SETTINGS);
    write(root, "d/.hidden/c.afkd", MESSY);
    write(root, "d/.d.afkd", MESSY);
    write(root, "d/notes.txt", MESSY);
    std::os::unix::fs::symlink(root.join("d/sub"), root.join("d/link")).expect("dir symlink");
}

/// The files [`messy_tree`] plants that no walk may touch.
const UNWALKED: [&str; 4] = [
    "d/plugins/@s/n.afkd",
    "d/.hidden/c.afkd",
    "d/.d.afkd",
    "d/notes.txt",
];

#[test]
fn formats_named_files_in_place_and_lists_only_the_changed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let canonical = canonical();
    write(root, "messy.afkd", MESSY);
    write(root, "clean.afkd", &canonical);
    // An mtime far in the past, so a rewrite of the same bytes would still show.
    let old = SystemTime::now() - Duration::from_secs(86_400);
    fs::File::options()
        .write(true)
        .open(root.join("clean.afkd"))
        .and_then(|file| file.set_modified(old))
        .expect("backdate clean.afkd");

    let (code, out, err) = afkd(root, &["fmt", "messy.afkd", "clean.afkd"]);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(0), "messy.afkd\n", "")
    );
    assert_eq!(read(root, "messy.afkd"), canonical);
    assert_eq!(read(root, "clean.afkd"), canonical);
    let mtime = fs::metadata(root.join("clean.afkd"))
        .and_then(|meta| meta.modified())
        .expect("mtime");
    assert_eq!(mtime, old, "an already-formatted file was written");

    // A second pass has nothing to do.
    let (code, out, err) = afkd(root, &["fmt", "messy.afkd", "clean.afkd"]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));

    // A path that does not exist faults by name, and the files beside it are still formatted.
    write(root, "messy.afkd", MESSY);
    let (code, out, err) = afkd(root, &["fmt", "missing.afkd", "messy.afkd"]);
    assert_eq!(code, Some(1), "stderr=\n{err}");
    assert_eq!(out, "messy.afkd\n");
    assert!(
        err.starts_with("afkd fmt: missing.afkd: No such file or directory"),
        "{err}"
    );
    assert_eq!(read(root, "messy.afkd"), canonical);
}

#[test]
fn a_directory_is_walked_recursively_skipping_dot_names_plugins_and_dir_symlinks() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    messy_tree(root);

    let (code, out, err) = afkd(root, &["fmt", "d"]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    // Name order, depth first; `b.afkd` once, though `link` leads to it too.
    assert_eq!(out, "d/a.afkd\nd/sub/b.afkd\nd/top.afkd\n");
    assert_eq!(err, "");
    assert_eq!(read(root, "d/a.afkd"), canonical());
    assert_eq!(read(root, "d/sub/b.afkd"), canonical());
    // `top.afkd` went through the settings printer — the package one would have refused it.
    assert_eq!(read(root, "d/top.afkd"), canonical_settings());
    for rel in UNWALKED {
        let want = if rel.ends_with("n.afkd") {
            MESSY_SETTINGS
        } else {
            MESSY
        };
        assert_eq!(read(root, rel), want, "{rel} was touched");
    }

    // A file under `plugins/@scope/` named outright is used, and is a settings file.
    let (code, out, err) = afkd(root, &["fmt", "d/plugins/@s/n.afkd"]);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (Some(0), "d/plugins/@s/n.afkd\n", "")
    );
    assert_eq!(read(root, "d/plugins/@s/n.afkd"), canonical_settings());
}

#[test]
fn no_argument_formats_the_current_directory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    messy_tree(root);

    // Paths are printed relative to the cwd, with no `./` in front.
    let (code, out, err) = afkd(&root.join("d"), &["fmt"]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    assert_eq!(out, "a.afkd\nsub/b.afkd\ntop.afkd\n");
    assert_eq!(read(root, "d/sub/b.afkd"), canonical());
    assert_eq!(read(root, "d/.d.afkd"), MESSY);
}

#[test]
fn check_lists_what_would_change_exits_1_and_writes_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    messy_tree(root);
    write(root, "d/clean.afkd", &canonical());

    // `--check` is position-free: both spellings are the same invocation.
    for args in [&["fmt", "--check", "d"][..], &["fmt", "d", "--check"]] {
        let (code, out, err) = afkd(root, args);
        assert_eq!(code, Some(1), "{args:?}; stderr=\n{err}");
        assert_eq!(out, "d/a.afkd\nd/sub/b.afkd\nd/top.afkd\n", "{args:?}");
        assert_eq!(err, "", "{args:?}");
    }
    assert_eq!(read(root, "d/a.afkd"), MESSY);
    assert_eq!(read(root, "d/sub/b.afkd"), MESSY);
    assert_eq!(read(root, "d/top.afkd"), MESSY_SETTINGS);
}

#[test]
fn check_on_a_formatted_tree_is_silent_and_exits_0() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    messy_tree(root);
    let (code, _, err) = afkd(root, &["fmt", "d"]);
    assert_eq!(code, Some(0), "stderr=\n{err}");

    let (code, out, err) = afkd(root, &["fmt", "--check", "d"]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));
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
fn a_syntax_error_prints_18_1_diagnostics_writes_nothing_and_exits_1() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write(root, "d/broken.afkd", BROKEN);
    write(root, "d/good.afkd", MESSY);

    let (code, out, err) = afkd(root, &["fmt", "d"]);
    assert_eq!(code, Some(1), "stdout=\n{out}");
    // The other file is still formatted and listed.
    assert_eq!(out, "d/good.afkd\n");
    assert_eq!(read(root, "d/good.afkd"), canonical());
    assert_eq!(
        read(root, "d/broken.afkd"),
        BROKEN,
        "a broken file was written"
    );

    // Exactly the parser's diagnostics, through the §18.1 renderer, under the shown path.
    let file = SourceFile::new("d/broken.afkd", BROKEN);
    let want: String = afkd_lang::parse(BROKEN)
        .diagnostics
        .iter()
        .map(|d| d.render(&file))
        .collect();
    assert_eq!(err, want);
    // …which is the headline, the source line and a caret line under the `::`.
    let mut lines = err.lines();
    assert!(
        lines
            .next()
            .is_some_and(|l| l.starts_with("d/broken.afkd:3:3: error: ")),
        "{err}"
    );
    assert_eq!(lines.next(), Some("A :: 1"));
    assert_eq!(lines.next(), Some("  ^^"));
}

#[test]
fn past_two_hundred_syntax_errors_in_a_file_the_rest_collapse_into_one_line() {
    // 205 single-quoted strings, each one lexical error and nothing more: the first 200
    // print as §18.1 blocks, the other 5 as one line naming the file, as on the `validate`
    // card.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let broken: String = (1..=205)
        .map(|i| format!("NAME_{i} :: '媒体 ✓ {i}'\n"))
        .collect();
    write(root, "bad.afkd", &broken);

    let (code, out, err) = afkd(root, &["fmt", "--check", "bad.afkd"]);
    assert_eq!(code, Some(1), "stdout=\n{out}");
    assert_eq!(out, "");
    assert_eq!(read(root, "bad.afkd"), broken, "a broken file was written");

    let file = SourceFile::new("bad.afkd", broken.as_str());
    let diagnostics = afkd_lang::parse(&broken).diagnostics;
    assert_eq!(diagnostics.len(), 205, "one error per line, no cascade");
    let want: String = diagnostics[..200]
        .iter()
        .map(|d| d.render(&file))
        .collect::<String>()
        + "... and 5 more in bad.afkd\n";
    assert_eq!(err, want);
    assert_eq!(err.matches(": error: ").count(), 200, "{err}");
}

#[test]
fn fmt_refuses_misuse_and_dot_slash_names_a_config_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write(root, "a.afkd", MESSY);

    for (args, refusal) in [
        (
            &["fmt", "--log-format", "json"][..],
            "afkd: refusing unrecognized input: --log-format",
        ),
        (
            &["status", "--check"],
            "afkd: refusing unrecognized input: --check",
        ),
        (
            &["fmt", "@orion"],
            "afkd: refusing unrecognized input: @orion",
        ),
        (
            &["fmt", "-", "a.afkd"],
            "afkd: refusing unrecognized input: a.afkd\n  → stdin is formatted alone: afkd fmt -",
        ),
    ] {
        let (code, out, err) = afkd(root, args);
        assert_eq!(code, Some(2), "{args:?}; stdout=\n{out}");
        assert_eq!(err.trim_end(), refusal, "{args:?}");
    }
    assert_eq!(read(root, "a.afkd"), MESSY, "a refused invocation wrote");

    // ADR-0029's escape hatch: a config file named `fmt` is run as `./fmt`, which loads it —
    // it is deliberately malformed, so the findings card naming it is the proof.
    let hatch = dir_with_named_config("fmt", "this is not valid afkd config\n");
    let (code, out, err) = afkd(hatch.path(), &["./fmt"]);
    assert_eq!(
        code,
        Some(1),
        "the file is loaded and faults; stderr=\n{err}"
    );
    assert!(
        out.contains("fmt") && out.contains("invalid"),
        "the findings card names the file that was loaded; stdout=\n{out}"
    );
    // …while the bare word formats: the file has no `.afkd` name, so there is nothing to do.
    let (code, out, err) = afkd(hatch.path(), &["fmt"]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));
}
