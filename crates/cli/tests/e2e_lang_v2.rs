//! End-to-end config language v2 (ADR-0083 step 15, lang-v2 §21.3): the real `afkd` binary
//! on a v2 package tree, `tests/fixtures/v2/`, seeded as a temp home's config directory.
//!
//! The tree is two packages, and no file has a `package` line: each directory names its
//! package. `main`'s entry file, `daemon.afkd` (a `#!` line and `//` comments above its import:
//! a `#!` line still opens a v2 file), imports `tools`, whose interval
//! service `tools.beat` calls a proc with a unicode, spaced and quoted argument, reads the
//! `run` its slot is passed, branches on an `sh` result both ways across two runs, and runs a
//! command under a `with env.vars` overlay. The daemon's own records, each run's `run.log` and `trace.jsonl`, and the
//! `validate`/`doctor`/`reload` surfaces on a broken copy of the tree are what is asserted.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::*;

/// A generous bound on every wait, as the other e2e suites use.
const BUDGET: Duration = Duration::from_secs(10);

/// The fixture tree, as checked in.
fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v2")
}

/// A fresh home whose config directory is a copy of the fixture tree.
fn home_with_tree() -> tempfile::TempDir {
    let home = tempfile::TempDir::new().expect("tempdir");
    copy_tree(&fixture_root(), &config_dir(home.path()));
    home
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("mk the config dir");
    for entry in std::fs::read_dir(from).expect("read the fixture tree") {
        let entry = entry.expect("a fixture entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("a file type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("copy a fixture file");
        }
    }
}

/// Rewrite `<config dir>/<rel>` through `edit`, asserting the edit changed something.
fn edit(home: &Path, rel: &str, edit: impl FnOnce(&str) -> String) {
    let path = config_dir(home).join(rel);
    let before = std::fs::read_to_string(&path).expect("read the fixture");
    let after = edit(&before);
    assert_ne!(before, after, "the edit to {rel} applied");
    std::fs::write(&path, after).expect("write the fixture");
}

/// Break the tree three ways across its two packages: an unknown name in `tools` (with a
/// did-you-mean), a type error in `main`, and a `daemon` block that listens without a
/// password (§17.1).
fn break_tree(home: &Path) {
    edit(home, "tools/tools.afkd", |s| {
        s.replacen("    say(\"héllo", "    sya(\"héllo", 1)
    });
    edit(home, "daemon.afkd", |s| {
        let s = s.replacen(
            "    $ echo hello from main\n",
            "    count := 1 + \"日本\"\n    $ echo hello from main\n",
            1,
        );
        format!("{s}\ndaemon {{\n  listen \"127.0.0.1:0\"\n}}\n")
    });
}

/// Every run log `tools.beat` left, concatenated.
fn beat_logs(home: &Path) -> String {
    run_logs(home, "tools.beat")
        .iter()
        .map(|log| std::fs::read_to_string(log).expect("read a run.log"))
        .collect()
}

#[test]
fn a_v2_package_tree_runs_procs_dollar_lines_sh_branches_and_env_vars() {
    let home = home_with_tree();
    let out = run_observing(home.path(), DONE);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");

    // The identity is the run directory (§3.6): `tools.beat`, and `hello` from `main`
    // bare. The manual `hello` never ran, so it has no runs.
    assert!(runs_root(home.path()).join("tools.beat").is_dir());
    let logs = beat_logs(home.path());
    for line in [
        // The proc's `$` line got its argument as one shell word, quotes and all.
        "say: héllo wörld ✓ 'q' 日本",
        // Both arms of the `sh` result: the first run found no flag, the second did.
        "branch: unset",
        "branch: seen",
        // The overlay reached the child as `$GREETING`.
        "hej 日本 ✓",
    ] {
        assert!(logs.contains(line), "no `{line}` in the run logs:\n{logs}");
    }

    // The slot's `run` is its own run: `run.id` is the run dir's name, and
    // `run.scratch_dir` is that dir, which every run wrote its flag into.
    let run_logs = run_logs(home.path(), "tools.beat");
    assert!(run_logs.len() >= 2, "{run_logs:?}");
    for log in &run_logs {
        let dir = log.parent().expect("a run dir");
        let name = dir.file_name().and_then(|n| n.to_str()).expect("a name");
        let text = std::fs::read_to_string(log).expect("read a run.log");
        assert!(
            text.contains(&format!("run: {name}\n")),
            "{} does not name its own run:\n{text}",
            log.display()
        );
        assert!(
            dir.join("scratch.flag").is_file(),
            "no scratch.flag in {}",
            dir.display()
        );
    }

    // The trace: the proc call is a `workflow` node named by its identity, its `$` line a
    // `cmd` under it, and the `sh` probe a `cmd` of its own.
    let traces: String = run_traces(home.path(), "tools.beat")
        .iter()
        .map(|t| std::fs::read_to_string(t).expect("read a trace"))
        .collect();
    let events: Vec<serde_json::Value> = traces
        .lines()
        .map(|l| serde_json::from_str(l).expect("a trace line is JSON"))
        .collect();
    let opened = |kind: &str, label: &str| {
        events.iter().find(|e| {
            e["ev"] == "opened" && e["kind"] == kind && e["label"].as_str() == Some(label)
        })
    };
    let proc_node = opened("workflow", "tools.say").expect("the proc call is traced");
    let echo = events
        .iter()
        .find(|e| {
            e["ev"] == "opened"
                && e["kind"] == "cmd"
                && e["label"]
                    .as_str()
                    .is_some_and(|l| l.starts_with("echo say: "))
        })
        .expect("the proc's `$` line is traced");
    assert_eq!(
        echo["parent"], proc_node["id"],
        "the `$` line runs inside the proc"
    );
    assert!(
        opened("cmd", "test -f v2.flag").is_some(),
        "the `$` probe is traced:\n{traces}"
    );
    assert!(
        opened("cmd", "touch done.marker").is_some(),
        "the seen branch is traced:\n{traces}"
    );
}

