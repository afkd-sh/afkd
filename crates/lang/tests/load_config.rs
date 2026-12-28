//! `load_config_from`: a tree loaded into the collecting load's outcome, each
//! diagnostic carried rendered in the §16.2 shape — the load's and the checker's, and a
//! lowering error too — and the files it read listed `main` first, with every plugin import
//! they write. An entry that is missing or not named `.afk` is refused before anything
//! is read.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use afkd_lang::{
    load_config_from, AgentDecl, ConfigError, ConfigOptions, ImportEdge, Lint, LintFinding,
    LoadOutcome, PluginSchema, Schemas, Span, Tests, Tree, WantEdit,
};

use crate::support;

/// No plugin is installed; every skill resolves; the agent kinds are claude's and codex's.
struct NoPlugins;

impl Schemas for NoPlugins {
    fn plugin(&self, _: &str) -> Option<&PluginSchema> {
        None
    }

    fn has_skill(&self, _: &str) -> bool {
        true
    }

    fn agents(&self) -> &'static [AgentDecl] {
        support::agents()
    }
}

/// `files` written under a fresh directory, loaded from its `daemon.afk`.
fn load(files: &[(&str, &str)]) -> (tempfile::TempDir, LoadOutcome) {
    load_entry(files, "daemon.afk")
}

/// `files` written under a fresh directory, loaded from the entry file `entry`.
fn load_entry(files: &[(&str, &str)], entry: &str) -> (tempfile::TempDir, LoadOutcome) {
    load_entry_as(files, entry, false)
}

/// `files` written under a fresh directory, loaded from the entry file `entry`, run by
/// hand when `by_hand` (§3.7).
fn load_entry_as(
    files: &[(&str, &str)],
    entry: &str,
    by_hand: bool,
) -> (tempfile::TempDir, LoadOutcome) {
    let dir = tempfile::tempdir().expect("a temp dir");
    for (rel, text) in files {
        let path = dir.path().join(rel);
        fs::create_dir_all(path.parent().expect("a parent")).expect("mk a package dir");
        fs::write(path, text).expect("write a config file");
    }
    let env = |_: &str| None;
    let outcome = load_config_from(
        Tree::Disk,
        &dir.path().join(entry),
        &ConfigOptions {
            installed: &[],
            schemas: &NoPlugins,
            env: &env,
            hostname: &|| "build-01".to_owned(),
            zone: None,
            by_hand,
            tests: Tests::Skip,
        },
    );
    (dir, outcome)
}

/// `files` held in memory, keyed by their path from the config root, loaded from `entry`.
fn load_memory(files: &[(&str, &str)], entry: &str) -> LoadOutcome {
    let files: BTreeMap<String, String> = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
        .collect();
    let env = |_: &str| None;
    load_config_from(
        Tree::Memory(&files),
        Path::new(entry),
        &ConfigOptions {
            installed: &[],
            schemas: &NoPlugins,
            env: &env,
            hostname: &|| "build-01".to_owned(),
            zone: None,
            by_hand: false,
            tests: Tests::Skip,
        },
    )
}

/// The one finding a refused entry gives: the error, and that nothing was read.
#[track_caller]
fn refused(outcome: LoadOutcome) -> ConfigError {
    assert!(outcome.stopped_early, "a refused entry stops the load");
    assert!(outcome.config.is_none(), "a refused entry yields no config");
    assert!(
        outcome.files.is_empty() && outcome.imports.is_empty(),
        "a refused entry reads no file or import"
    );
    assert!(outcome.lints.is_empty(), "{:?}", outcome.lints);
    let [finding] = <[_; 1]>::try_from(outcome.errors).expect("exactly one finding");
    assert!(
        finding.error.is_fatal(),
        "a refused entry's finding is fatal"
    );
    finding.error
}

const MAIN: &str =
    "import \"afkd\"; import \"svc:manual\"\n\nimport \"tools\"\n\nhello :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ echo 日本\n  }\n}\n";
const TOOLS: &str =
    "import \"afkd\"; import \"svc:interval\"\n\nbeat :: service(interval) {\n  every 1h\n  on_run proc(_run: afkd.Run) {\n    $ echo beat\n  }\n}\n";

#[test]
fn a_clean_tree_lowers_and_lists_main_first() {
    let (dir, outcome) = load(&[
        ("daemon.afk", MAIN),
        ("tools/tools.afk", TOOLS),
        ("aaa.afk", "\n"),
        ("aa/stray.afk", "\n"),
    ]);
    let root = dir.path();
    // `main`'s files lead, the entry file first even where a sibling sorts ahead of it;
    // an imported package follows; the unimported `stray` is not loaded.
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert_eq!(
        outcome.files,
        [
            root.join("daemon.afk"),
            root.join("aaa.afk"),
            root.join("tools/tools.afk")
        ]
    );
    assert!(!outcome.stopped_early);
    let config = outcome.config.expect("a clean tree lowers");
    let groups: Vec<(&str, &str)> = config
        .services
        .iter()
        .map(|s| (s.name.as_str(), s.group.as_str()))
        .collect();
    assert_eq!(groups, [("hello", ""), ("tools.beat", "tools")]);
}

#[test]
fn a_nested_package_lowers_under_its_whole_path() {
    // No `package` line anywhere: the root is main, `shared/` is `shared` and
    // `clients/acme/` is `clients/acme`, so the services are `shared.x` and
    // `clients/acme.y`, each in its package's group.
    let (dir, outcome) = load(&[
        (
            "daemon.afk",
            "import \"shared\"; import \"afkd\"; import \"svc:manual\"\nimport \"clients/acme\"\n\nhello :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ echo 監視\n  }\n}\n",
        ),
        (
            "shared/queues.afk",
            "import \"afkd\"; import \"svc:manual\"\nx :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ echo shared\n  }\n}\n",
        ),
        (
            "clients/acme/請求.afk",
            "import \"afkd\"; import \"svc:interval\"\ny :: service(interval) {\n  every 1h\n  description \"Acme — 請求書の送付\"\n  on_run proc(_run: afkd.Run) {\n    $ echo acme\n  }\n}\n",
        ),
    ]);
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert!(outcome.lints.is_empty(), "{:?}", outcome.lints);
    let root = dir.path();
    assert_eq!(
        outcome.files,
        [
            root.join("daemon.afk"),
            root.join("clients/acme/請求.afk"),
            root.join("shared/queues.afk")
        ]
    );
    let config = outcome.config.expect("a clean tree lowers");
    let groups: Vec<(&str, &str)> = config
        .services
        .iter()
        .map(|s| (s.name.as_str(), s.group.as_str()))
        .collect();
    assert_eq!(
        groups,
        [
            ("clients/acme.y", "clients/acme"),
            ("hello", ""),
            ("shared.x", "shared")
        ]
    );
}

