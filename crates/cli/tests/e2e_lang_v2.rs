//! End-to-end config language v2 (ADR-0083 step 15): the real `afkd` binary
//! on a v2 package tree, `tests/fixtures/v2/`, seeded as a temp home's config directory.
//!
//! The tree is two packages, and no file has a `package` line: each directory names its
//! package. `main`'s entry file, `daemon.afk` (a `#!` line and `//` comments above its import:
//! a `#!` line still opens a v2 file), imports `tools`, whose interval service `tools.beat`
//! calls a proc with a unicode, spaced and quoted argument, reads the `run` its slot is
//! passed, branches on an `sh` result both ways across two runs, and runs a command under a
//! `with env.vars` overlay.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::common::*;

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

/// Rewrites `<config dir>/<rel>` through `edit`, asserting the edit changed something.
fn edit(home: &Path, rel: &str, edit: impl FnOnce(&str) -> String) {
    let path = config_dir(home).join(rel);
    let before = std::fs::read_to_string(&path).expect("read the fixture");
    let after = edit(&before);
    assert_ne!(before, after, "the edit to {rel} applied");
    std::fs::write(&path, after).expect("write the fixture");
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

    // The trace: the proc call is a `workflow` node written as the call is, its `$` line a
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
    let proc_node = opened("workflow", "tools.say(\"héllo wörld ✓ 'q' 日本\")")
        .expect("the proc call is traced");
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
    // `import "tools" as kit` renames the package in `daemon.afk` only: main's service
    // calls `kit.say`, and every run directory and trace still names `tools.<name>`
    // (§3.6). The relay marks the run once `tools.beat` has left its marker, so both
    // services have run when the daemon drains.
    let home = home_with_tree();
    edit(home.path(), "daemon.afk", |s| {
        let s = s
            .replacen("import \"tools\"\n", "import \"tools\" as kit\n", 1)
            .replacen(
                "import \"svc:manual\"\n",
                "import \"svc:interval\"; import \"svc:manual\"\n",
                1,
            );
        format!(
            "{s}\nrelay :: service(interval) {{\n  every     100ms\n  keep_runs Always\n\n  on_run proc(run: afkd.Run) {{\n    kit.say(\"main 日本 — relay ✓\")\n    seen := $ test -f {DONE}\n    match seen {{\n      Ok(_) => $ touch relay.marker\n      Err(_) => {{ }}\n    }}\n  }}\n}}\n"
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
        .filter_map(|e| e["label"].as_str().map(str::to_owned))
        .collect();
    assert!(
        labels
            .iter()
            .any(|l| l == "tools.say(\"main 日本 — relay ✓\")"),
        "{labels:?}"
    );
    assert!(!traces.contains("kit.say"), "{traces}");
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
    edit(home.path(), "daemon.afk", |s| {
        let mut s = s.replacen(
            "import \"afkd\"\n",
            "import \"afkd\"\nimport \"std:int\"\n",
            1,
        );
        for i in 0..links {
            let _ = writeln!(s, "C{i} :: C{} + 1", i + 1);
        }
        let _ = writeln!(s, "C{links} :: 0\n\nchained :: service(manual) {{\n  on_run proc(run: afkd.Run) {{\n    $ echo #{{int.to_str(C0)}} ✓ 日本 > chained.txt\n  }}\n}}");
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

    // The reloaded service holds the chain's value. A service a reload adds starts with
    // it; `start` answers `already running` once the reload armed it.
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
    edit(home.path(), "daemon.afk", |s| {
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
            "daemon.afk:{line}:265: error: nesting deeper than 256"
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

/// A service whose slot builds a chain of 256 nodes and walks it with a proc that calls itself
/// once for each node, in a `for` and an `if` as a walk of a tree is written.
const WALKER: &str = r#"
Node :: struct {
  name: str,
  children: list[Node],
}

walk :: proc(node: Node) -> int {
  mut total := 0
  for child in node.children {
    if child.name != "" && len(child.children) >= 0 {
      total = total + walk(child)
    }
  }
  total + 1
}

walker :: service(manual) {
  on_run proc(run: afkd.Run) {
    mut root := Node{ name: "葉", children: [] }
    for i in 1..<256 {
      root = Node{ name: "n#{int.to_str(i)}", children: [ root ] }
    }
    $ echo nodes #{int.to_str(walk(root))} ✓ 日本 > walked.txt
  }
}
"#;

#[test]
fn a_service_walks_a_chain_by_calling_itself_up_to_the_depth_limit() {
    // A slot runs on its service's lifecycle thread, whose stack holds the 256 calls a run
    // may have open at once; an overflow there would abort the daemon.
    let home = home_with_tree();
    let daemon = spawn_headless(home.path(), &[]);
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the v2 service never finished a run"
    );
    edit(home.path(), "daemon.afk", |s| {
        let s = s.replacen(
            "import \"afkd\"\n",
            "import \"afkd\"\nimport \"std:int\"\n",
            1,
        );
        format!("{s}{WALKER}")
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
        "the reload added `walker`:\n{said}"
    );

    // A service a reload adds starts with it; `start` answers `already running` once the
    // reload armed it.
    for verb in ["start", "run"] {
        let out = run_subcommand_args(home.path(), &[verb, "walker"]);
        assert_eq!(out.status.code(), Some(0), "afkd {verb}: {out:?}");
    }
    let walked = home.path().join("walked.txt");
    assert!(wait_for(&walked, BUDGET), "walker never ran");
    let read = || std::fs::read_to_string(&walked).unwrap_or_default();
    let deadline = std::time::Instant::now() + BUDGET;
    while read().is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(read(), "nodes 256 ✓ 日本\n");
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
fn a_dollar_line_passes_a_hostile_value_inside_quotes_as_data() {
    // A `#{…}` inside the author's `"…"` or `'…'` is text of that quoted word: the run log
    // shows the command as `/bin/sh` got it, the value escaped for its quote, and the program
    // printing the value as it is, with nothing in it run.
    let dir = dir_with_tree(
        r#"hostile :: service(interval) {
  every     100ms
  keep_runs Always

  on_run proc(run: afkd.Run) {
    msg := "it's $(touch pwned) `echo INJECTED` \"q\" \\ 日本"
    x := "a b; touch pwned; echo INJECTED 'c'"
    $ printf '[%s]\n' "tests failed: #{msg}"
    $ printf '[%s]\n' '日本 #{x}'
    $ touch done.marker
  }
}
"#,
        &[],
    );
    let out = run_observing(dir.path(), DONE);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    let logs: String = run_logs(dir.path(), "hostile")
        .iter()
        .map(|log| std::fs::read_to_string(log).expect("read a run.log"))
        .collect();
    for line in [
        r#"[hostile]   $ printf '[%s]\n' "tests failed: it's \$(touch pwned) \`echo INJECTED\` \"q\" \\ 日本""#,
        r"[hostile]   $ printf '[%s]\n' '日本 a b; touch pwned; echo INJECTED '\''c'\'''",
        r#"[printf] [tests failed: it's $(touch pwned) `echo INJECTED` "q" \ 日本]"#,
        "[printf] [日本 a b; touch pwned; echo INJECTED 'c']",
    ] {
        assert!(logs.contains(line), "no `{line}` in the run logs:\n{logs}");
    }
    assert!(!logs.contains("] INJECTED"), "a value ran:\n{logs}");
    assert!(
        !dir.path().join("pwned").exists(),
        "a value ran `touch pwned`:\n{logs}"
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
    // nothing, load inside the cap, and the service the reload adds reads a leaf of one, a
    // key at a time, since each key read is a `V?`.
    let home = home_with_tree();
    let daemon = spawn_headless_capped(home.path(), &[], DAEMON_SPACE);
    assert!(
        wait_for(&home.path().join(DONE), BUDGET),
        "the v2 service never finished a run"
    );
    edit(home.path(), "daemon.afk", |s| {
        let line = format!("{}1{}\n", "{ a: ".repeat(100), " }".repeat(100));
        let mut s = s.replacen(
            "import \"afkd\"\n",
            "import \"afkd\"\nimport \"std:int\"\n",
            1,
        );
        for i in 0..5_000 {
            let _ = write!(s, "X{i} :: {line}");
        }
        s += "\nmapped :: service(manual) {\n  on_run proc(run: afkd.Run) {\n";
        for i in 1..=100 {
            let base = if i == 1 {
                "X4999".to_owned()
            } else {
                format!("a{}", i - 1)
            };
            let _ = writeln!(s, "    a{i} := {base}[\"a\"] ?? fail(\"no key a\")");
        }
        s += "    $ echo #{int.to_str(a100)} ✓ 日本 > mapped.txt\n  }\n}\n";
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

    // A service a reload adds starts with it; `start` answers `already running` once the
    // reload armed it.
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

/// A package `<name>/webapp` whose interval service `build_service` calls its own package's
/// proc, writes the branch of its run's `git.worktree` into its run's scratch dir, and then
/// marks `<name>.marker` so it runs once.
fn webapp_package(name: &str) -> String {
    format!(
        r#"import "afkd"; import "std:git"; import "svc:interval"

say :: proc() {{
  $ echo proc of {name}
}}

build_service :: service(interval) {{
  every     100ms
  keep_runs Always

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f {name}.marker") {{
      Ok(_) => {{
        say()
        with git.worktree("HEAD") {{
          $ git branch --show-current > #{{run.scratch_dir}}/branch.txt
        }}
        $ touch {name}.marker
      }}
      Err(_) => {{ }}
    }}
  }}
}}
"#
    )
}

/// What `service`'s kept runs hold: every run log joined, and each branch a run wrote.
fn webapp_runs(home: &Path, service: &str) -> (String, Vec<String>) {
    let logs = run_logs(home, service);
    let text = logs
        .iter()
        .map(|log| std::fs::read_to_string(log).expect("read a run.log"))
        .collect();
    let branches = logs
        .iter()
        .filter_map(|log| std::fs::read_to_string(log.with_file_name("branch.txt")).ok())
        .map(|branch| branch.trim_end().to_owned())
        .collect();
    (text, branches)
}

#[test]
fn two_packages_ending_alike_run_under_their_whole_paths() {
    // `harbor/webapp` and `wharf/webapp` are two packages of one configuration: each
    // service runs under its own path, in a run directory and on a branch of its own, and a
    // root package beside them keeps its one segment.
    if !git_available() {
        eprintln!("SKIP e2e_lang_v2: `git` not found on PATH (the lang and system unit tests remain the proof).");
        return;
    }
    let home = dir_with_config(
        "import \"harbor/webapp\"\nimport \"wharf/webapp\" as wharf_webapp\nimport \"shared\"\n",
    );
    write_sibling(
        home.path(),
        "harbor/webapp/app.afk",
        &webapp_package("harbor"),
    );
    write_sibling(
        home.path(),
        "wharf/webapp/app.afk",
        &webapp_package("wharf"),
    );
    write_sibling(
        home.path(),
        "shared/shared.afk",
        "import \"afkd\"; import \"svc:interval\"\n\nwatch :: service(interval) {\n  every     100ms\n  keep_runs Always\n\n  on_run proc(run: afkd.Run) {\n    match sh(\"test -f harbor.marker && test -f wharf.marker\") {\n      Ok(_) => {\n        $ touch done.marker\n      }\n      Err(_) => { }\n    }\n  }\n}\n",
    );
    git_init_repo(home.path());

    let validate = run_subcommand(home.path(), "validate");
    let stderr = String::from_utf8_lossy(&validate.stderr);
    assert_eq!(validate.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(stderr, "", "two packages ending alike load clean");

    let out = run_observing(home.path(), DONE);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");

    let runs = runs_root(home.path());
    assert!(
        !runs.join("webapp.build_service").exists(),
        "no run dir named by the leaf"
    );
    for (service, own, other) in [
        ("harbor/webapp.build_service", "harbor", "wharf"),
        ("wharf/webapp.build_service", "wharf", "harbor"),
    ] {
        assert!(runs.join(service).is_dir(), "no run dir for {service}");
        let (logs, branches) = webapp_runs(home.path(), service);
        assert!(
            logs.contains(&format!("proc of {own}")),
            "{service} called its own package's proc:\n{logs}"
        );
        assert!(
            !logs.contains(&format!("proc of {other}")),
            "{service} reached the other package's proc:\n{logs}"
        );
        let prefix = format!("afkd/run/{service}/");
        assert!(
            branches.iter().any(|branch| branch
                .strip_prefix(&prefix)
                .is_some_and(|token| !token.is_empty() && !token.contains('/'))),
            "no branch `{prefix}<token>` among {branches:?}"
        );
    }
    assert!(
        !run_logs(home.path(), "shared.watch").is_empty(),
        "the root package's service runs as `shared.watch`"
    );

    let listed = run_subcommand_args(home.path(), &["runs"]);
    let table = String::from_utf8_lossy(&listed.stdout);
    assert_eq!(listed.status.code(), Some(0), "{table}");
    for service in [
        "harbor/webapp.build_service",
        "wharf/webapp.build_service",
        "shared.watch",
    ] {
        assert!(
            table.contains(service),
            "`afkd runs` lists {service}:\n{table}"
        );
    }
}
