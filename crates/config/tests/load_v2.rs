//! `load_v2` (lang-v2 §21.3): a v2 tree loaded into the collecting load's outcome, each
//! diagnostic carried rendered in the §18.1 shape — the load's and the checker's, and a
//! lowering error too — and the files it read listed `main` first, with every plugin import
//! they write. An entry that is missing or not named `.afkd` is refused before anything
//! is read.

use std::fs;

use afkd_config::{load_v2, ConfigError, ConfigWarning, ImportEdge, LoadOutcome, V2Options};
use afkd_lang::{PluginSchema, Schemas};

/// No plugin is installed; every skill resolves.
struct NoPlugins;

impl Schemas for NoPlugins {
    fn plugin(&self, _: &str) -> Option<&PluginSchema> {
        None
    }

    fn has_skill(&self, _: &str) -> bool {
        true
    }
}

/// `files` written under a fresh directory, loaded from its `daemon.afkd`.
fn load(files: &[(&str, &str)]) -> (tempfile::TempDir, LoadOutcome) {
    load_entry(files, "daemon.afkd")
}

/// `files` written under a fresh directory, loaded from the entry file `entry`.
fn load_entry(files: &[(&str, &str)], entry: &str) -> (tempfile::TempDir, LoadOutcome) {
    let dir = tempfile::tempdir().expect("a temp dir");
    for (rel, text) in files {
        let path = dir.path().join(rel);
        fs::create_dir_all(path.parent().expect("a parent")).expect("mk a package dir");
        fs::write(path, text).expect("write a config file");
    }
    let env = |_: &str| None;
    let outcome = load_v2(
        &dir.path().join(entry),
        &V2Options {
            installed: &[],
            schemas: &NoPlugins,
            env: &env,
        },
    );
    (dir, outcome)
}

/// The one finding a refused entry gives: the error, and that nothing was read.
#[track_caller]
fn refused(outcome: LoadOutcome) -> ConfigError {
    assert!(outcome.stopped_early, "a refused entry stops the load");
    assert!(outcome.config.is_none());
    assert!(outcome.files.is_empty() && outcome.imports.is_empty());
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    let [finding] = <[_; 1]>::try_from(outcome.errors).expect("exactly one finding");
    assert!(finding.is_fatal());
    finding.error
}

const MAIN: &str =
    "import \"core\"; import \"core:manual\"\n\nimport \"tools\"\n\nhello :: service(manual) {\n  on_run(run: core.Run) {\n    $ echo 日本\n  }\n}\n";
const TOOLS: &str =
    "import \"core\"; import \"core:interval\"\n\nbeat :: service(interval) {\n  every 1h\n  on_run(run: core.Run) {\n    $ echo beat\n  }\n}\n";