#[test]
fn a_warning_is_carried_as_its_rules_finding_at_its_file() {
    let (dir, outcome) = load(&[
        ("daemon.afk", MAIN),
        ("tools/tools.afk", TOOLS),
        ("媒体.afk", "hold :: queue { capacity 0 }\n"),
        // A service joins the paused queue, so the queue is named.
        (
            "held.afk",
            "import \"afkd\"; import \"svc:manual\"\n\nheld :: service(manual) {\n  queue hold\n  on_run proc(_run: afkd.Run) {\n    $ echo 保留\n  }\n}\n",
        ),
    ]);
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert!(outcome.config.is_some());
    let [LintFinding {
        lint,
        file,
        rendered,
        json,
    }] = outcome.lints.as_slice()
    else {
        panic!("one lint finding: {:?}", outcome.lints)
    };
    assert_eq!(*lint, Lint::PausedQueue);
    assert_eq!(*file, dir.path().join("媒体.afk"));
    // The rule's name leads the message, in the text form and the JSON one.
    assert!(
        rendered.starts_with(
            "媒体.afk:1:26: warning: paused-queue: queue \"hold\" is paused at capacity 0\n"
        ),
        "{rendered}"
    );
    assert!(json.contains("\"severity\":\"warning\""), "{json}");
    assert!(
        json.contains("\"message\":\"paused-queue: queue \\\"hold\\\" is paused"),
        "{json}"
    );
}

#[test]
fn every_error_comes_back_in_file_order() {
    let (dir, outcome) = load(&[
        (
            "daemon.afk",
            "import \"afkd\"; import \"svc:manual\"\n\nimport \"tools\"\n\nhello :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    _n := 1 + \"x\"\n  }\n}\n",
        ),
        (
            "tools/tools.afk",
            "import \"afkd\"; import \"svc:interval\"\n\nbeat :: service(interval) {\n  evrey 1h\n  on_run proc(run: afkd.Run) {\n    $ echo beat\n  }\n}\n",
        ),
    ]);
    assert!(outcome.config.is_none());
    let located: Vec<(String, Option<usize>)> = outcome
        .errors
        .iter()
        .map(|f| (f.location(), f.error.line()))
        .collect();
    let root = dir.path();
    assert_eq!(
        located,
        [
            (format!("{}:7", root.join("daemon.afk").display()), Some(7)),
            (
                format!("{}:4", root.join("tools/tools.afk").display()),
                Some(4)
            ),
        ]
    );
    let ConfigError::Lang { rendered, .. } = &outcome.errors[1].error else {
        panic!("an unexpected fault: {:?}", outcome.errors[1])
    };
    assert!(
        rendered.starts_with("tools/tools.afk:4:3: error: unknown setting \"evrey\""),
        "{rendered}"
    );
    assert!(
        rendered.contains("hint: did you mean \"every\"?"),
        "{rendered}"
    );
}

#[test]
fn every_plugin_import_is_recorded_at_its_file_and_line_errors_or_not() {
    // Nothing is installed, so each import is also a load error: the edges are recorded
    // regardless, since a file that imports a plugin still imports it. `as` names the
    // plugin no differently, and a std or package import is not a plugin import.
    let (dir, outcome) = load(&[
        (
            "daemon.afk",
            "import \"afkd\"; import \"svc:manual\"\n\nimport \"@local/notes\"\nimport \"tools\"\n\n// 日本語のコメント\nhello :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ echo hi\n  }\n}\n",
        ),
        (
            "tools/tools.afk",
            "import \"afkd\"\n\n\nimport \"@acme/linear-tracker\" as tracker\nimport \"@local/notes\"\n",
        ),
    ]);
    assert!(
        !outcome.errors.is_empty(),
        "an uninstalled plugin is a load error"
    );
    assert!(outcome.config.is_none());
    let root = dir.path();
    let edge = |file: &str, line, plugin: &str| ImportEdge {
        file: root.join(file),
        line,
        plugin: plugin.to_owned(),
    };
    assert_eq!(
        outcome.imports,
        [
            edge("daemon.afk", 3, "@local/notes"),
            edge("tools/tools.afk", 4, "@acme/linear-tracker"),
            edge("tools/tools.afk", 5, "@local/notes"),
        ]
    );
}

#[test]
fn a_loaded_config_lists_each_imported_plugin_once_sorted() {
    // Two plugins are imported across two files, `@local/notes` by both: the config names
    // each install once, in name order, whichever file wrote it first.
    let dir = support::config_dir(&[
        (
            "daemon.afk",
            "import \"afkd\"; import \"svc:manual\"\n\nimport \"@local/notes\"\nimport \"tools\"\n\nhello :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ echo hi\n  }\n}\n",
        ),
        (
            "tools/tools.afk",
            "import \"afkd\"\n\nimport \"@acme/bare\"\nimport \"@local/notes\"\n",
        ),
    ]);
    let installed = [
        support::provider(dir.path(), "@local/notes"),
        support::provider(dir.path(), "@acme/bare"),
    ];
    let env = |_: &str| None;
    let outcome = load_config_from(
        Tree::Disk,
        &dir.path().join("daemon.afk"),
        &ConfigOptions {
            installed: &installed,
            schemas: &NoPlugins,
            env: &env,
            hostname: &|| "build-01".to_owned(),
            zone: None,
            by_hand: false,
            tests: Tests::Skip,
        },
    );
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert_eq!(outcome.imports.len(), 3, "the edges keep every import");
    let config = outcome.config.expect("the tree lowers");
    assert_eq!(config.plugin_imports, ["@acme/bare", "@local/notes"]);
}

#[test]
fn a_lowering_error_renders_in_the_18_1_shape() {
    // Text the runtime would read as a run reference checks clean but cannot be lowered;
    // it still comes back with its file's source line and carets.
    let (dir, outcome) = load(&[(
        "daemon.afk",
        "import \"afkd\"; import \"svc:manual\"\n\nhello :: service(manual) {\n  description \"keep @{run:name} ✓ literal\"\n  on_run proc(_run: afkd.Run) {\n    $ true\n  }\n}\n",
    )]);
    assert!(outcome.config.is_none());
    let [finding] = outcome.errors.as_slice() else {
        panic!("one lowering error: {:?}", outcome.errors)
    };
    assert_eq!(finding.file, dir.path().join("daemon.afk"));
    let ConfigError::Lang { rendered, line, .. } = &finding.error else {
        panic!("an unexpected fault: {finding:?}")
    };
    assert_eq!(*line, 4);
    assert_eq!(
        rendered,
        "daemon.afk:4:3: error: description: the text \"keep @{run:name} ✓ literal\" holds @{run:, which the runtime would read as a run reference\n  description \"keep @{run:name} ✓ literal\"\n  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^\n"
    );
}

/// A setting the lowering renames (§20.2) faults under the key the config wrote: a trigger's
/// `match` and `secret`. The lowered key it is stored under is never a word of the headline.
#[test]
fn a_lowering_error_names_a_renamed_key_as_written() {
    const FSWATCH: &str = "import \"afkd\"; import \"svc:fswatch\"\n\nwatch :: service(fswatch) {\n  paths \"docs\"\n  match \"文書/@{run:x}/*.md\"\n  on_run proc(_run: afkd.Run, _changes: list[str]) {\n    $ true\n  }\n}\n";
    const WEBHOOK: &str = "import \"afkd\"; import \"svc:webhook\"\n\ndeploy :: service(webhook) {\n  secret \"@{run:x}-0123456789abcdef0123456789abcdef\"\n  on_run proc(_run: afkd.Run, _request: webhook.Request) {\n    $ true\n  }\n}\n";
    for (text, written, lowered) in [(FSWATCH, "match", "glob"), (WEBHOOK, "secret", "id")] {
        let (_dir, outcome) = load(&[("daemon.afk", text)]);
        let (errors, warnings) = headlines(&outcome);
        let [error] = errors.as_slice() else {
            panic!("{written}: one lowering error: {errors:?}")
        };
        assert!(
            error.starts_with(&format!("{written}: the text ")),
            "{written}: {error}"
        );
        assert!(
            !error
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|word| word == lowered),
            "{written}: {error}"
        );
        assert!(warnings.is_empty(), "{written}: {warnings:?}");
    }
}