#[test]
fn a_package_imported_under_as_runs_under_its_identity() {
    // `import "tools" as kit` renames the package in `daemon.afkd` only: main's service
    // calls `kit.say`, and every run directory and trace still names `tools.<name>`
    // (§3.6). The relay marks the run once `tools.beat` has left its marker, so both
    // services have run when the daemon drains.
    let home = home_with_tree();
    edit(home.path(), "daemon.afkd", |s| {
        let s = s
            .replacen("import \"tools\"\n", "import \"tools\" as kit\n", 1)
            .replacen(
                "import \"core:manual\"\n",
                "import \"core:interval\"; import \"core:manual\"\n",
                1,
            );
        format!(
            "{s}\nrelay :: service(interval) {{\n  every 100ms\n\n  on_run(run: core.Run) {{\n    kit.say(\"main 日本 — relay ✓\")\n    seen := $ test -f {DONE}\n    if seen.ok {{\n      $ touch relay.marker\n    }}\n  }}\n}}\n"
        )
    });
    let validate = run_subcommand(home.path(), "validate");
    let stderr = String::from_utf8_lossy(&validate.stderr);
    assert_eq!(validate.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(stderr, "", "the alias loads clean");

    let out = run_observing(home.path(), "relay.marker");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    let runs = runs_root(home.path());
    assert!(runs.join("tools.beat").is_dir());
    assert!(runs.join("relay").is_dir());
    assert!(!runs.join("kit.beat").exists());
    let logs: String = run_logs(home.path(), "relay")
        .iter()
        .map(|log| std::fs::read_to_string(log).expect("read a run.log"))
        .collect();
    assert!(
        logs.contains("say: main 日本 — relay ✓"),
        "no `say:` line in the relay's run logs:\n{logs}"
    );
    // The call through the alias is traced under the proc's identity.
    let traces: String = run_traces(home.path(), "relay")
        .iter()
        .map(|t| std::fs::read_to_string(t).expect("read a trace"))
        .collect();
    let labels: Vec<String> = traces
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).expect("a trace line is JSON"))
        .filter(|e| e["ev"] == "opened" && e["kind"] == "workflow")
        .filter_map(|e| e["label"].as_str().map(str::to_string))
        .collect();
    assert!(labels.iter().any(|l| l == "tools.say"), "{labels:?}");
    assert!(!traces.contains("kit.say"), "{traces}");
}

#[test]
fn a_run_reads_a_nested_list_field_written_as_a_constant() {
    // An instance's `list[list[int]]` field written as a constant is that constant, not
    // a list of it (§4.3, §5.11): the run reads two rows, and `rows[1]` is in range.
    // A lone string in a `list[string]` field is still the list of it.
    let home = home_with_tree();
    let reader = r#"
GRID :: [ [ 1, 2, 3 ], [ 4 ] ]

Layout :: schema { rows: list[list[int]], tags: list[string] }

board :: Layout {
  rows GRID
  tags "日本 ✓"
}

reader :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    rows := board.rows
    $ echo rows: #{len(rows)} #{len(rows[0])} #{rows[1][0]} tags: #{len(board.tags)} #{board.tags[0]}
    $ touch reader.marker
  }
}
"#;
    edit(home.path(), "daemon.afkd", |s| {
        let s = s.replacen(
            "import \"core:manual\"\n",
            "import \"core:interval\"; import \"core:manual\"\n",
            1,
        );
        format!("{s}{reader}")
    });
    let validate = run_subcommand(home.path(), "validate");
    let stderr = String::from_utf8_lossy(&validate.stderr);
    assert_eq!(validate.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(stderr, "", "the instance loads clean");

    let out = run_observing(home.path(), "reader.marker");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    let logs: String = run_logs(home.path(), "reader")
        .iter()
        .map(|log| std::fs::read_to_string(log).expect("read a run.log"))
        .collect();
    assert!(
        logs.contains("rows: 2 3 4 tags: 1 日本 ✓"),
        "no `rows:` line in the reader's run logs:\n{logs}"
    );
}

#[test]
fn a_run_reads_an_optional_list_or_map_field_written_nil_as_nil() {
    // `nil` written for a `list[T]?` or `map[T]?` field is `nil` (§5.11), not a list of
    // it, and the run sees it so. A lone string in a `list[string]?` field is still the
    // list of it (§4.3).
    let home = home_with_tree();
    let reader = r#"
Batch :: schema { items: list[int]?, labels: map[string]?, tags: list[string]? }

big :: Batch {
  items  nil
  labels nil
  tags   "日本 ✓"
}

reader :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if big.items == nil && big.labels == nil {
      $ echo fields: nil
    }
    tags := big.tags ?? [ "-", "-" ]
    $ echo tags: #{len(tags)} #{tags[0]}
    $ touch reader.marker
  }
}
"#;
    edit(home.path(), "daemon.afkd", |s| {
        let s = s.replacen(
            "import \"core:manual\"\n",
            "import \"core:interval\"; import \"core:manual\"\n",
            1,
        );
        format!("{s}{reader}")
    });
    let validate = run_subcommand(home.path(), "validate");
    let stderr = String::from_utf8_lossy(&validate.stderr);
    assert_eq!(validate.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(stderr, "", "the instance loads clean");

    // The marker is touched either way, so a `nil` lost to `[ nil ]` is a missing line,
    // not a timeout.
    let out = run_observing(home.path(), "reader.marker");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    let logs: String = run_logs(home.path(), "reader")
        .iter()
        .map(|log| std::fs::read_to_string(log).expect("read a run.log"))
        .collect();
    assert!(
        logs.contains("fields: nil"),
        "no `fields: nil` line in the reader's run logs:\n{logs}"
    );
    assert!(
        logs.contains("tags: 1 日本 ✓"),
        "no `tags:` line in the reader's run logs:\n{logs}"
    );
}

