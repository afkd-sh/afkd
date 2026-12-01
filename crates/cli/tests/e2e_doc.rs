//! `afkd doc` through the real binary: a package's names, one entry each with the first line of
//! its doc under it, and one name in full, over the std packages, the service kinds, a plugin
//! planted under the pinned `$HOME` and the packages of a config in the working directory. The
//! text is the reference's and the lexicon's, so each test holds it to the reference where the
//! reference writes it.

use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

use crate::common::*;

/// The reference, read at compile time: an edit to it rechecks every assertion below.
const REFERENCE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/language/reference.md"
));

/// The config the working directory holds: `main`, which imports `deploy`, and `deploy`, with
/// an enum, a struct with defaults, a constant, a proc and a service, each described in more
/// than one line of text, some of it not ASCII.
const MAIN: &str = "import \"afkd\"; import \"svc:manual\"\nimport \"deploy\"\n\nhello :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ echo hi\n  }\n}\n";

const DEPLOY: &str = r#"import "afkd"
import "svc:daily"

/// Where a release goes — 本番 or not.
/// Second line of the enum.
Stage :: enum {
  /// Waiting for a reviewer.
  Review,
  /// Out in 本番.
  Live,
}

/// One release target.
///
///   It is built once per stage.
Target :: struct {
  /// The host's name, 例: "web-1".
  host: str,
  /// The stage it is in.
  stage: Stage = Stage.Review,
  /// How many copies run.
  replicas: int = 2,
}

/// The repository, 基盤 — it holds the release.
REPO :: "git@example.com:基盤/repo.git"

/// Builds the release for `stage`.
/// Keeps going on a retry.
///
/// Parameters:
///   stage : the stage to build
///
/// Returns the build's name.
build :: proc(stage: Stage) -> str {
  return "build"
}

/// Ships nightly, 毎晩.
nightly :: service(daily) {
  at "02:00"
  on_run proc(_run: afkd.Run) {
    $ echo ship
  }
}
"#;

/// `@local/inbox`, a provider with one action, `note(text)`.
const INBOX: &str = r#"name = "@local/inbox"
version = "0.1.0"
proto = 2
shape = "provider"
source = "/src/inbox"
exec = "afkd-inbox"

[[action]]
name = "note"
param = [ { name = "text", type = "str", required = true } ]
"#;

/// A pinned `$HOME`, holding the plugin, and a config directory to run in.
struct Rig {
    home: TempDir,
    config: TempDir,
}

fn rig() -> Rig {
    let home = TempDir::new().expect("a home");
    let manifest = manifest_path(home.path(), "@local/inbox");
    std::fs::create_dir_all(manifest.parent().expect("a plugin dir")).expect("mk the plugin dir");
    std::fs::write(&manifest, INBOX).expect("write the manifest");
    let config = TempDir::new().expect("a config dir");
    std::fs::write(config.path().join("daemon.afk"), MAIN).expect("write main");
    std::fs::create_dir_all(config.path().join("deploy")).expect("mk deploy");
    std::fs::write(config.path().join("deploy/deploy.afk"), DEPLOY).expect("write deploy");
    Rig { home, config }
}

impl Rig {
    /// `afkd doc ARGS` run in the config directory.
    fn doc(&self, args: &[&str]) -> Output {
        self.doc_in(self.config.path(), args)
    }

    /// `afkd ARGS` run in `cwd`, under the pinned `$HOME`.
    fn doc_in(&self, cwd: &Path, args: &[&str]) -> Output {
        let mut cmd = Command::new(bin_path());
        clear_layout_env(&mut cmd)
            .current_dir(cwd)
            .envs(home_env(self.home.path()))
            .args(args)
            .output()
            .expect("run afkd")
    }
}

#[track_caller]
fn ok(output: &Output) -> String {
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{err}");
    assert_eq!(err, "", "nothing on stderr");
    String::from_utf8(output.stdout.clone()).expect("UTF-8 on stdout")
}

#[track_caller]
fn refused(output: &Output, code: i32) -> String {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert_eq!(output.stdout, b"", "nothing on stdout");
    String::from_utf8(output.stderr.clone()).expect("UTF-8 on stderr")
}

/// The signatures of §14.24's table, in the reference's order.
fn list_signatures() -> Vec<String> {
    let start = REFERENCE.find("\n### 14.24 ").expect("§14.24");
    let rest = &REFERENCE[start + 1..];
    let end = rest[4..].find("\n### ").map_or(rest.len(), |at| at + 4);
    rest[..end]
        .lines()
        .filter_map(|line| line.strip_prefix("| `list."))
        .filter_map(|row| row.split_once("` |"))
        .map(|(signature, _)| format!("list.{signature}"))
        .collect()
}