/// An entry whose name does not end in `.afk` is refused by name before it is read
/// (§2.1): an `afkd.conf` of the language before 1 is, and so is a `.conf` holding valid
/// text, with the unicode it would have rendered.
#[test]
fn an_entry_not_named_afkd_is_refused_before_it_is_read() {
    const OLD: &str = "# 監視 — the old language\nservice hello {\n  trigger interval { every 1m }\n  run { run_cmd \"echo 日本\" }\n}\n";
    for (name, text) in [("afkd.conf", OLD), ("daemon.conf", MAIN), ("daemon", MAIN)] {
        let (dir, outcome) = load_entry(&[(name, text), ("tools/tools.afk", TOOLS)], name);
        match refused(outcome) {
            ConfigError::NotAfkFile { path } => assert_eq!(path, dir.path().join(name)),
            other => panic!("{name}: {other:?}"),
        }
    }
}

/// A missing entry is the one [`ConfigError::ReadMainConfig`], even where an
/// old `afkd.conf` sits beside it: nothing else is read in its place.
#[test]
fn a_missing_entry_is_read_main_config() {
    for files in [
        &[][..],
        &[("afkd.conf", "service hello { trigger none }\n")][..],
    ] {
        let (dir, outcome) = load(files);
        match refused(outcome) {
            ConfigError::ReadMainConfig { path } => {
                assert_eq!(path, dir.path().join("daemon.afk"));
            }
            other => panic!("{other:?}"),
        }
    }
    // A directory named like the entry is not a file either.
    let (dir, outcome) = load(&[("daemon.afk/x.afk", "\n")]);
    match refused(outcome) {
        ConfigError::ReadMainConfig { path } => assert_eq!(path, dir.path().join("daemon.afk")),
        other => panic!("{other:?}"),
    }
}

/// Each error's and warning's headline, without its `file:line:col: severity: `.
fn headlines(outcome: &LoadOutcome) -> (Vec<String>, Vec<String>) {
    let message = |line: &str, severity: &str| {
        let (_, message) = line
            .split_once(&format!(": {severity}: "))
            .unwrap_or_else(|| panic!("a {severity} headline: {line}"));
        message.to_owned()
    };
    let errors = outcome
        .errors
        .iter()
        .map(|f| match &f.error {
            ConfigError::Lang { rendered, .. } => {
                message(rendered.lines().next().unwrap_or_default(), "error")
            }
            other => panic!("an unexpected fault: {other:?}"),
        })
        .collect();
    let warnings = outcome
        .lints
        .iter()
        .map(|finding| {
            let named = message(
                finding.rendered.lines().next().unwrap_or_default(),
                "warning",
            );
            let rule = format!("{}: ", finding.lint.name());
            named
                .strip_prefix(&rule)
                .unwrap_or_else(|| panic!("led by {rule}: {named}"))
                .to_owned()
        })
        .collect();
    (errors, warnings)
}

/// A file with `main` and services: `tick` before `main`, a `pool` placed by machine name
/// after it, and daemon calls in both kinds of code.
const MIXED: &str = "import \"afkd\"; import \"svc:manual\"\n\ntick :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ echo 日本\n  }\n}\n\nmain :: proc(args: list[str]) {\n  for a in args {\n    $ echo \"引数 #{a}\"\n  }\n}\n\npool :: service(manual) {\n  instances on({\"*\": n(1)})\n  description \"工作 — one copy on every machine\"\n  on_run proc(_run: afkd.Run) {\n    $ echo pool\n  }\n}\n";

/// The service names a config lowered.
fn service_names(outcome: &LoadOutcome) -> Vec<String> {
    let config = outcome.config.as_ref().expect("a clean tree lowers");
    config.services.iter().map(|s| s.name.clone()).collect()
}

/// By hand, a file with `main` and services is a script (§3.7): each service is skipped
/// with one warning, `main` is lowered, and nothing beside the file is read, not even a
/// sibling that would not parse.
#[test]
fn a_file_with_main_and_services_runs_by_hand_as_a_script() {
    let (dir, outcome) = load_entry_as(
        &[("m.afk", MIXED), ("broken.afk", "x :: {{{ 未完\n")],
        "m.afk",
        true,
    );
    let (errors, warnings) = headlines(&outcome);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(
        warnings,
        [
            "tick is a service and is skipped when the file runs as a script",
            "pool is a service and is skipped when the file runs as a script",
        ]
    );
    assert_eq!(outcome.files, [dir.path().join("m.afk")]);
    let config = outcome.config.expect("a script lowers");
    assert!(config.main.is_some(), "a script's main is lowered");
}

/// The same file loaded by the daemon, as an entry named anything or as `daemon.afk`, is
/// a daemon config (§3.7): its services load, its siblings are read, `main` is a proc
/// nobody calls, and nothing is reported.
#[test]
fn a_file_with_main_and_services_loads_as_a_daemon_config() {
    for entry in ["m.afk", "daemon.afk"] {
        // The sibling's own `main` names what it declares (§3.7).
        let sibling = "import \"std:int\"\n\nLIMIT :: 3\n\nmain :: proc() {\n  $ echo #{int.to_str(LIMIT)}\n}\n";
        let (dir, outcome) = load_entry(&[(entry, MIXED), ("x.afk", sibling)], entry);
        let (errors, warnings) = headlines(&outcome);
        assert!(errors.is_empty(), "{entry}: {errors:?}");
        assert!(warnings.is_empty(), "{entry}: {warnings:?}");
        assert!(outcome.files.contains(&dir.path().join("x.afk")), "{entry}");
        assert_eq!(service_names(&outcome), ["tick", "pool"], "{entry}");
        assert!(outcome.config.expect("lowered").main.is_none(), "{entry}");
    }
}

/// A service's own errors are the same by hand as loaded by the daemon, so the file
/// stays a valid daemon file (§3.7).
#[test]
fn a_scripts_service_errors_are_the_daemons() {
    let text = "import \"afkd\"; import \"svc:interval\"\n\nmain :: proc(args: list[str]) {\n}\n\nodd :: service(nope) {\n}\n\nbeat :: service(interval) {\n  on_run proc(_run: afkd.Run) {\n    $ echo 鼓動\n  }\n}\n";
    let errors = |by_hand| {
        let (_, outcome) = load_entry_as(&[("m.afk", text)], "m.afk", by_hand);
        let mut errors = headlines(&outcome).0;
        errors.sort();
        errors
    };
    let daemon = errors(false);
    assert!(
        daemon.iter().any(|e| e.contains("nope")) && daemon.iter().any(|e| e.contains("every")),
        "{daemon:?}"
    );
    assert_eq!(errors(true), daemon);
}