#[test]
fn a_run_reads_an_optional_enum_field_written_nil_as_nil() {
    // `nil` written for an enum `E?` field is `nil` (§5.11), and the run sees it so. A
    // bare word in another `E?` field is still the member.
    let home = home_with_tree();
    let reader = r#"
Color :: enum { red, green }

Batch :: schema { hue: Color?, tint: Color? }

big :: Batch {
  hue  nil
  tint green
}

reader :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if big.hue == nil {
      $ echo hue: nil
    }
    $ echo tint: #{big.tint ?? .red}
    $ touch reader.marker
  }
}
"#;
    edit(home.path(), "daemon.afkd", |s| {
        let s = s.replacen(
            "import \"core:manual\"\n",
            "import \"core:interval\"; import \"core:manual\"\n",
            1,
        );
        format!("{s}{reader}")
    });
    let validate = run_subcommand(home.path(), "validate");
    let stderr = String::from_utf8_lossy(&validate.stderr);
    assert_eq!(validate.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(stderr, "", "the instance loads clean");

    // The marker is touched either way, so a wrong value is a missing line, not a
    // timeout.
    let out = run_observing(home.path(), "reader.marker");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    let logs: String = run_logs(home.path(), "reader")
        .iter()
        .map(|log| std::fs::read_to_string(log).expect("read a run.log"))
        .collect();
    assert!(
        logs.contains("hue: nil"),
        "no `hue: nil` line in the reader's run logs:\n{logs}"
    );
    assert!(
        logs.contains("tint: green"),
        "no `tint: green` line in the reader's run logs:\n{logs}"
    );
}

#[test]
fn a_run_reads_a_member_out_of_a_map_field_of_a_user_enum() {
    // A map field of a user enum takes its members bare as entry values (§4.3, §5.11),
    // and the run reads each one as the member. The bare words were refused as unknown
    // names.
    let home = home_with_tree();
    let reader = r#"
Color :: enum { red, green }

Batch :: schema { by: map[Color] }

big :: Batch {
  by { web: red, docs: green }
}

reader :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    $ echo web: #{big.by["web"]}
    if big.by["docs"] == .green {
      $ echo docs: green
    }
    $ touch reader.marker
  }
}
"#;
    edit(home.path(), "daemon.afkd", |s| {
        let s = s.replacen(
            "import \"core:manual\"\n",
            "import \"core:interval\"; import \"core:manual\"\n",
            1,
        );
        format!("{s}{reader}")
    });
    let validate = run_subcommand(home.path(), "validate");
    let stderr = String::from_utf8_lossy(&validate.stderr);
    assert_eq!(validate.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(stderr, "", "the instance loads clean");

    // The marker is touched either way, so a wrong value is a missing line, not a
    // timeout.
    let out = run_observing(home.path(), "reader.marker");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    let logs: String = run_logs(home.path(), "reader")
        .iter()
        .map(|log| std::fs::read_to_string(log).expect("read a run.log"))
        .collect();
    assert!(
        logs.contains("web: red"),
        "no `web: red` line in the reader's run logs:\n{logs}"
    );
    assert!(
        logs.contains("docs: green"),
        "no `docs: green` line in the reader's run logs:\n{logs}"
    );
}

#[test]
fn validate_prints_every_v2_error_in_the_18_1_shape() {
    let home = home_with_tree();
    break_tree(home.path());
    let out = run_subcommand(home.path(), "validate");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
    // Every error, whole — headline, source line, carets, hint — in file and position
    // order, from both packages.
    assert_eq!(
        stderr,
        concat!(
            "daemon.afkd:12:14: error: cannot apply + to int and string\n",
            "    count := 1 + \"日本\"\n",
            "             ^^^^^^^^^^\n",
            "  hint: write \"1日本\"\n",
            "daemon.afkd:18:3: error: listen needs a password\n",
            "  listen \"127.0.0.1:0\"\n",
            "  ^^^^^^\n",
            "  hint: set password, or password nil to bind unauthenticated\n",
            "tools/tools.afkd:17:5: error: unknown name \"sya\"\n",
            "    sya(\"héllo wörld ✓ 'q' 日本\")\n",
            "    ^^^\n",
            "  hint: did you mean \"say\" (tools/tools.afkd:9)?\n",
        )
    );
    assert_eq!(
        stdout.trim_end(),
        format!(
            "✗ {}: invalid — 3 errors across 2 files, 0 warnings",
            daemon_afkd(home.path()).display()
        )
    );
}

