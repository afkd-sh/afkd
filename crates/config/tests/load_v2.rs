//! `load_v2` (lang-v2 §21.3): a v2 tree loaded into the collecting load's outcome, each
//! diagnostic carried rendered in the §18.1 shape — the load's and the checker's, and a
//! lowering error too — and the files it read listed `main` first.

use std::fs;

use afkd_config::{load_v2, ConfigError, ConfigWarning, LoadOutcome, V2Options};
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
    let dir = tempfile::tempdir().expect("a temp dir");
    for (rel, text) in files {
        let path = dir.path().join(rel);
        fs::create_dir_all(path.parent().expect("a parent")).expect("mk a package dir");
        fs::write(path, text).expect("write a config file");
    }
    let env = |_: &str| None;
    let outcome = load_v2(
        &dir.path().join("daemon.afkd"),
        &V2Options {
            installed: &[],
            schemas: &NoPlugins,
            env: &env,
        },
    );
    (dir, outcome)
}

const MAIN: &str =
    "import \"core\"; import \"core:schedule\"\n\nimport \"tools\"\n\nhello :: service(manual) {\n  on_run(run: core.Run) {\n    $ echo 日本\n  }\n}\n";
const TOOLS: &str =
    "import \"core\"; import \"core:schedule\"\n\nbeat :: service(interval) {\n  every 1h\n  on_run(run: core.Run) {\n    $ echo beat\n  }\n}\n";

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
            "import \"shared\"; import \"core\"; import \"core:schedule\"\nimport \"clients/acme\"\n\nhello :: service(manual) {\n  on_run(run: core.Run) {\n    $ echo 監視\n  }\n}\n",
        ),
        (
            "shared/queues.afkd",
            "import \"core\"; import \"core:schedule\"\nx :: service(manual) {\n  on_run(run: core.Run) {\n    $ echo shared\n  }\n}\n",
        ),
        (
            "clients/acme/請求.afkd",
            "import \"core\"; import \"core:schedule\"\ny :: service(interval) {\n  every 1h\n  description \"Acme — 請求書の送付\"\n  on_run(run: core.Run) {\n    $ echo acme\n  }\n}\n",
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
            "import \"core\"; import \"core:schedule\"\n\nimport \"tools\"\n\nhello :: service(manual) {\n  on_run(run: core.Run) {\n    n := 1 + \"x\"\n  }\n}\n",
        ),
        (
            "tools/tools.afkd",
            "import \"core\"; import \"core:schedule\"\n\nbeat :: service(interval) {\n  evrey 1h\n  on_run(run: core.Run) {\n    $ echo beat\n  }\n}\n",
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
fn a_lowering_error_renders_in_the_18_1_shape() {
    // Text the runtime would read as a run reference checks clean but cannot be lowered;
    // it still comes back with its file's source line and carets.
    let (dir, outcome) = load(&[(
        "daemon.afkd",
        "import \"core\"; import \"core:schedule\"\n\nhello :: service(manual) {\n  description \"keep @{run:name} ✓ literal\"\n  on_run(run: core.Run) {\n    $ true\n  }\n}\n",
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