/// A daemon call takes a service's name as a string in either load, wherever it is written:
/// `main`, a proc `main` defines, a plain proc and a service's code all load clean both ways,
/// and the declared service written by its name is an error naming the string. By hand the
/// script skips its services, so code outside them that names one is the script's error alone,
/// while a service's slot and a proc it defines get the daemon's.
#[test]
fn a_mixed_files_daemon_calls_take_names_as_strings() {
    let text = "import \"afkd\"; import \"svc:manual\"\n\nmain :: proc() {\n  _ = afkd.run(\"tick\")\n  poke :: proc() {\n    _ = afkd.restart(\"tick\")\n  }\n  poke()\n  halt()\n}\n\nhalt :: proc() {\n  _ = afkd.stop(\"other\")\n}\n\ntick :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    _ = afkd.stop(\"other\")\n    nudge :: proc() {\n      _ = afkd.start(\"other\")\n    }\n    nudge()\n  }\n}\n\nother :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ echo 他\n  }\n}\n";
    let skipped = [
        "tick is a service and is skipped when the file runs as a script",
        "other is a service and is skipped when the file runs as a script",
    ];
    for by_hand in [false, true] {
        let (_, outcome) = load_entry_as(&[("m.afk", text)], "m.afk", by_hand);
        let (errors, warnings) = headlines(&outcome);
        assert!(errors.is_empty(), "by hand {by_hand}: {errors:?}");
        let expected: &[&str] = if by_hand { &skipped } else { &[] };
        assert_eq!(warnings, expected, "by hand {by_hand}");
    }

    let bare = text
        .replace("(\"tick\")", "(tick)")
        .replace("(\"other\")", "(other)");
    let (_, outcome) = load_entry_as(&[("m.afk", &bare)], "m.afk", false);
    let (errors, _) = headlines(&outcome);
    assert_eq!(
        errors,
        [
            "afkd.run takes the service's name as a string",
            "afkd.restart takes the service's name as a string",
            "afkd.stop takes the service's name as a string",
            "afkd.stop takes the service's name as a string",
            "afkd.start takes the service's name as a string",
        ]
    );

    // Run by hand, a name outside the skipped services is the script's error alone.
    let (_, outcome) = load_entry_as(&[("m.afk", &bare)], "m.afk", true);
    let (errors, warnings) = headlines(&outcome);
    assert_eq!(
        errors,
        [
            "a script cannot name the service tick, which it skips",
            "a script cannot name the service tick, which it skips",
            "a script cannot name the service other, which it skips",
            "afkd.stop takes the service's name as a string",
            "afkd.start takes the service's name as a string",
        ]
    );
    assert_eq!(warnings, skipped);
}

/// A queue or a `daemon` block in a file run by hand as a script is still an error, and
/// loaded by the daemon it is not (§3.7).
#[test]
fn a_mixed_script_still_declares_no_queue_or_daemon_block() {
    // A service of the file joins the queue, so the daemon's load has nothing to warn of.
    let text = format!(
        "{MIXED}\nheavy :: queue {{ capacity 1 }}\n\nqueued :: service(manual) {{\n  queue heavy\n  \
         on_run proc(_run: afkd.Run) {{\n    $ echo 列\n  }}\n}}\n\ndaemon {{\n}}\n"
    );
    let (_, outcome) = load_entry_as(&[("m.afk", &text)], "m.afk", true);
    assert_eq!(
        headlines(&outcome).0,
        [
            "a script cannot declare a queue",
            "a script cannot declare a daemon block"
        ]
    );
    let (_, outcome) = load_entry(&[("m.afk", &text)], "m.afk");
    let (errors, warnings) = headlines(&outcome);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(warnings.is_empty(), "{warnings:?}");
}

/// A daemon config's own file: one manual service, no `main`.
const DAEMON: &str = "import \"afkd\"; import \"svc:manual\"\n\nhello :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ echo 日本\n  }\n}\n";

/// An installed script: `main` and a service of its own.
const A_FILE: &str = "import \"afkd\"; import \"svc:manual\"\n\nmain :: proc(args: list[str]) {\n  for a in args {\n    $ echo \"引数 #{a}\"\n  }\n}\n\na_svc :: service(manual) {\n  description \"一つ目 — the first installed file, its run a long line of 日本語\"\n  on_run proc(_run: afkd.Run) {\n    $ echo a\n  }\n}\n";

/// Another installed script, its `main` further down and defining a proc it calls.
const B_FILE: &str = "// 二つ目のスクリプト\n// installed beside a.afk\nimport \"afkd\"; import \"svc:manual\"\n\nb_svc :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ echo b\n  }\n}\n\nmain :: proc(_args: list[str]) {\n  poke :: proc() {\n    $ echo \"突く\"\n  }\n  poke()\n}\n";

/// The 1-based line of `text`'s first top-level `main ::`.
fn main_line(text: &str) -> usize {
    text.lines()
        .position(|line| line.starts_with("main ::"))
        .expect("a main")
        + 1
}

/// The proc identities `workflow`'s code names: each called, or held as a value.
fn named_procs(outcome: &LoadOutcome, workflow: &str) -> Vec<String> {
    let config = outcome.config.as_ref().expect("a clean tree lowers");
    let workflow = config
        .workflows
        .iter()
        .find(|w| w.name == workflow)
        .unwrap_or_else(|| panic!("no workflow {workflow}"));
    // The procs its statements name, not the name it is called by.
    let mut named = (*workflow.code).clone();
    named.name.clear();
    let code = format!("{named:?}");
    ["main~a", "main~b"]
        .into_iter()
        .filter(|name| code.contains(&format!("\"{name}\"")))
        .map(str::to_owned)
        .collect()
}

/// Each file of package main may declare its own `main` (§3.7): a config of `daemon.afk`
/// and two installed files, each with `main` and a service, loads with nothing
/// reported. Every service lowers, the daemon has no entry `main`, and each `main` is a
/// workflow of its own.
#[test]
fn two_files_of_main_each_declare_their_own_main() {
    let (_, outcome) = load(&[("daemon.afk", DAEMON), ("a.afk", A_FILE), ("b.afk", B_FILE)]);
    let (errors, warnings) = headlines(&outcome);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(warnings.is_empty(), "{warnings:?}");
    let mut services = service_names(&outcome);
    services.sort();
    assert_eq!(services, ["a_svc", "b_svc", "hello"]);
    let config = outcome.config.as_ref().expect("lowered");
    assert!(config.main.is_none(), "the daemon calls no main");
    let mut names: Vec<(&str, usize)> = config
        .workflows
        .iter()
        .map(|w| (w.name.as_str(), w.code.line))
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            ("main~a", main_line(A_FILE)),
            ("main~b", main_line(B_FILE)),
            ("main~b::poke", main_line(B_FILE) + 1),
        ]
    );
    assert_eq!(named_procs(&outcome, "main~b"), Vec::<String>::new());
}

/// The names of the agents `outcome` holds, sorted.
fn agent_names(outcome: &LoadOutcome) -> Vec<String> {
    let config = outcome.config.as_ref().expect("a clean tree lowers");
    let mut names: Vec<String> = config.agents.iter().map(|a| a.name.clone()).collect();
    names.sort();
    names
}

/// A file's `main` holding a local `critic` whose model is `model`.
fn main_with_critic(model: &str) -> String {
    format!(
        "import \"ai:claude\"\n\nmain :: proc(_args: list[str]) {{\n  critic :: agent(claude) {{ model \"{model}\" }}\n  _ = ask critic(\"確認 — {model}\")\n}}\n"
    )
}