#[test]
fn validate_json_emits_one_object_per_diagnostic() {
    let home = home_with_tree();
    break_tree(home.path());
    let text = run_subcommand(home.path(), "validate");
    let out = run_subcommand_args(home.path(), &["validate", "--log-format", "json"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
    assert_eq!(out.stdout, text.stdout, "the verdict is the text form's");

    let objects: Vec<serde_json::Value> = stderr
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
        .collect();
    assert_eq!(objects.len(), 3, "one object per diagnostic:\n{stderr}");
    // Each object says what its text block says.
    let text_err = String::from_utf8_lossy(&text.stderr);
    for object in &objects {
        let headline = format!(
            "{}:{}:{}: {}: {}",
            object["file"].as_str().expect("file"),
            object["line"],
            object["col"],
            object["severity"].as_str().expect("severity"),
            object["message"].as_str().expect("message"),
        );
        let block = text_err
            .split_inclusive('\n')
            .skip_while(|l| l.trim_end() != headline)
            .take(4)
            .collect::<String>();
        assert!(!block.is_empty(), "no text block for `{headline}`");
        assert!(
            block.contains(object["source"].as_str().expect("source")),
            "{block}"
        );
        let hint = object["hints"][0].as_str().expect("a hint");
        assert!(block.contains(&format!("  hint: {hint}")), "{block}");
    }
}

#[test]
fn doctor_reports_v2_errors_like_validate() {
    let home = home_with_tree();
    break_tree(home.path());
    for json in [false, true] {
        let flag: &[&str] = if json { &["--log-format", "json"] } else { &[] };
        let validate = run_subcommand_args(home.path(), &[&["validate"], flag].concat());
        let doctor = run_subcommand_args(home.path(), &[&["doctor"], flag].concat());
        assert_eq!(doctor.status.code(), Some(1), "json={json}");
        assert_eq!(doctor.stderr, validate.stderr, "json={json}");
        assert_eq!(doctor.stdout, validate.stdout, "json={json}");
    }
}

#[test]
fn a_broken_reload_keeps_the_running_v2_config() {
    let home = home_with_tree();
    let daemon = spawn_headless(home.path(), &[]);
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the v2 service never finished a run"
    );
    edit(home.path(), "tools/tools.afkd", |s| {
        s.replacen("    say(\"héllo", "    sya(\"héllo", 1)
    });
    let out = run_subcommand(home.path(), "reload");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout=\n{stdout}\nstderr=\n{stderr}"
    );
    let said = format!("{stdout}{stderr}");
    assert!(
        said.contains("tools/tools.afkd:17:5: error: unknown name \"sya\"")
            && said.contains("previous config still active"),
        "the reload names the §18.1 headline and keeps the old config:\n{said}"
    );

    // The running `beat` is the old one: it runs on and does its work again.
    std::fs::remove_file(home.path().join(DONE)).expect("clear the marker");
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the running config stopped working after a failed reload"
    );
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_reload_loads_a_10000_long_constant_chain_and_refuses_a_tree_nested_257_deep() {
    // The load forces constants on a work stack, not a native frame per link, so the
    // daemon's main thread, which reloads, takes a chain of any length; and a tree past
    // the nesting bound is one diagnostic, not an overflow that takes the daemon down.
    let home = home_with_tree();
    let daemon = spawn_headless(home.path(), &[]);
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the v2 service never finished a run"
    );
    let links = 10_000;
    edit(home.path(), "daemon.afkd", |s| {
        let mut s = s.to_string();
        for i in 0..links {
            s += &format!("C{i} :: C{} + 1\n", i + 1);
        }
        s += &format!("C{links} :: 0\n\nchained :: service(manual) {{\n  on_run(run: core.Run) {{\n    $ echo #{{C0}} ✓ 日本 > chained.txt\n  }}\n}}\n");
        s
    });
    let out = run_subcommand(home.path(), "reload");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(
        said.contains("1 added"),
        "the reload added `chained`:\n{said}"
    );

    // The reloaded service holds the chain's value. A service a reload adds starts
    // stopped.
    for verb in ["start", "run"] {
        let out = run_subcommand_args(home.path(), &[verb, "chained"]);
        assert_eq!(out.status.code(), Some(0), "afkd {verb}: {out:?}");
    }
    let chained = home.path().join("chained.txt");
    assert!(wait_for(&chained, BUDGET), "chained never ran");
    let read = || std::fs::read_to_string(&chained).unwrap_or_default();
    let deadline = std::time::Instant::now() + BUDGET;
    while read().is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(read(), "10000 ✓ 日本\n");

    // One level past the bound is refused with the parser's one error, at the opener
    // that crosses it: `DEEP :: ` and 256 parentheses before it.
    let depth = 257;
    let mut line = 0;
    edit(home.path(), "daemon.afkd", |s| {
        line = s.lines().count() + 1;
        format!("{s}DEEP :: {}1{}\n", "(".repeat(depth), ")".repeat(depth))
    });
    let out = run_subcommand(home.path(), "reload");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(
        said.contains(&format!(
            "daemon.afkd:{line}:265: error: nesting deeper than 256"
        )) && said.contains("previous config still active"),
        "the reload names the nesting error and keeps the old config:\n{said}"
    );
    assert_eq!(said.matches("error:").count(), 1, "{said}");

    // The running config is the reloaded one: `beat` runs on, and `chained` fires again.
    std::fs::remove_file(home.path().join(DONE)).expect("clear the marker");
    std::fs::remove_file(&chained).expect("clear chained's output");
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the running config stopped working after a refused reload"
    );
    let fired = run_subcommand_args(home.path(), &["run", "chained"]);
    assert_eq!(fired.status.code(), Some(0), "{fired:?}");
    assert!(wait_for(&chained, BUDGET), "chained never ran again");
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_reload_refuses_interpolations_nested_20000_deep_and_keeps_serving() {
    // The lexer stops a `#{…}` at the nesting bound, so a balanced nest far past it is
    // the one diagnostic, not a recursion per level that overflows the daemon's stack.
    let home = home_with_tree();
    let daemon = spawn_headless(home.path(), &[]);
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the v2 service never finished a run"
    );
    let depth = 20_000;
    let mut line = 0;
    edit(home.path(), "daemon.afkd", |s| {
        line = s.lines().count() + 1;
        let nest = "\"#{".repeat(depth) + "\"✓ 日本\"" + &"}\"".repeat(depth);
        format!("{s}DEEP :: {nest}\n")
    });
    let out = run_subcommand(home.path(), "reload");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(1), "{said}");
    // At the `#{` that opens level 256: `DEEP :: ` and 255 levels of `"#{` before it.
    assert!(
        said.contains(&format!(
            "daemon.afkd:{line}:775: error: nesting deeper than 256"
        )) && said.contains("previous config still active"),
        "the reload names the nesting error and keeps the old config:\n{said}"
    );
    assert_eq!(said.matches("error:").count(), 1, "{said}");

    // The daemon is still up on its previous config: `beat` completes another run.
    std::fs::remove_file(home.path().join(DONE)).expect("clear the marker");
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the running config stopped working after a refused reload"
    );
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_reload_refuses_a_chain_of_10000_wrapping_constants_and_keeps_serving() {
    // Each link wraps the next, so the chain's values nest a level per link: bounded at
    // 256, it is one error where it crosses, not a value 10,000 deep whose copies and
    // recursive passes exhaust the daemon's memory and stack.
    let home = home_with_tree();
    let daemon = spawn_headless(home.path(), &[]);
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the v2 service never finished a run"
    );
    let n = 10_000;
    let mut first = 0;
    edit(home.path(), "daemon.afkd", |s| {
        first = s.lines().count() + 1;
        let links: String = (0..n - 1)
            .map(|i| format!("W{i} :: {{ \"日本 ✓\": [ W{} ] }}\n", i + 1))
            .collect();
        format!("{s}{links}W{} :: \"✓ 日本\"\n", n - 1)
    });
    let out = run_subcommand(home.path(), "reload");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(1), "{said}");
    // Each link is two levels over the next, and the leaf one: the first link past 256
    // deep is the one 128 links over the leaf.
    let crossing = n - 1 - 128;
    assert!(
        said.contains(&format!(
            "daemon.afkd:{}:1: error: nesting deeper than 256",
            first + crossing
        )) && said.contains("previous config still active"),
        "the reload names the nesting error and keeps the old config:\n{said}"
    );
    assert_eq!(said.matches("error:").count(), 1, "{said}");

    // The daemon is still up on its previous config: `beat` completes another run.
    std::fs::remove_file(home.path().join(DONE)).expect("clear the marker");
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the running config stopped working after a refused reload"
    );
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_reload_refuses_a_chain_of_64_doubling_constants_and_keeps_serving() {
    // Each link reads the next twice, so the chain's value doubles per link: bounded at
    // 100,000 values, it is one error where it crosses, not a value of 2^64 copies that
    // exhausts the daemon's memory as the reload loads it.
    let home = home_with_tree();
    let daemon = spawn_headless(home.path(), &[]);
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the v2 service never finished a run"
    );
    let n = 64;
    let mut first = 0;
    edit(home.path(), "daemon.afkd", |s| {
        first = s.lines().count() + 1;
        let links: String = (0..n - 1)
            .map(|i| format!("W{i} :: [ W{}, W{0} ]\n", i + 1))
            .collect();
        format!("{s}{links}W{} :: \"✓ 日本\"\n", n - 1)
    });
    let out = run_subcommand(home.path(), "reload");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(1), "{said}");
    // The link `k` over the leaf holds 2^(k+1) - 1 values: the first past 100,000 is the
    // one 16 links over the leaf, 131,071.
    let crossing = n - 1 - 16;
    assert!(
        said.contains(&format!(
            "daemon.afkd:{}:1: error: value larger than 100000 values",
            first + crossing
        )) && said.contains("previous config still active"),
        "the reload names the size error and keeps the old config:\n{said}"
    );
    assert_eq!(said.matches("error:").count(), 1, "{said}");

    // The daemon is still up on its previous config: `beat` completes another run.
    std::fs::remove_file(home.path().join(DONE)).expect("clear the marker");
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the running config stopped working after a refused reload"
    );
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_reload_refuses_1000_constants_reading_one_large_value_and_keeps_serving() {
    // Every read of a constant copies its value, so 1,000 constants that each read one of
    // 65,535 values would hold 65 million as the reload loads them. A load's constants
    // read at most 400,000 values in all: the reload that crosses is refused with one
    // error, and one that reads under the bound applies.
    let home = home_with_tree();
    let daemon = spawn_headless(home.path(), &[]);
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the v2 service never finished a run"
    );
    let fixture = std::fs::read_to_string(config_dir(home.path()).join("daemon.afkd"))
        .expect("read the fixture");
    let first = fixture.lines().count() + 1;
    // `Z0 :: [ Z1, Z1 ]` to `Z15` from line `first`, then `n` constants that read `Z0`.
    let readers = |n: usize| {
        let links: String = (0..15)
            .map(|i| format!("Z{i} :: [ Z{}, Z{0} ]\n", i + 1))
            .collect();
        let reads: String = (0..n).map(|i| format!("Y{i} :: Z0\n")).collect();
        format!("{fixture}{links}Z15 :: \"✓ 日本\"\n{reads}")
    };
    edit(home.path(), "daemon.afkd", |_| readers(1_000));
    let out = run_subcommand(home.path(), "reload");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(1), "{said}");
    // `Z0` holds 65,535 values and the chain reads 131,038: the fifth reader, `Y4`, takes
    // the load's reads past 400,000.
    assert!(
        said.contains(&format!(
            "daemon.afkd:{}:1: error: constants read more than 400000 values in all",
            first + 20
        )) && said.contains("previous config still active"),
        "the reload names the read bound and keeps the old config:\n{said}"
    );
    assert_eq!(said.matches("error:").count(), 1, "{said}");

    // The daemon is still up on its previous config: `beat` completes another run.
    std::fs::remove_file(home.path().join(DONE)).expect("clear the marker");
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the running config stopped working after a refused reload"
    );

    // Four readers read 393,178 values in all, under the bound: the reload applies.
    edit(home.path(), "daemon.afkd", |_| readers(4));
    let out = run_subcommand(home.path(), "reload");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::remove_file(home.path().join(DONE)).expect("clear the marker");
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the reloaded config stopped working"
    );
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_reload_refuses_a_proc_reading_one_large_value_1000_times_and_keeps_serving() {
    // Every read of a constant in code is copied into the program the reload builds, so
    // a proc that reads one of 65,535 values 1,000 times would hold 65 million. It counts
    // against the load's read bound: the reload that crosses is refused with one error,
    // and one that reads under the bound applies.
    let home = home_with_tree();
    let daemon = spawn_headless(home.path(), &[]);
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the v2 service never finished a run"
    );
    let fixture = std::fs::read_to_string(config_dir(home.path()).join("daemon.afkd"))
        .expect("read the fixture");
    let first = fixture.lines().count() + 1;
    // `Z0 :: [ Z1, Z1 ]` to `Z15` from line `first`, then a proc that reads `Z0` `n`
    // times, one read a line from line `first + 17`.
    let reading = |n: usize| {
        let links: String = (0..15)
            .map(|i| format!("Z{i} :: [ Z{}, Z{0} ]\n", i + 1))
            .collect();
        let reads = "  x = Z0\n".repeat(n - 1);
        format!(
            "{fixture}{links}Z15 :: \"✓ 日本\"\nheavy :: proc() {{\n  x := Z0\n{reads}  \
             if x == [ ] {{\n    $ echo hi\n  }}\n}}\n"
        )
    };
    edit(home.path(), "daemon.afkd", |_| reading(1_000));
    let out = run_subcommand(home.path(), "reload");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(1), "{said}");
    // `Z0` holds 65,535 values and the chain reads 131,038: the fifth read takes the
    // load's reads past 400,000.
    assert!(
        said.contains(&format!(
            "daemon.afkd:{}:7: error: constants read more than 400000 values in all",
            first + 21
        )) && said.contains("previous config still active"),
        "the reload names the read bound and keeps the old config:\n{said}"
    );
    assert_eq!(said.matches("error:").count(), 1, "{said}");

    // The daemon is still up on its previous config: `beat` completes another run.
    std::fs::remove_file(home.path().join(DONE)).expect("clear the marker");
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the running config stopped working after a refused reload"
    );

    // Four reads read 393,178 values in all, under the bound: the reload applies.
    edit(home.path(), "daemon.afkd", |_| reading(4));
    let out = run_subcommand(home.path(), "reload");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::remove_file(home.path().join(DONE)).expect("clear the marker");
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the reloaded config stopped working"
    );
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The address space the capped daemon below gets: 640 MiB. Measured with one malloc
/// arena, it takes 62 MB before the reload and peaks at 333 MB through it; holding maps as
/// `BTreeMap`s and every literal's spare room, the same reload peaked at 854 MB and
/// aborted.
const DAEMON_SPACE: libc::rlim_t = 640 << 20;