#[test]
fn a_clean_tree_lowers_and_lists_main_first() {
    let (dir, outcome) = load(&[
        ("daemon.afkd", MAIN),
        ("tools/tools.afkd", TOOLS),
        ("aaa.afkd", "\n"),
        ("aa/stray.afkd", "\n"),
    ]);
    let root = dir.path();
    // `main`'s files lead, the entry file first even where a sibling sorts ahead of it;
    // an imported package follows; the unimported `stray` is not loaded.
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert_eq!(
        outcome.files,
        [
            root.join("daemon.afkd"),
            root.join("aaa.afkd"),
            root.join("tools/tools.afkd")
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
fn a_nested_package_lowers_under_its_last_segment() {
    // No `package` line anywhere: the root is main, `shared/` is `shared` and
    // `clients/acme/` is `acme`, so the services are `shared.x` and `acme.y`, each in
    // its package's group.
    let (dir, outcome) = load(&[
        (
            "daemon.afkd",
            "import \"shared\"; import \"core\"; import \"core:manual\"\nimport \"clients/acme\"\n\nhello :: service(manual) {\n  on_run(run: core.Run) {\n    $ echo 監視\n  }\n}\n",
        ),
        (
            "shared/queues.afkd",
            "import \"core\"; import \"core:manual\"\nx :: service(manual) {\n  on_run(run: core.Run) {\n    $ echo shared\n  }\n}\n",
        ),
        (
            "clients/acme/請求.afkd",
            "import \"core\"; import \"core:interval\"\ny :: service(interval) {\n  every 1h\n  description \"Acme — 請求書の送付\"\n  on_run(run: core.Run) {\n    $ echo acme\n  }\n}\n",
        ),
    ]);
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    let root = dir.path();
    assert_eq!(
        outcome.files,
        [
            root.join("daemon.afkd"),
            root.join("clients/acme/請求.afkd"),
            root.join("shared/queues.afkd")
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
        [("acme.y", "acme"), ("hello", ""), ("shared.x", "shared")]
    );
}

#[test]
fn a_warning_is_carried_rendered_at_its_file() {
    let (dir, outcome) = load(&[
        ("daemon.afkd", MAIN),
        ("tools/tools.afkd", TOOLS),
        ("媒体.afkd", "hold :: queue { capacity 0 }\n"),
    ]);
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert!(outcome.config.is_some());
    let [ConfigWarning::Lang {
        file,
        line,
        rendered,
        json,
        ..
    }] = outcome.warnings.as_slice()
    else {
        panic!("one v2 warning: {:?}", outcome.warnings)
    };
    assert_eq!(*file, dir.path().join("媒体.afkd"));
    assert_eq!(*line, 1);
    assert!(
        rendered.starts_with("媒体.afkd:1:26: warning: queue \"hold\" is paused at capacity 0\n"),
        "{rendered}"
    );
    assert!(json.contains("\"severity\":\"warning\""), "{json}");
    // Its one-line form is the §18.1 headline.
    assert_eq!(
        outcome.warnings[0].to_string(),
        rendered.lines().next().unwrap_or_default()
    );
}

#[test]
fn every_error_comes_back_in_file_order() {
    let (dir, outcome) = load(&[
        (
            "daemon.afkd",
            "import \"core\"; import \"core:manual\"\n\nimport \"tools\"\n\nhello :: service(manual) {\n  on_run(run: core.Run) {\n    n := 1 + \"x\"\n  }\n}\n",
        ),
        (
            "tools/tools.afkd",
            "import \"core\"; import \"core:interval\"\n\nbeat :: service(interval) {\n  evrey 1h\n  on_run(run: core.Run) {\n    $ echo beat\n  }\n}\n",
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
            (format!("{}:7", root.join("daemon.afkd").display()), Some(7)),
            (
                format!("{}:4", root.join("tools/tools.afkd").display()),
                Some(4)
            ),
        ]
    );
    let ConfigError::Lang { rendered, .. } = &outcome.errors[1].error else {
        panic!("a v2 fault: {:?}", outcome.errors[1])
    };
    assert!(
        rendered.starts_with("tools/tools.afkd:4:3: error: unknown setting \"evrey\""),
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
            "daemon.afkd",
            "import \"core\"; import \"core:manual\"\n\nimport \"@local/notes\"\nimport \"tools\"\n\n// 日本語のコメント\nhello :: service(manual) {\n  on_run(run: core.Run) {\n    $ echo hi\n  }\n}\n",
        ),
        (
            "tools/tools.afkd",
            "import \"core\"\n\n\nimport \"@acme/linear-tracker\" as tracker\nimport \"@local/notes\"\n",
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
        plugin: plugin.to_string(),
    };
    assert_eq!(
        outcome.imports,
        [
            edge("daemon.afkd", 3, "@local/notes"),
            edge("tools/tools.afkd", 4, "@acme/linear-tracker"),
            edge("tools/tools.afkd", 5, "@local/notes"),
        ]
    );
}

#[test]
fn a_lowering_error_renders_in_the_18_1_shape() {
    // Text the runtime would read as a run reference checks clean but cannot be lowered;
    // it still comes back with its file's source line and carets.
    let (dir, outcome) = load(&[(
        "daemon.afkd",
        "import \"core\"; import \"core:manual\"\n\nhello :: service(manual) {\n  description \"keep @{run:name} ✓ literal\"\n  on_run(run: core.Run) {\n    $ true\n  }\n}\n",
    )]);
    assert!(outcome.config.is_none());
    let [finding] = outcome.errors.as_slice() else {
        panic!("one lowering error: {:?}", outcome.errors)
    };
    assert_eq!(finding.file, dir.path().join("daemon.afkd"));
    let ConfigError::Lang { rendered, line, .. } = &finding.error else {
        panic!("a v2 fault: {finding:?}")
    };
    assert_eq!(*line, 4);
    assert_eq!(
        rendered,
        "daemon.afkd:4:3: error: description: the text \"keep @{run:name} ✓ literal\" holds @{run:, which the runtime would read as a run reference\n  description \"keep @{run:name} ✓ literal\"\n  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^\n"
    );
}

/// An entry whose name does not end in `.afkd` is refused by name before it is read
/// (§2.1): a v1 `afkd.conf` is, and so is a `.conf` holding valid v2 text, with the
/// unicode it would have rendered.
#[test]
fn an_entry_not_named_afkd_is_refused_before_it_is_read() {
    const V1: &str = "# 監視 — the old language\nservice hello {\n  trigger interval { every 1m }\n  run { run_cmd \"echo 日本\" }\n}\n";
    for (name, text) in [("afkd.conf", V1), ("daemon.conf", MAIN), ("daemon", MAIN)] {
        let (dir, outcome) = load_entry(&[(name, text), ("tools/tools.afkd", TOOLS)], name);
        match refused(outcome) {
            ConfigError::NotAfkdFile { path } => assert_eq!(path, dir.path().join(name)),
            other => panic!("{name}: {other:?}"),
        }
    }
}

/// A missing entry is the one [`ConfigError::ReadMainConfig`], even where a v1
/// `afkd.conf` sits beside it: nothing else is read in its place.
#[test]
fn a_missing_entry_is_read_main_config() {
    for files in [
        &[][..],
        &[("afkd.conf", "service hello { trigger none }\n")][..],
    ] {
        let (dir, outcome) = load(files);
        match refused(outcome) {
            ConfigError::ReadMainConfig { path } => {
                assert_eq!(path, dir.path().join("daemon.afkd"));
            }
            other => panic!("{other:?}"),
        }
    }
    // A directory named like the entry is not a file either.
    let (dir, outcome) = load(&[("daemon.afkd/x.afkd", "\n")]);
    match refused(outcome) {
        ConfigError::ReadMainConfig { path } => assert_eq!(path, dir.path().join("daemon.afkd")),
        other => panic!("{other:?}"),
    }
}