/// Each file's `main` is named by its file, so the local agents of two files' `main` procs
/// are named by them, and a file that sorts first, or the files passed in another order,
/// rename none (§4.4).
#[test]
fn a_local_agent_of_a_files_main_is_named_by_the_file() {
    let (a, b, first) = (
        main_with_critic("a"),
        main_with_critic("b"),
        main_with_critic("zero"),
    );
    let want = ["main~a::critic", "main~b::critic"];

    let (_, outcome) = load(&[("daemon.afk", DAEMON), ("a.afk", &a), ("b.afk", &b)]);
    let (errors, _) = headlines(&outcome);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(agent_names(&outcome), want);

    // Another file whose `main` sorts first, the files passed in reverse.
    let files = [
        ("b.afk", &*b),
        ("a.afk", &*a),
        ("0.afk", &*first),
        ("daemon.afk", DAEMON),
    ];
    let (_, outcome) = load(&files);
    let (errors, _) = headlines(&outcome);
    assert!(errors.is_empty(), "{errors:?}");
    let mut want = want.to_vec();
    want.insert(0, "main~0::critic");
    assert_eq!(agent_names(&outcome), want);
}

/// A dot in a file's name is escaped in its `main`'s identity, so no identity of a file's
/// `main` or its locals holds a `.`, `x.7.afk` is never read as `main~x` copy 7, and
/// `a.b.afk` and `a~b.afk` stay two names (§3.6, §4.4).
#[test]
fn a_dotted_file_name_names_its_main_with_no_dot() {
    let files =
        ["a.afk", "x.7.afk", "a.b.afk", "a~b.afk"].map(|name| (name, main_with_critic(name)));
    let mains = ["main~a", "main~a~2Eb", "main~a~7Eb", "main~x~2E7"];
    let agents = mains.map(|name| format!("{name}::critic"));

    let mut forward = vec![("daemon.afk", DAEMON)];
    forward.extend(files.iter().map(|(name, text)| (*name, text.as_str())));
    let mut reverse = forward.clone();
    reverse.reverse();
    for files in [forward, reverse] {
        let (_, outcome) = load(&files);
        let (errors, _) = headlines(&outcome);
        assert!(errors.is_empty(), "{errors:?}");
        let config = outcome.config.as_ref().expect("lowered");
        let mut workflows: Vec<&str> = config.workflows.iter().map(|w| w.name.as_str()).collect();
        workflows.sort_unstable();
        assert_eq!(workflows, mains);
        let agent_names = agent_names(&outcome);
        assert_eq!(agent_names, agents);
        for name in workflows
            .iter()
            .copied()
            .chain(agent_names.iter().map(String::as_str))
        {
            assert!(!name.contains('.'), "{name}");
            assert_eq!(afkd_lang::instance_split(name), None, "{name}");
        }
    }
}

/// A file's `main` is named only in its own file (§3.7): there it binds, as a call and as
/// a constant's proc value, while another file of package main that names it is told it
/// cannot. With no `main` anywhere, it is an unknown name.
#[test]
fn a_files_main_is_named_only_in_its_own_file() {
    // Each file's code names its own `main`, and a service of the file runs that code.
    let a = format!(
        "{A_FILE}\nrerun :: proc() {{\n  main([\"再\"])\n}}\n\nF :: main\n\nagain :: proc() {{\n  F([\"又\"])\n}}\n\n\
         runner_a :: service(manual) {{\n  on_run proc(_run: afkd.Run) {{\n    rerun()\n    again()\n  }}\n}}\n"
    );
    let b = format!(
        "{B_FILE}\npoke2 :: proc() {{\n  main([])\n}}\n\n\
         runner_b :: service(manual) {{\n  on_run proc(_run: afkd.Run) {{\n    poke2()\n  }}\n}}\n"
    );
    let (_, outcome) = load(&[("daemon.afk", DAEMON), ("a.afk", &a), ("b.afk", &b)]);
    let (errors, warnings) = headlines(&outcome);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(named_procs(&outcome, "rerun"), ["main~a"]);
    assert_eq!(named_procs(&outcome, "again"), ["main~a"]);
    assert_eq!(named_procs(&outcome, "poke2"), ["main~b"]);

    // A file of package main that declares none cannot name another's.
    let go = "go :: proc() {\n  main([\"行く\"])\n}\n";
    let at_a = format!("(a.afk:{})", main_line(A_FILE));
    for (files, file) in [
        (vec![("daemon.afk", DAEMON), ("c.afk", go)], "c.afk:2:3"),
        (
            vec![("daemon.afk", &*format!("{DAEMON}\n{go}"))],
            "daemon.afk:10:3",
        ),
    ] {
        let mut files = files;
        files.extend([("a.afk", A_FILE), ("b.afk", B_FILE)]);
        let (_, outcome) = load(&files);
        assert_eq!(
            headlines(&outcome).0,
            ["this file cannot name \"main\""],
            "{file}"
        );
        let ConfigError::Lang { rendered, .. } = &outcome.errors[0].error else {
            panic!("an unexpected fault");
        };
        assert!(
            rendered.starts_with(&format!("{file}: error: ")),
            "{rendered}"
        );
        assert!(
            rendered.contains(&format!("note: a main is declared here {at_a}")),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "hint: main is local to its file: move what it runs into a proc of its own, and call that"
            ),
            "{rendered}"
        );
    }

    let (_, outcome) = load(&[("daemon.afk", DAEMON), ("c.afk", go)]);
    assert_eq!(headlines(&outcome).0, ["unknown name \"main\""]);
}

/// The one error `files` load with, `daemon.afk` among them, as its file and headline.
#[track_caller]
fn one_error(files: &[(&str, &str)], file: &str, headline: &str) {
    let mut files = files.to_vec();
    if files.iter().all(|(f, _)| *f != "daemon.afk") {
        files.push(("daemon.afk", DAEMON));
    }
    let names: Vec<&str> = files.iter().map(|(f, _)| *f).collect();
    let (_, outcome) = load(&files);
    assert_eq!(headlines(&outcome).0, [headline], "{names:?}");
    let ConfigError::Lang { rendered, .. } = &outcome.errors[0].error else {
        panic!("an unexpected fault");
    };
    assert!(
        rendered.starts_with(&format!("{file}:")),
        "{names:?}: {rendered}"
    );
}

/// Only package main's `main` procs are local to their files: any other name declared in
/// two of its files, a `main` that is no proc, in either file order, and two `main`s in
/// one file are each still declared twice, and a name differing from `main` only in case
/// is reported once, however many files declare a `main`.
#[test]
fn other_duplicates_in_package_main_are_still_declared_twice() {
    let twice = "\"main\" is declared twice in package main";
    let case = "\"main\" and \"MAIN\" differ only in case";
    let a_limit = format!("{A_FILE}\nLIMIT :: 1\n");
    let b_limit = format!("{B_FILE}\nLIMIT :: 2\n");
    let limit = "\"LIMIT\" is declared twice in package main";
    one_error(&[("a.afk", &a_limit), ("b.afk", &b_limit)], "b.afk", limit);

    let manual_main =
        "main :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ echo 主\n  }\n}\n";
    let daemon_main = format!("{DAEMON}\n{manual_main}");
    one_error(
        &[("daemon.afk", &daemon_main), ("a.afk", A_FILE)],
        "a.afk",
        twice,
    );
    let z_main = format!("import \"afkd\"; import \"svc:manual\"\n\n{manual_main}");
    one_error(&[("a.afk", A_FILE), ("z.afk", &z_main)], "z.afk", twice);

    let two_mains = format!("{A_FILE}\nmain :: proc() {{\n  $ echo 二度目\n}}\n");
    one_error(&[("a.afk", &two_mains)], "a.afk", twice);

    let daemon_case = format!("{DAEMON}\nMAIN :: 1\n");
    one_error(
        &[("daemon.afk", &daemon_case), ("a.afk", A_FILE)],
        "a.afk",
        case,
    );
    one_error(
        &[
            ("daemon.afk", &daemon_case),
            ("a.afk", A_FILE),
            ("b.afk", B_FILE),
        ],
        "a.afk",
        case,
    );
}

