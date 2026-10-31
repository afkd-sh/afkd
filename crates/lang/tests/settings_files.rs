//! Settings-only files (lang-v2 §16.4, §17.2): `top.afkd` and plugin config files parse
//! as top-level `key value` settings, read here as the body `parse_settings` builds and
//! the file `load_settings` finds. That a `package` line, an import, a declaration or code
//! in one is an error is the conformance cases in `tests/conformance/config_files/`.

use afkd_lang::ast::{ExprKind, SettingValue};
use afkd_lang::{load_settings, parse_settings, Diagnostic, SourceFile};

/// §17.2's example, verbatim.
const TOP_CONF: &str = r#"// ~/.config/afkd/top.afkd
endpoint "orion:8788"
password env.get("AFKD_PASSWORD") ?? "REPLACE_ME"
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
fn load_settings_reads_a_file_or_finds_none() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("top.afkd");
    assert!(load_settings(&path, "top.afkd").is_none());

    std::fs::write(&path, TOP_CONF).unwrap();
    let file = load_settings(&path, "top.afkd").expect("the file is there");
    assert_eq!(file.source.path(), "top.afkd");
    assert_eq!(file.diagnostics, Vec::<Diagnostic>::new());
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
