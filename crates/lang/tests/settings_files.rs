//! Settings-only files (reference §13.9): a plugin config file parses as top-level `key value`
//! settings, read here as the body `parse_settings` builds and the file a load finds. That
//! a `package` line, an import, a declaration or code in one is an error is the conformance
//! cases in `tests/conformance/config_files/`.

use afkd_lang::ast::{ExprKind, SettingValue};
use afkd_lang::{
    load_from, parse_settings, Diagnostic, InstalledPlugin, LoadOptions, PluginShape, SourceFile,
    Tests, Tree,
};

use crate::support;

/// The path the fixtures are displayed as.
const PATH: &str = "plugins/@examples/web_ui.afk";

/// A companion's config file, with a nested body, lists and `env.get`.
const WEB_UI: &str = r#"// ~/.config/afkd/plugins/@examples/web_ui.afk
port  8080
token env.get("WEB_UI_TOKEN") ?? "REPLACE_ME"
theme Dark

panels {
  board   { origins [ "https://ウェブ.example" ] }
  history {
    origins [ ]
    limit   50
  }
  logs { tail { lines 200 }; wrap true }
}
"#;

/// Every diagnostic `parse_settings` raises for `src`, rendered against [`PATH`].
fn diagnostics(src: &str) -> String {
    let file = SourceFile::new(PATH, src);
    parse_settings(src, support::agents())
        .diagnostics
        .iter()
        .map(|d| d.render(&file))
        .collect()
}

#[track_caller]
fn assert_diagnostics(src: &str, expected: &str) {
    assert_eq!(diagnostics(src), expected, "for {src:?}");
}

#[test]
fn a_plugin_config_file_parses_clean() {
    assert_diagnostics(WEB_UI, "");
    let body = parse_settings(WEB_UI, support::agents()).body;
    let keys: Vec<&str> = body.settings.iter().map(|s| s.key.name.as_str()).collect();
    assert_eq!(keys, ["port", "token", "theme", "panels"]);
    assert_eq!(body.span.end, WEB_UI.len());

    let SettingValue::Body(panels) = &body.settings[3].value else {
        panic!("`panels` is a nested body: {:?}", body.settings[3].value);
    };
    let names: Vec<&str> = panels
        .settings
        .iter()
        .map(|s| s.key.name.as_str())
        .collect();
    assert_eq!(names, ["board", "history", "logs"]);
    let SettingValue::Body(history) = &panels.settings[1].value else {
        panic!("`history` is a nested body");
    };
    // `origins [ ]` is an empty list, not a block.
    assert!(matches!(
        &history.settings[0].value,
        SettingValue::Expr(e) if matches!(&e.kind, ExprKind::List(items) if items.is_empty())
    ));
}

#[test]
fn a_load_reads_a_plugin_config_file_or_finds_none() {
    let dir = tempfile::tempdir().unwrap();
    let entry = dir.path().join("daemon.afk");
    std::fs::write(&entry, "").unwrap();
    let plugin_dir = dir.path().join("plugins/@examples/web_ui");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    let installed = [InstalledPlugin {
        name: "@examples/web_ui".to_owned(),
        dir: plugin_dir,
        shape: PluginShape::Companion,
    }];
    let options = LoadOptions {
        installed: &installed,
        by_hand: false,
        agents: support::agents(),
        tests: Tests::Skip,
    };
    let config = || {
        load_from(Tree::Disk, &entry, &options)
            .plugin_configs
            .remove("@examples/web_ui")
    };
    assert!(config().is_none());

    let path = dir.path().join(PATH);
    std::fs::write(&path, WEB_UI).unwrap();
    let file = config().expect("the file is there");
    assert_eq!(file.source.path(), PATH);
    assert_eq!(file.diagnostics, Vec::<Diagnostic>::new());
    assert_eq!(file.body.settings.len(), 4);

    std::fs::write(&path, b"theme Dark\n// caf\xe9\n").unwrap();
    let file = config().expect("the file is there");
    let rendered: Vec<String> = file
        .diagnostics
        .iter()
        .map(|d| d.render(&file.source))
        .collect();
    assert_eq!(
        rendered,
        [format!(
            "{PATH}:1:1: error: the file is not UTF-8 text\n\n^\n  hint: save it as UTF-8\n"
        )]
    );
}