#[test]
fn a_tree_held_in_memory_loads_with_its_imports_resolved_among_its_own_files() {
    let outcome = load_memory(
        &[
            (
                "daemon.afk",
                "import \"afkd\"; import \"svc:manual\"\nimport \"jobs\"\n\n// 監視 — the configuration\ncloud_ticker :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ echo \"監視 #{run.id}\"\n  }\n}\n",
            ),
            (
                "jobs/jobs.afk",
                "import \"afkd\"; import \"svc:manual\"\n\nnightly :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ echo ジョブ\n  }\n}\n",
            ),
        ],
        "daemon.afk",
    );
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    let config = outcome.config.expect("the tree loads");
    let mut names: Vec<&str> = config.services.iter().map(|s| s.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["cloud_ticker", "jobs.nightly"]);
    assert_eq!(
        outcome.files,
        [PathBuf::from("daemon.afk"), PathBuf::from("jobs/jobs.afk")]
    );
}

#[test]
fn a_tree_held_in_memory_never_reads_the_disk() {
    // No entry in the map is one refusal, though the process's directory may hold anything.
    let missing = refused(load_memory(
        &[("jobs/jobs.afk", "// ジョブ\n")],
        "daemon.afk",
    ));
    assert!(
        matches!(&missing, ConfigError::ReadMainConfig { path } if path == Path::new("daemon.afk")),
        "{missing:?}"
    );
    // This crate's own fixture is on disk beside the test, and still not read.
    let fixture = "tests/fixtures/wide.afk";
    assert!(Path::new(fixture).is_file(), "the fixture is on disk");
    assert!(matches!(
        refused(load_memory(&[], fixture)),
        ConfigError::ReadMainConfig { .. }
    ));
    // A package that is only on disk is not found from memory.
    let outcome = load_memory(
        &[("tests/daemon.afk", "import \"fixtures\"\n")],
        "tests/daemon.afk",
    );
    let headlines: Vec<String> = outcome
        .errors
        .iter()
        .map(|finding| finding.error.to_string())
        .collect();
    assert!(
        headlines.iter().any(|line| line.contains("\"fixtures\"")),
        "{headlines:?}"
    );
}

/// A chain of `n` type aliases, each written `{name}{i} :: {step}` with `{name}{i + 1}` in
/// place of `_` in `step`, ending in `{name}{n} :: {last}`.
fn alias_chain(name: &str, step: &str, n: usize, last: &str) -> String {
    let mut lines: Vec<String> = (0..n)
        .map(|i| {
            format!(
                "{name}{i} :: {}",
                step.replace('_', &format!("{name}{}", i + 1))
            )
        })
        .collect();
    lines.push(format!("{name}{n} :: {last}"));
    lines.join("\n\n") + "\n"
}

#[test]
fn a_chain_of_8000_list_aliases_is_refused_where_its_type_passes_256_types() {
    // Each alias is checked on this test's own stack, so a walk that takes a frame per alias
    // aborts the whole test program.
    let text = alias_chain("A", "list[_]", 8000, "int");
    assert_eq!(text.lines().count(), 16_001, "the chain is 16 001 lines");
    let outcome = load_memory(&[("daemon.afk", &text)], "daemon.afk");
    assert!(outcome.config.is_none(), "the chain is refused");
    let [finding] = <[_; 1]>::try_from(outcome.errors).expect("exactly one finding");
    let ConfigError::Lang { rendered, .. } = &finding.error else {
        panic!("a lang error: {:?}", finding.error);
    };
    assert!(
        rendered.contains(":15489:10: error: list[A7745] is a type made of more than 256 types"),
        "{rendered}"
    );
    assert!(
        rendered.contains("write a smaller type, or alias types that do not grow at each step"),
        "{rendered}"
    );
}

#[test]
fn a_chain_of_8000_bare_aliases_loads_as_its_last_type() {
    let text = alias_chain("Step", "_", 8000, "list[int]");
    let outcome = load_memory(&[("daemon.afk", &text)], "daemon.afk");
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert!(outcome.config.is_some(), "the chain loads");

    // The first alias is typed through all 8 000 others, as its note under a mismatch shows.
    let text = format!("{text}\nbad :: proc() -> Step0 {{\n  \"見\"\n}}\n");
    let outcome = load_memory(&[("daemon.afk", &text)], "daemon.afk");
    let [finding] = <[_; 1]>::try_from(outcome.errors).expect("exactly one finding");
    let ConfigError::Lang { rendered, .. } = &finding.error else {
        panic!("a lang error: {:?}", finding.error);
    };
    assert!(rendered.contains("Step0 is list[int]"), "{rendered}");
}

/// Every lang error `outcome` gives, rendered, one after another.
fn rendered_errors(outcome: &LoadOutcome) -> String {
    outcome
        .errors
        .iter()
        .map(|finding| match &finding.error {
            ConfigError::Lang { rendered, .. } => rendered.as_str(),
            other => panic!("a lang error: {other:?}"),
        })
        .collect()
}

#[test]
fn an_8000_list_alias_cycle_is_one_error_at_its_first_alias() {
    // A search from every alias of the cycle would read about n * n / 2 aliases: seconds for
    // these 8 000. The 2 s bound fails when the cycle's report stops being linear in its length.
    let text = alias_chain("C", "list[_]", 7999, "list[C0]");
    assert_eq!(text.lines().count(), 15_999, "the cycle is 15 999 lines");
    let began = Instant::now();
    let outcome = load_memory(&[("daemon.afk", &text)], "daemon.afk");
    let took = began.elapsed();
    assert!(took < Duration::from_secs(2), "the cycle took {took:?}");
    assert!(outcome.config.is_none(), "the cycle is refused");
    let rendered = rendered_errors(&outcome);
    assert_eq!(rendered.matches("alias cycle:").count(), 1, "{rendered}");
    let chain: Vec<String> = (0..8000).chain([0]).map(|i| format!("C{i}")).collect();
    let report = format!(":1:1: error: alias cycle: {}\n", chain.join(" -> "));
    assert!(rendered.contains(&report), "{rendered}");
    assert!(
        rendered.contains(
            "an alias names a type that already exists; declare a struct for a type that holds \
             itself"
        ),
        "{rendered}"
    );
}

/// `files` written under a fresh directory.
fn write_tree(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("a temp dir");
    for (rel, text) in files {
        let path = dir.path().join(rel);
        fs::create_dir_all(path.parent().expect("a parent")).expect("mk a package dir");
        fs::write(path, text).expect("write a config file");
    }
    dir
}

/// `dir`'s `daemon.afk` loaded as `tests` says (§3.8).
fn load_in(dir: &tempfile::TempDir, tests: Tests<'_>) -> LoadOutcome {
    let env = |_: &str| None;
    load_config_from(
        Tree::Disk,
        &dir.path().join("daemon.afk"),
        &ConfigOptions {
            installed: &[],
            schemas: &NoPlugins,
            env: &env,
            hostname: &|| "build-01".to_owned(),
            zone: None,
            by_hand: false,
            tests,
        },
    )
}