#[test]
fn a_reload_of_5000_nested_map_constants_applies_in_a_capped_daemon_and_keeps_serving() {
    // A reload loads on the daemon's main thread, so a load that runs out of memory takes
    // the daemon down. 5,000 map literals nested 100 deep, 505,000 values that read
    // nothing, load inside the cap, and the service the reload adds reads a leaf of one.
    let home = home_with_tree();
    let daemon = spawn_headless_capped(home.path(), &[], DAEMON_SPACE);
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the v2 service never finished a run"
    );
    edit(home.path(), "daemon.afkd", |s| {
        let line = format!("{}1{}\n", "{ a: ".repeat(100), " }".repeat(100));
        let mut s = s.to_string();
        for i in 0..5_000 {
            s += &format!("X{i} :: {line}");
        }
        s += &format!("DEEP :: X4999{}\n", r#"["a"]"#.repeat(100));
        s += "\nmapped :: service(manual) {\n  on_run(run: core.Run) {\n    $ echo #{DEEP} ✓ 日本 > mapped.txt\n  }\n}\n";
        s
    });
    let out = run_subcommand(home.path(), "reload");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(
        said.contains("1 added"),
        "the reload added `mapped`:\n{said}"
    );

    // A service a reload adds starts stopped.
    for verb in ["start", "run"] {
        let out = run_subcommand_args(home.path(), &[verb, "mapped"]);
        assert_eq!(out.status.code(), Some(0), "afkd {verb}: {out:?}");
    }
    let mapped = home.path().join("mapped.txt");
    assert!(wait_for(&mapped, BUDGET), "mapped never ran");
    let read = || std::fs::read_to_string(&mapped).unwrap_or_default();
    let deadline = std::time::Instant::now() + BUDGET;
    while read().is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(read(), "1 ✓ 日本\n");

    // The daemon serves on: `beat` runs again.
    std::fs::remove_file(home.path().join(DONE)).expect("clear the marker");
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the daemon stopped working after the reload"
    );
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A proto 2 provider as its author ships it, unscoped: a handle type, a claiming main
/// trigger with typed settings and slots either side of the run, a second trigger, a
/// worker, an action taking the handle, a value and a withable (docs/plugins.md, "Manifest
/// v2").
const KANBAN_V2: &str = r#"name = "kanban"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://example.com/afkd-kanban"
exec = "afkd-kanban"

