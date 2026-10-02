//! Settings-only files (lang-v2 §16.4, §17.2): `top.afkd` and plugin config files parse
//! as top-level `key value` settings, and a `package` line, an import, a declaration or
//! code in one is an error, each as the full §18.1 text a user reads.

use afkd_lang::ast::{ExprKind, SettingValue};
use afkd_lang::{load_settings, parse_settings, SourceFile};

/// §17.2's example, verbatim.
const TOP_CONF: &str = r#"// ~/.config/afkd/top.afkd
endpoint "orion:8788"
password env.AFKD_PASSWORD
color    truecolor

keys {
  global   { quit [ "ctrl-q" ] }
  overview {
    filter        [ "s" ]
    service_start [ "ctrl-s" ]
    show_info     [ ]
  }
  output {
    focus_next [ "w" ]
    tree { follow_frontier [ "ctrl-g" ] }
    log  { half_up [ "ctrl-b" ]; half_down [ "ctrl-f" ] }
  }
}
"#;

/// Every diagnostic `parse_settings` raises for `src`, rendered against `top.afkd`.
fn diagnostics(src: &str) -> String {
    let file = SourceFile::new("top.afkd", src);
    parse_settings(src)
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
fn the_top_conf_example_parses_clean() {
    assert_diagnostics(TOP_CONF, "");
    let body = parse_settings(TOP_CONF).body;
    let keys: Vec<&str> = body.settings.iter().map(|s| s.key.name.as_str()).collect();
    assert_eq!(keys, ["endpoint", "password", "color", "keys"]);
    assert_eq!(body.span.end, TOP_CONF.len());

    let SettingValue::Body(keys) = &body.settings[3].value else {
        panic!("`keys` is a nested body: {:?}", body.settings[3].value);
    };
    let scopes: Vec<&str> = keys.settings.iter().map(|s| s.key.name.as_str()).collect();
    assert_eq!(scopes, ["global", "overview", "output"]);
    let SettingValue::Body(overview) = &keys.settings[1].value else {
        panic!("`overview` is a nested body");
    };
    // `show_info [ ]` unbinds the action: an empty list, not a block.
    assert!(matches!(
        &overview.settings[2].value,
        SettingValue::Expr(e) if matches!(&e.kind, ExprKind::List(items) if items.is_empty())
    ));
}

#[test]
fn the_plugin_config_example_parses_clean() {
    // §16.4's example.
    let src = "// ~/.config/afkd/plugins/@examples/web_ui.afkd\nport  8080\ntheme dark\ntoken env.WEB_UI_TOKEN\n";
    assert_diagnostics(src, "");
    let keys: Vec<String> = parse_settings(src)
        .body
        .settings
        .into_iter()
        .map(|s| s.key.name)
        .collect();
    assert_eq!(keys, ["port", "theme", "token"]);
}

#[test]
fn a_settings_file_has_no_imports_and_no_package_line() {
    assert_diagnostics(
        "package main\nendpoint \"orion:8788\"\n",
        r#"top.afkd:1:1: error: a file's package is its directory; delete this line
package main
^^^^^^^^^^^^
  hint: without it, the file goes on with `endpoint "orion:8788"` (top.afkd:2)
"#,
    );
    assert_diagnostics(
        "endpoint \"orion:8788\"\nimport \"shared\"\n",
        r#"top.afkd:2:1: error: a settings file has no imports
import "shared"
^^^^^^
  hint: `top.afkd` and plugin config files hold settings only
"#,
    );
}

#[test]
fn a_settings_file_declares_nothing() {
    assert_diagnostics(
        "PORT :: 8080\nport PORT\n",
        r#"top.afkd:1:1: error: a settings file declares nothing
PORT :: 8080
^^^^
  hint: write `key value`
"#,
    );
    assert_diagnostics(
        "hooks[repo] :: 1\n",
        r#"top.afkd:1:1: error: a settings file declares nothing
hooks[repo] :: 1
^^^^^
  hint: write `key value`
"#,
    );
}

#[test]
fn a_settings_file_holds_no_code() {
    assert_diagnostics(
        "port 8080\non_run { sh(\"make deploy\") }\n",
        r#"top.afkd:2:8: error: a settings file holds no code
on_run { sh("make deploy") }
       ^^^^^^^^^^^^^^^^^^^^^
  hint: code lives in the config tree's services; this file takes `key value` settings
"#,
    );
    // A slot, parameters and all, and one with nothing in its body.
    assert_diagnostics(
        "on_run(run) {\n  $ echo #{run.id} → 本番\n}\non_stop() { }\n",
        r#"top.afkd:1:7: error: a settings file holds no code
on_run(run) {
      ^^^^^^^
  hint: code lives in the config tree's services; this file takes `key value` settings
top.afkd:4:8: error: a settings file holds no code
on_stop() { }
       ^^^^^^
  hint: code lives in the config tree's services; this file takes `key value` settings
"#,
    );
    // At any depth, and a block spanning lines is underlined to the end of its first.
    assert_diagnostics(
        "keys {\n  global {\n    quit {\n      notify(\"通知 👋\")\n    }\n  }\n}\n",
        r#"top.afkd:3:10: error: a settings file holds no code
    quit {
         ^
  hint: code lives in the config tree's services; this file takes `key value` settings
"#,
    );
    // Empty braces read as an empty map or body.
    assert_diagnostics("theme { }\nkeys {\n  global { }\n}\n", "");
}

#[test]
fn a_stray_closing_brace() {
    assert_diagnostics(
        "color truecolor\n}\n",
        "top.afkd:2:1: error: unmatched `}`\n}\n^\n  \
         hint: nothing before it opens it: delete it, or add the `{` it closes\n",
    );
}

#[test]
fn load_settings_reads_a_file_or_finds_none() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("top.afkd");
    assert!(load_settings(&path, "top.afkd").is_none());

    std::fs::write(&path, TOP_CONF).unwrap();
    let file = load_settings(&path, "top.afkd").expect("the file is there");
    assert_eq!(file.source.path(), "top.afkd");
    assert!(file.diagnostics.is_empty());
    assert_eq!(file.body.settings.len(), 4);

    std::fs::write(&path, b"color truecolor\n// caf\xe9\n").unwrap();
    let file = load_settings(&path, "top.afkd").expect("the file is there");
    let rendered: Vec<String> = file
        .diagnostics
        .iter()
        .map(|d| d.render(&file.source))
        .collect();
    assert_eq!(
        rendered,
        ["top.afkd:1:1: error: the file is not UTF-8 text\n\n^\n  hint: save it as UTF-8\n"]
    );
}