#[test]
fn a_package_lists_its_names_each_with_its_first_doc_line_in_the_references_order() {
    let rig = rig();
    let out = ok(&rig.doc(&["doc", "list"]));
    assert!(
        out.starts_with(
            "list.push(mut xs: list[T], x: T)\n    adds `x` at the end of the caller's `xs`, "
        ),
        "{out}"
    );
    assert!(
        out.contains("\nlist.concat(a: list[T], b: list[T]) -> list[T]\n    "),
        "{out}"
    );
    let signatures: Vec<&str> = out.lines().filter(|line| !line.starts_with(' ')).collect();
    let expected = list_signatures();
    assert!(expected.len() >= 13, "{expected:?}");
    assert_eq!(signatures, expected);
    // Each signature has one doc line under it.
    assert_eq!(out.lines().count(), 2 * expected.len(), "{out}");
    // The whole name is the same package.
    assert_eq!(ok(&rig.doc(&["doc", "std:list"])), out);
}

#[test]
fn a_name_is_shown_in_full() {
    let rig = rig();
    let out = ok(&rig.doc(&["doc", "list", "map"]));
    let signature = "list.map(xs: list[T], f: proc(x: T) -> U) -> list[U]";
    assert!(
        out.starts_with(&format!("{signature}\n\neach item of `xs` through `f`")),
        "{out}"
    );
    for part in [
        "\nParameters:\n  xs: ",
        "\n  f: ",
        "\nReturns: ",
        "\nFaults:\n  `",
    ] {
        assert!(out.contains(part), "{part:?} in {out}");
    }
    // A fallible function names its error.
    let read = ok(&rig.doc(&["doc", "fs", "read_file"]));
    assert!(read.contains("\nErrors: `fs.Error`: "), "{read}");
    // The name may carry its package, as a call writes it.
    assert_eq!(ok(&rig.doc(&["doc", "list", "list.map"])), out);
}

#[test]
fn a_package_that_declares_types_shows_them_beside_its_functions() {
    let rig = rig();
    let out = ok(&rig.doc(&["doc", "fs"]));
    assert!(
        out.starts_with("fs.read_file(path: str) -> result[str, fs.Error]\n    "),
        "{out}"
    );
    assert!(out.contains("\nfs.Error :: struct\n    "), "{out}");
    assert!(out.contains("\nfs.Stat :: struct\n    "), "{out}");
    let stat = ok(&rig.doc(&["doc", "fs", "Stat"]));
    assert!(stat.starts_with("fs.Stat :: struct\n\n"), "{stat}");
    assert!(stat.contains("\nFields:\n  size: "), "{stat}");
}

#[test]
fn a_service_kind_shows_what_it_runs_on_and_each_setting() {
    let rig = rig();
    let out = ok(&rig.doc(&["doc", "manual"]));
    assert_eq!(out, "service(manual)\n    only when asked\n");
    let full = ok(&rig.doc(&["doc", "manual", "manual"]));
    assert!(full.contains("\nSettings:\n  none\n"), "{full}");
    assert!(full.contains("\n  on_run: (run: afkd.Run)\n"), "{full}");

    let hourly = ok(&rig.doc(&["doc", "hourly", "hourly"]));
    assert!(
        hourly.contains("\n  day: `list[time.Weekday]`, default every day. the days it runs on\n"),
        "{hourly}"
    );
    assert!(hourly.contains("\n  at: "), "{hourly}");
    assert!(!hourly.contains("as for"), "{hourly}");
    let monthly = ok(&rig.doc(&["doc", "svc:monthly", "monthly"]));
    assert!(monthly.contains("\n  timezone: "), "{monthly}");
    assert!(!monthly.contains("as for"), "{monthly}");
}