/// `files` written under a fresh directory, loaded from `daemon.afk` as `tests` says (§3.8).
fn load_tests(files: &[(&str, &str)], tests: Tests<'_>) -> (tempfile::TempDir, LoadOutcome) {
    let dir = write_tree(files);
    let outcome = load_in(&dir, tests);
    (dir, outcome)
}

/// A test's package, its name, and where and why it failed.
type Ended<'a> = (&'a str, &'a str, Option<(&'a str, usize, &'a str)>);

/// A test block in a package file, a test file that imports `std:str`, and a test file of
/// package main, over [`MAIN`] and [`TOOLS`].
const TESTED: [(&str, &str); 5] = [
    ("daemon.afk", "import \"afkd\"; import \"svc:manual\"\n\nimport \"tools\"\n\nhello :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ echo 日本\n  }\n}\n\ntest \"main holds\" {\n  _ = len(\"日本\")\n}\n"),
    ("tools/tools.afk", "import \"afkd\"; import \"svc:interval\"\n\nbeat :: service(interval) {\n  every 1h\n  on_run proc(_run: afkd.Run) {\n    $ echo #{shout(\"beat\")}\n  }\n}\n\nshout :: proc(word: str) -> str {\n  \"#{word}!\"\n}\n"),
    ("tools/tools_test.afk", "import \"std:str\"\n\ntest \"shouts\" {\n  if str.lower(shout(\"HEY 日本\")) != \"hey 日本!\" {\n    fail(\"the word is not shouted\")\n  }\n}\n\ntest \"fails\" {\n  fail(\"こう言った\\nsecond line\")\n}\n"),
    ("tools/more_test.afk", "test \"also\" {\n  _ = shout(\"x\")\n}\n"),
    ("daemon_test.afk", "test \"in main's test file\" {\n  _ = len(\"\")\n}\n"),
];

#[test]
fn a_load_that_skips_tests_reads_none_and_lowers_the_same_config_as_one_that_checks_them() {
    // Under `Skip` a broken `extra_test.afk` and a test block that calls `sh` add no finding and
    // no file, and the config is the one a load that reads every test lowers once both are fixed.
    let broken: Vec<(&str, &str)> = TESTED
        .iter()
        .copied()
        .chain([
            ("extra_test.afk", "this is not a package\nx :: (\n"),
            (
                "tools/shells.afk",
                "test \"shells out\" {\n  _ = sh(\"git log\")\n}\n",
            ),
        ])
        .collect();
    let (_dir, skipped) = load_tests(&broken, Tests::Skip);
    assert!(skipped.errors.is_empty(), "{:?}", skipped.errors);
    assert!(skipped.lints.is_empty(), "{:?}", skipped.lints);
    assert_eq!(
        skipped.files.len(),
        3,
        "daemon.afk, tools/shells.afk, tools/tools.afk: {:?}",
        skipped.files
    );
    assert_eq!(skipped.tests, Vec::new());
    let (_dir, checked) = load_tests(&broken, Tests::Check);
    let rendered = rendered_errors(&checked);
    assert!(rendered.contains("extra_test.afk:1:"), "{rendered}");
    assert!(
        rendered.contains("test \"shells out\" cannot run at load: it reaches sh at"),
        "{rendered}"
    );
    assert!(checked.config.is_none() && checked.tests.is_empty());

    let dir = write_tree(&TESTED);
    let clean_skipped = load_in(&dir, Tests::Skip);
    let clean_checked = load_in(&dir, Tests::Check);
    assert!(
        clean_checked.errors.is_empty(),
        "{:?}",
        clean_checked.errors
    );
    assert_eq!(clean_skipped.files.len(), 2);
    assert_eq!(clean_checked.files.len(), 5);
    assert_eq!(clean_skipped.config, clean_checked.config);
    assert!(clean_checked.config.is_some());
    assert!(clean_checked.tests.is_empty(), "`Check` runs no test");
}

#[test]
fn the_outcome_lists_each_test_with_its_failures_file_and_line_in_its_packages_terms() {
    let (_dir, run) = load_tests(&TESTED, Tests::Run(&[]));
    assert!(run.errors.is_empty(), "{:?}", run.errors);
    let ended: Vec<Ended<'_>> = run
        .tests
        .iter()
        .map(|test| {
            let failure = test
                .failure
                .as_ref()
                .map(|f| (f.file.as_str(), f.line, f.reason.as_str()));
            (test.package.as_str(), test.name.as_str(), failure)
        })
        .collect();
    assert_eq!(
        ended,
        [
            ("main", "main holds", None),
            ("main", "in main's test file", None),
            ("tools", "also", None),
            ("tools", "shouts", None),
            (
                "tools",
                "fails",
                Some(("tools_test.afk", 10, "こう言った\nsecond line"))
            ),
        ]
    );
    // A name selects, as `afk test shouts` does.
    let (_dir, run) = load_tests(&TESTED, Tests::Run(&["shouts".to_owned()]));
    assert_eq!(run.tests.len(), 1);
    // A load with an error runs nothing.
    let mut broken = TESTED.to_vec();
    broken.push(("extra.afk", "x :: (\n"));
    let (_dir, run) = load_tests(&broken, Tests::Run(&[]));
    assert!(!run.errors.is_empty());
    assert_eq!(run.tests, Vec::new());
}

#[test]
fn the_outcome_carries_the_wants_an_update_found_and_none_when_the_load_has_an_error() {
    let src = "test \"t\" {\n  inspect([ 1 ])\n  inspect(\"a\", want=\"old\")\n}\n";
    let (dir, updated) = load_tests(&[("daemon.afk", src)], Tests::Update(&[]));
    assert!(updated.errors.is_empty(), "{:?}", updated.errors);
    assert_eq!(
        updated.wants,
        [
            WantEdit {
                file: dir.path().join("daemon.afk"),
                call: Span::new(13, 27),
                want: None,
                text: "[ 1 ]".to_owned(),
            },
            WantEdit {
                file: dir.path().join("daemon.afk"),
                call: Span::new(30, 54),
                want: Some(Span::new(48, 53)),
                text: "\"a\"".to_owned(),
            },
        ]
    );
    // `Run` fails the tests and records nothing.
    let (_dir, run) = load_tests(&[("daemon.afk", src)], Tests::Run(&[]));
    assert_eq!(run.wants, Vec::new());
    // A load with an error runs nothing, so it finds no want.
    let broken = format!("{src}\nx :: (\n");
    let (_dir, run) = load_tests(&[("daemon.afk", &broken)], Tests::Update(&[]));
    assert!(!run.errors.is_empty());
    assert_eq!(run.wants, Vec::new());
}

/// The docs of the config of `files` held in memory, as `afk doc` reads them.
fn docs_of(files: &[(&str, &str)], entry: &str) -> Option<Vec<afkd_lang::PackageDoc>> {
    let files: BTreeMap<String, String> = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
        .collect();
    let env = |_: &str| None;
    afkd_lang::load_docs_from(
        Tree::Memory(&files),
        Path::new(entry),
        &ConfigOptions {
            installed: &[],
            schemas: &NoPlugins,
            env: &env,
            hostname: &|| "build-01".to_owned(),
            zone: None,
            by_hand: false,
            tests: Tests::Skip,
        },
    )
}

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
  /// How many copies run.
  replicas: int = 2,
  note := "none",
}