[[handle]]
name = "Card"
field = [ { name = "title", type = "string" } ]

[[kind]]
name = "card"
role = "trigger"
main = true
claims = true

  [[kind.setting]]
  name = "board"
  type = "string"
  required = true

  [[kind.setting]]
  name = "discuss_with"
  type = "enum"
  values = ["owner", "anyone"]
  default = "owner"

  [[kind.slot]]
  name = "on_run"
  param = [ { name = "run", type = "afkd.Run" }, { name = "card", type = "Card" } ]

  [[kind.slot]]
  name = "on_claim"
  when = "pre"
  param = [ { name = "card", type = "Card" } ]

  [[kind.slot]]
  name = "on_done"
  when = "post"
  param = [
    { name = "run", type = "afkd.Run" },
    { name = "card", type = "Card" },
    { name = "outcome", type = "afkd.Outcome" },
  ]

[[kind]]
name = "pr"
role = "trigger"

  [[kind.setting]]
  name = "repo"
  type = "string"
  required = true

  [[kind.slot]]
  name = "on_run"
  param = [ { name = "run", type = "afkd.Run" } ]

[[kind]]
name = "fast"
role = "worker"

[[action]]
name = "move_to"

  [[action.param]]
  name = "card"
  type = "Card"
  required = true

  [[action.param]]
  name = "list"
  type = "string"
  required = true