#[test]
fn a_config_packages_enum_struct_and_constant_are_shown_with_their_docs() {
    let rig = rig();
    let stage =
        "deploy.Stage :: enum\n\nWhere a release goes — 本番 or not.\nSecond line of the enum.\n\n\
                 Members:\n  Review\n    Waiting for a reviewer.\n  Live\n    Out in 本番.\n";
    let target =
        "deploy.Target :: struct\n\nOne release target.\n\n  It is built once per stage.\n\n\
                  Fields:\n  host: str\n    The host's name, 例: \"web-1\".\n  \
                  stage: Stage = Stage.Review\n    The stage it is in.\n  \
                  replicas: int = 2\n    How many copies run.\n";
    let repo = "deploy.REPO: str = \"git@example.com:基盤/repo.git\"\n\nThe repository, 基盤 — it holds the release.\n";
    let config = rig.config.path().display().to_string();
    let file = format!("{config}/daemon.afk");
    for (name, want) in [("Stage", stage), ("Target", target), ("REPO", repo)] {
        // The working directory's own `daemon.afk`.
        assert_eq!(ok(&rig.doc(&["doc", "deploy", name])), want, "{name}");
        // An explicit PATH, a directory and a file, from another directory.
        for path in [config.as_str(), file.as_str()] {
            let out = ok(&rig.doc_in(rig.home.path(), &["doc", path, "deploy", name]));
            assert_eq!(out, want, "{name} by {path}");
        }
    }
    // The list form gives a signature and the first line of its doc, `main` first.
    let list = ok(&rig.doc(&["doc", "deploy"]));
    assert!(
        list.starts_with("deploy.Stage :: enum\n    Where a release goes — 本番 or not.\n"),
        "{list}"
    );
    assert!(
        list.contains("\ndeploy.build(stage: Stage) -> str\n    Builds the release for `stage`.\n"),
        "{list}"
    );
    assert!(
        list.contains("\ndeploy.nightly :: service(daily)\n    Ships nightly, 毎晩.\n"),
        "{list}"
    );
    let main = ok(&rig.doc(&["doc", "main"]));
    assert_eq!(main, "hello :: service(manual)\n");
}

#[test]
fn without_a_config_the_std_packages_are_still_shown() {
    let rig = rig();
    let empty = TempDir::new().expect("an empty dir");
    let out = ok(&rig.doc_in(empty.path(), &["doc", "list", "push"]));
    assert!(
        out.starts_with("list.push(mut xs: list[T], x: T)\n\n"),
        "{out}"
    );
    let err = refused(&rig.doc_in(empty.path(), &["doc", "deploy"]), 1);
    assert!(err.contains("no package deploy"), "{err}");
}

#[test]
fn a_plugins_call_is_shown_by_its_leaf_and_by_its_install_name() {
    let rig = rig();
    let call = "inbox.note(text: str) -> result[nil, inbox.Error]";
    assert_eq!(ok(&rig.doc(&["doc", "inbox", "note"])), format!("{call}\n"));
    // A manifest has no doc text: the signature stands alone.
    assert_eq!(ok(&rig.doc(&["doc", "@local/inbox"])), format!("{call}\n"));
}

#[test]
fn an_unknown_package_names_the_nearest_and_lists_them_all() {
    let rig = rig();
    let err = refused(&rig.doc(&["doc", "lsit"]), 1);
    assert!(
        err.contains("no package lsit, did you mean list\n"),
        "{err}"
    );
    assert!(err.contains("\nthe packages are afkd, "), "{err}");
    for package in ["list", "manual", "claude", "inbox", "main", "deploy"] {
        assert!(err.contains(&format!(", {package}")), "{package} in {err}");
    }
}

#[test]
fn an_unknown_name_names_the_nearest_and_lists_the_packages_names() {
    let rig = rig();
    let err = refused(&rig.doc(&["doc", "list", "map_all"]), 1);
    assert!(
        err.contains("list has no map_all, did you mean map\n"),
        "{err}"
    );
    assert!(err.contains("\nlist declares push, concat, "), "{err}");
}

#[test]
fn a_missing_package_is_a_usage_line_and_a_surplus_a_refusal() {
    let rig = rig();
    let err = refused(&rig.doc(&["doc"]), 2);
    assert!(err.contains("afkd doc [PATH] PACKAGE [NAME]"), "{err}");
    let err = refused(&rig.doc(&["doc", "list", "map", "x"]), 2);
    assert!(err.contains('x'), "{err}");
}

#[test]
fn the_help_screen_lists_doc_and_a_target_is_refused() {
    let rig = rig();
    let help = ok(&rig.doc(&["--help"]));
    let row = help
        .lines()
        .find(|line| line.trim_start().starts_with("doc [PATH] PACKAGE [NAME]"))
        .expect("a doc row");
    assert!(
        row.contains("Show what a package declares, or one of its names in full (local only)."),
        "{row}"
    );
    let err = refused(&rig.doc(&["@orion", "doc", "list"]), 2);
    assert!(
        err.contains("doc reads this host's own files: run it on that host instead"),
        "{err}"
    );
}