/// How many hosts a release touches.
REPLICAS :: 3 * 2

/// Builds the release for `stage`.
/// Keeps going on a retry.
///
/// Parameters:
///   stage   : the stage to build
///   verbose : whether to say more
///
/// Returns the build's name.
build :: proc(stage: Stage, ~verbose: bool = false) -> str {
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

#[test]
fn the_docs_of_a_config_are_each_package_s_declarations_main_first() {
    let main = "import \"afkd\"; import \"svc:manual\"\nimport \"deploy\"\n\nhello :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ echo hi\n  }\n}\n";
    let docs = docs_of(
        &[("daemon.afk", main), ("deploy/deploy.afk", DEPLOY)],
        "daemon.afk",
    )
    .expect("a .afk entry has docs");
    let packages: Vec<(&str, &str)> = docs
        .iter()
        .map(|p| (p.path.as_str(), p.short.as_str()))
        .collect();
    assert_eq!(packages, [("main", "main"), ("deploy", "deploy")]);

    let hello = &docs[0].entries[0];
    assert_eq!(hello.name, "hello");
    assert_eq!(hello.signature, "hello :: service(manual)");
    assert_eq!(
        (hello.summary.as_deref(), hello.full.as_str()),
        (None, "hello :: service(manual)")
    );

    let entries = &docs[1].entries;
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["Stage", "Target", "REPLICAS", "build", "nightly"]);
    let shown: Vec<(&str, Option<&str>, &str)> = entries
        .iter()
        .map(|e| (e.signature.as_str(), e.summary.as_deref(), e.full.as_str()))
        .collect();
    assert_eq!(
        shown,
        [
            (
                "deploy.Stage :: enum",
                Some("Where a release goes — 本番 or not.\nSecond line of the enum."),
                "deploy.Stage :: enum\n\nWhere a release goes — 本番 or not.\nSecond line of the enum.\n\n\
                 Members:\n  Review\n    Waiting for a reviewer.\n  Live\n    Out in 本番."
            ),
            (
                "deploy.Target :: struct",
                Some("One release target.\n\n  It is built once per stage."),
                "deploy.Target :: struct\n\nOne release target.\n\n  It is built once per stage.\n\n\
                 Fields:\n  host: str\n    The host's name, 例: \"web-1\".\n  \
                 replicas: int = 2\n    How many copies run.\n  note := \"none\""
            ),
            (
                "deploy.REPLICAS: int",
                Some("How many hosts a release touches."),
                "deploy.REPLICAS: int = 6\n\nHow many hosts a release touches."
            ),
            (
                "deploy.build(stage: Stage, ~verbose: bool = false) -> str",
                Some("Builds the release for `stage`.\nKeeps going on a retry."),
                "deploy.build(stage: Stage, ~verbose: bool = false) -> str\n\n\
                 Builds the release for `stage`.\nKeeps going on a retry.\n\nParameters:\n  \
                 stage   : the stage to build\n  verbose : whether to say more\n\n\
                 Returns the build's name."
            ),
            (
                "deploy.nightly :: service(daily)",
                Some("Ships nightly, 毎晩."),
                "deploy.nightly :: service(daily)\n\nShips nightly, 毎晩."
            ),
        ]
    );
}

#[test]
fn a_config_with_errors_still_shows_its_names_and_a_non_afk_entry_none() {
    let broken = "import \"afkd\"\n\n/// Oops.\nPORT :: 80 +\n\nok :: proc() {\n}\n";
    let docs = docs_of(&[("daemon.afk", broken)], "daemon.afk").expect("a .afk entry");
    let names: Vec<&str> = docs[0].entries.iter().map(|e| e.name.as_str()).collect();
    assert!(names.contains(&"ok"), "{names:?}");
    assert!(docs_of(&[("daemon.txt", "x")], "daemon.txt").is_none());
    assert!(docs_of(&[("daemon.afk", "x")], "missing.afk").is_none());
}

/// `@test/tracker` alone: its struct `Workspace` holds a secret `api_key`.
struct Tracker(PluginSchema);

impl Schemas for Tracker {
    fn plugin(&self, install: &str) -> Option<&PluginSchema> {
        (install == "@test/tracker").then_some(&self.0)
    }

    fn has_skill(&self, _: &str) -> bool {
        true
    }

    fn agents(&self) -> &'static [AgentDecl] {
        support::agents()
    }
}

#[test]
fn a_secret_field_of_a_plugin_struct_constant_is_shown_as_stars() {
    let secret = "lin_api_s3cr3t-ü\"q";
    let schemas = Tracker(
        afkd_lang::manifest::read(
            include_str!("conformance_plugins/@test/tracker/afkd-plugin.toml"),
            "@test/tracker",
            afkd_lang::PluginShape::Provider,
        )
        .expect("the @test/tracker stand-in reads")
        .schema,
    );
    let installed = [afkd_lang::InstalledPlugin {
        name: "@test/tracker".to_owned(),
        dir: PathBuf::from("plugins/@test/tracker"),
        shape: afkd_lang::PluginShape::Provider,
    }];
    let files: BTreeMap<String, String> = BTreeMap::from([(
        "daemon.afk".to_owned(),
        "import \"afkd\"; import \"std:env\"\nimport \"@test/tracker\"\n\n\
         WS :: tracker.Workspace{ api_key: env.get(\"TRACKER_KEY\") ?? fail(\"unset\"), team: \"core\" }\n"
            .to_owned(),
    )]);
    let env = |name: &str| (name == "TRACKER_KEY").then(|| secret.to_owned());
    let docs = afkd_lang::load_docs_from(
        Tree::Memory(&files),
        Path::new("daemon.afk"),
        &ConfigOptions {
            installed: &installed,
            schemas: &schemas,
            env: &env,
            hostname: &|| "build-01".to_owned(),
            zone: None,
            by_hand: false,
            tests: Tests::Skip,
        },
    )
    .expect("a .afk entry has docs");
    let ws = docs[0]
        .entries
        .iter()
        .find(|entry| entry.name == "WS")
        .expect("the constant WS");
    assert!(ws.full.contains("***"), "{}", ws.full);
    for text in [secret, "lin_api_s3cr3t", "s3cr3t-ü"] {
        assert!(!ws.full.contains(text), "{}", ws.full);
    }
    assert!(ws.full.contains("team: \"core\""), "{}", ws.full);
}

#[test]
fn nested_alias_cycles_are_each_reported_at_their_first_alias() {
    // `Inner` starts a cycle of its own inside `Outer`'s, and `Back`, named only by the
    // earlier `Inner`, starts none.
    let text =
        "Outer :: list[Inner]\n\nInner :: map[str, Back]\n\nBack :: proc(a: Inner) -> Outer\n";
    let outcome = load_memory(&[("daemon.afk", text)], "daemon.afk");
    let rendered = rendered_errors(&outcome);
    assert_eq!(rendered.matches("alias cycle:").count(), 2, "{rendered}");
    for report in [
        ":1:1: error: alias cycle: Outer -> Inner -> Back -> Outer\n",
        ":3:1: error: alias cycle: Inner -> Back -> Inner\n",
    ] {
        assert!(rendered.contains(report), "{rendered}");
    }
}