[[withable]]
name = "lock"
"#;

#[test]
fn an_unscoped_proto_2_plugin_installs_under_local_and_types_the_file_importing_it() {
    // `afkd install ./kanban` → `@local/kanban` (lang-v2 §16.2), listed as a v2 config
    // writes each thing it provides, and its manifest types the service that imports it:
    // an enum word outside its `values` is `validate`'s error, whole.
    let home = home_with_tree();
    let source = home.path().join("sources").join("kanban");
    std::fs::create_dir_all(&source).expect("mk the source");
    std::fs::write(source.join("afkd-plugin.toml"), KANBAN_V2).expect("write the manifest");
    std::fs::write(source.join("afkd-kanban"), "#!/bin/sh\nexec cat\n").expect("write exec");

    let out = run_subcommand_args(home.path(), &["install", "sources/kanban"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("Installed @local/kanban 0.1.0 (provider)"),
        "{stdout}"
    );
    let placed = config_dir(home.path()).join("plugins/@local/kanban");
    assert!(
        placed.join("afkd-plugin.toml").is_file(),
        "placed under @local"
    );
    assert!(!config_dir(home.path()).join("plugins/kanban").exists());

    let out = run_subcommand(home.path(), "plugins");
    let listing = String::from_utf8_lossy(&out.stdout);
    let row = listing
        .lines()
        .find(|line| line.starts_with("@local/kanban "))
        .unwrap_or_else(|| panic!("no @local/kanban row:\n{listing}"));
    assert!(
        row.contains(
            "service kanban, service kanban.pr, agent kanban.fast, action kanban.move_to, \
             withable kanban.lock"
        ),
        "{row}"
    );

    edit(home.path(), "daemon.afkd", |s| {
        let s = s.replacen(
            "import \"tools\"\n",
            "import \"tools\"\nimport \"@local/kanban\"\n",
            1,
        );
        format!(
            "{s}\ncards :: service(kanban) {{\n  board        \"Sprint — 監視\"\n  \
             discuss_with anyon\n  on_run(run: core.Run, card: kanban.Card) {{\n    $ make\n  }}\n}}\n"
        )
    });
    let out = run_subcommand(home.path(), "validate");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
    assert_eq!(
        stderr,
        concat!(
            "daemon.afkd:19:16: error: discuss_with has no value \"anyon\"\n",
            "  discuss_with anyon\n",
            "               ^^^^^\n",
            "  hint: did you mean \"anyone\"?\n",
            "  note: discuss_with takes owner or anyone\n",
        )
    );

    let out = run_subcommand_args(home.path(), &["uninstall", "@local/kanban"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !config_dir(home.path()).join("plugins/@local").exists(),
        "the emptied @local scope is reaped"
    );
}

#[test]
fn a_release_whose_on_claim_takes_the_run_is_refused_and_so_is_a_config_on_claim_that_takes_it() {
    // A tracker release that still declares `on_claim` as `(afkd.Run, Card)` is refused by
    // `afkd install`, and nothing is placed; the release declaring `(Card)` installs. A
    // config's `on_claim` is passed the card and no run: the old head, `afkd.Run` spelling
    // and all, is `validate`'s error with the whole head to write, and the new head
    // validates. The old manifest hand-placed over the installed one is then `validate`'s
    // fault at that manifest, with the sentence install refused it with.
    let refused = "declares slot `on_claim` on kind `card` taking (run: core.Run, card: \
                   kanban.Card); afkd passes a slot run before the run of a claiming kind (its \
                   item's handle), and no run: none exists yet";
    let home = home_with_tree();
    let source = home.path().join("sources").join("kanban");
    std::fs::create_dir_all(&source).expect("mk the source");
    let released = KANBAN_V2.replace(
        "  param = [ { name = \"card\", type = \"Card\" } ]\n",
        "  param = [ { name = \"run\", type = \"afkd.Run\" }, { name = \"card\", type = \"Card\" } ]\n",
    );
    assert_ne!(released, KANBAN_V2, "the release declares the run");
    std::fs::write(source.join("afkd-plugin.toml"), &released).expect("write the manifest");
    std::fs::write(source.join("afkd-kanban"), "#!/bin/sh\nexec cat\n").expect("write exec");
    let installed = config_dir(home.path()).join("plugins/@local/kanban");
    let out = run_subcommand_args(home.path(), &["install", "sources/kanban"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
    assert!(stderr.contains(refused), "{stderr}");
    assert!(!installed.exists(), "a refused release places nothing");

    std::fs::write(source.join("afkd-plugin.toml"), KANBAN_V2).expect("write the manifest");
    let out = run_subcommand_args(home.path(), &["install", "sources/kanban"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let service = |head: &str| {
        format!(
            "\ncards :: service(kanban) {{\n  board \"Sprint — 監視 ✓\"\n  {head} {{\n    \
             kanban.move_to(card, \"In Progress — 進行中\")\n    $ echo \"claimed #{{card.key}}: \
             #{{card.title}}\"\n  }}\n  on_run(run: core.Run, card: kanban.Card) {{\n    $ make\n  \
             }}\n}}\n"
        )
    };
    let original = std::fs::read_to_string(config_dir(home.path()).join("daemon.afkd"))
        .expect("read daemon.afkd");
    let with = |head: &str| {
        let s = original.replacen(
            "import \"tools\"\n",
            "import \"tools\"\nimport \"@local/kanban\"\n",
            1,
        );
        std::fs::write(
            config_dir(home.path()).join("daemon.afkd"),
            format!("{s}{}", service(head)),
        )
        .expect("write daemon.afkd");
    };

    with("on_claim(run: afkd.Run, card: kanban.Card)");
    let out = run_subcommand(home.path(), "validate");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
    assert!(
        stderr.contains(concat!(
            "error: on_claim under service(kanban) takes no run: it runs before any run exists\n",
            "  on_claim(run: afkd.Run, card: kanban.Card) {\n",
            "           ^^^^^^^^^^^^^\n",
            "  hint: write on_claim(card: kanban.Card)\n",
        )),
        "{stderr}"
    );

    with("on_claim(card: kanban.Card)");
    let out = run_subcommand(home.path(), "validate");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let manifest = installed.join("afkd-plugin.toml");
    std::fs::write(&manifest, &released).expect("write the old manifest");
    let out = run_subcommand(home.path(), "validate");
    let card = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(1), "{card}");
    assert!(card.contains(refused), "{card}");
    assert!(
        card.contains(&manifest.display().to_string()),
        "the fault is not located at the manifest: {card}"
    );
}

#[test]
fn a_manifest_declaring_a_value_is_refused_at_install_and_by_validate() {
    // A plugin exposes no values (lang-v2 §16.3): `afkd install` refuses a release whose
    // manifest declares `[[value]]`, and places nothing; the release without one installs.
    // The valued manifest hand-placed over the installed one is then `validate`'s fault at
    // that manifest, with the sentence install refused it with, not a warning that the
    // table is ignored.
    let refused = "declares `[[value]]` `me`, `自分`, but plugins expose no values; give \
                   \"myself\" as an action parameter's `default`, or as an action that takes \
                   no argument";
    let home = home_with_tree();
    let source = home.path().join("sources").join("kanban");
    std::fs::create_dir_all(&source).expect("mk the source");
    let valued = format!(
        "{KANBAN_V2}\n[[value]]\nname = \"me\"\ntype = \"string\"\n\n[[value]]\nname = \
         \"自分\"\ntype = \"string\"\n"
    );
    std::fs::write(source.join("afkd-plugin.toml"), &valued).expect("write the manifest");
    std::fs::write(source.join("afkd-kanban"), "#!/bin/sh\nexec cat\n").expect("write exec");
    let installed = config_dir(home.path()).join("plugins/@local/kanban");
    let out = run_subcommand_args(home.path(), &["install", "sources/kanban"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
    assert!(stderr.contains(refused), "{stderr}");
    assert!(!installed.exists(), "a refused release places nothing");

    std::fs::write(source.join("afkd-plugin.toml"), KANBAN_V2).expect("write the manifest");
    let out = run_subcommand_args(home.path(), &["install", "sources/kanban"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let out = run_subcommand(home.path(), "validate");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let manifest = installed.join("afkd-plugin.toml");
    std::fs::write(&manifest, &valued).expect("write the valued manifest");
    let out = run_subcommand(home.path(), "validate");
    let card = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(1), "{card}");
    assert!(card.contains(refused), "{card}");
    assert!(
        card.contains(&manifest.display().to_string()),
        "the fault is not located at the manifest: {card}"
    );
    assert!(!card.contains("is ignored"), "{card}");
}
