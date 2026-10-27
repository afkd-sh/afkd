//! The client file `top.afkd` (lang-v2 §17.2): `afkd top` checks and reads it, and `afkd
//! validate` never does (§17.2, §18.2), as the `daemon/validate_never_reads_top_afkd` check
//! case pins, so its checks are tested here rather than as conformance cases. Each check
//! pins the full §18.1 diagnostic, whose headline is the line `afkd top` prints, and each
//! read the values `afkd top` gets back; its `password` reads as the `daemon` block's does.
//!
//! A settings file's syntax, which `top.afkd` shares with a plugin's config file, is the
//! conformance cases in `tests/conformance/config_files/`, and the `daemon` block's
//! checks are in `tests/conformance/daemon/`.

use afkd_lang::ir::{Setting, SettingValue as IrValue, Settings};
use afkd_lang::{check_top, parse_settings, top_settings, SettingsFile, SourceFile, Value};
use support::{assert_text, config_dir};

mod support;

/// `src` as a settings file read from `top.afkd`.
fn settings_file(src: &str) -> SettingsFile {
    let parsed = parse_settings(src);
    SettingsFile {
        file: None,
        source: SourceFile::new("top.afkd", src),
        body: parsed.body,
        diagnostics: parsed.diagnostics,
    }
}

/// `check_top`'s diagnostics for `src`, under the environment `vars`.
fn top(src: &str, vars: &[(&str, &str)]) -> String {
    let file = settings_file(src);
    let env = support::env_of(vars);
    check_top(&file, &env)
        .iter()
        .map(|d| d.render(&file.source))
        .collect()
}

#[test]
fn top_conf_is_checked() {
    // §17.2's example.
    let example = r#"// ~/.config/afkd/top.afkd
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
    assert_text(&top(example, &[("AFKD_PASSWORD", "s3cret")]), "");
    assert_text(
        &top(
            r#"endpoint orion
colour   truecolor
color    rainbow
password run.id
keys {
  global { quit "ctrl-q" }
  output { focus_next [ "w", 1 ] }
}
keys { }
"#,
            &[],
        ),
        r#"top.afkd:1:10: error: unknown name "orion"
endpoint orion
         ^^^^^
  hint: a string is quoted: "orion"
top.afkd:2:1: error: unknown setting "colour" for top.afkd
colour   truecolor
^^^^^^
  hint: did you mean "color"?
top.afkd:3:10: error: color has no value "rainbow"
color    rainbow
         ^^^^^^^
  hint: write one of its words, such as color ansi
  note: color takes ansi, truecolor or auto
top.afkd:4:10: error: a settings file value is a literal or env.get(…)
password run.id
         ^^^^^^
  hint: write the value itself, or env.get("NAME") ?? … to read it from the environment
top.afkd:7:30: error: expected string, found int
  output { focus_next [ "w", 1 ] }
                             ^
  note: setting "focus_next" takes a list[string]
  hint: write "1"
top.afkd:9:1: error: setting "keys" is set twice
keys { }
^^^^
  note: the first is here (top.afkd:5)
  hint: remove one of them
"#,
    );
}

/// `top_settings`' read of `src`, under the environment `vars`, its errors rendered.
fn top_read(src: &str, vars: &[(&str, &str)]) -> Result<afkd_lang::TopRead, String> {
    let file = settings_file(src);
    let env = support::env_of(vars);
    top_settings(&file, &env)
        .map_err(|diagnostics| diagnostics.iter().map(|d| d.render(&file.source)).collect())
}

fn text(t: &str) -> IrValue {
    IrValue::Value(Value::Str(t.into()))
}

fn setting(key: &str, value: IrValue, line: usize) -> Setting {
    Setting {
        key: key.into(),
        value,
        line,
    }
}

#[test]
fn top_settings_reads_a_clean_file_back() {
    // §17.2's shape with the values that break a reader: an env var holding spaces and
    // wide glyphs, a `??` default, a word, nested `keys` bodies, an unbinding `[ ]` and
    // empty braces.
    let src = r#"// ~/.config/afkd/top.afkd
endpoint "münchen.example:8788"
password env.get("AFKD_PASSWORD") ?? "unused"
color    truecolor

keys {
  global   { quit [ "ctrl-q", "ctrl-c" ] }
  overview { show_info [ ] }
  output   { tree { } }
}
"#;
    let read = top_read(src, &[("AFKD_PASSWORD", "s3cret 日本 ✓")]).expect("reads clean");
    assert!(read.color_fault.is_none());
    let list = |items: &[&str]| {
        IrValue::Value(Value::List(
            items.iter().map(|t| Value::Str((*t).into())).collect(),
        ))
    };
    assert_eq!(
        read.settings,
        Settings {
            entries: vec![
                setting("endpoint", text("münchen.example:8788"), 2),
                setting("password", text("s3cret 日本 ✓"), 3),
                setting("color", IrValue::Word("truecolor".into()), 4),
                setting(
                    "keys",
                    IrValue::Tree(Settings {
                        entries: vec![
                            setting(
                                "global",
                                IrValue::Tree(Settings {
                                    entries: vec![setting("quit", list(&["ctrl-q", "ctrl-c"]), 7)],
                                }),
                                7,
                            ),
                            setting(
                                "overview",
                                IrValue::Tree(Settings {
                                    entries: vec![setting("show_info", list(&[]), 8)],
                                }),
                                8,
                            ),
                            setting(
                                "output",
                                IrValue::Tree(Settings {
                                    entries: vec![setting(
                                        "tree",
                                        IrValue::Tree(Settings::default()),
                                        9
                                    )],
                                }),
                                9,
                            ),
                        ],
                    }),
                    6,
                ),
            ],
        }
    );
}

#[test]
fn a_top_conf_reads_bare_and_lone_chords_as_lists() {
    // The client's own reader shapes a leaf by the `keys` tree's type: a lone chord is a
    // list of one, and bare or wrapped chords the list their brackets make.
    let leaves = |keys: &str| {
        let read = top_read(&format!("color ansi\nkeys {{\n{keys}}}\n"), &[]).expect("reads clean");
        let Some(IrValue::Tree(keys)) = read.settings.get("keys").cloned() else {
            panic!("keys is a tree: {:?}", read.settings);
        };
        keys
    };
    let bare = leaves("  global { quit \"ctrl-q\" }\n  output {\n    focus_next \"w\",\n               \"→\"\n  }\n");
    let bracketed = leaves(
        "  global { quit [ \"ctrl-q\" ] }\n  output {\n    focus_next [ \"w\", \"→\" ]\n  }\n",
    );
    let leaf = |tree: &Settings, scope: &str, key: &str| match tree.get(scope) {
        Some(IrValue::Tree(scope)) => scope.get(key).cloned(),
        other => panic!("{scope} is a tree: {other:?}"),
    };
    for (scope, key, chords) in [
        ("global", "quit", &["ctrl-q"][..]),
        ("output", "focus_next", &["w", "→"]),
    ] {
        let list = IrValue::Value(Value::List(
            chords.iter().map(|c| Value::Str((*c).into())).collect(),
        ));
        assert_eq!(leaf(&bare, scope, key), Some(list.clone()), "{scope}.{key}");
        assert_eq!(leaf(&bracketed, scope, key), Some(list), "{scope}.{key}");
    }
}

#[test]
fn a_bad_color_is_set_aside_alone() {
    // Every way `color` can be wrong — a word outside the enum, a quoted word, an unset
    // variable, a second `color` — sets `color` aside and keeps the rest of the file, with
    // the first colour fault as the one line to print.
    for (color, headline) in [
        (
            "color neon",
            "top.afkd:3:7: error: color has no value \"neon\"",
        ),
        (
            "color \"truecolor\"",
            "top.afkd:3:7: error: truecolor is a bare word here",
        ),
        (
            "color env.get(\"AFKD_COLOR\")",
            "top.afkd:3:7: error: color takes a bare word",
        ),
        (
            "color ansi\ncolor truecolor",
            "top.afkd:4:1: error: setting \"color\" is set twice",
        ),
    ] {
        let src = format!(
            "endpoint \"h:1\"\npassword env.get(\"AFKD_PASSWORD\") ?? \"\"\n{color}\nkeys {{ global {{ quit [ \"ctrl-q\" ] }} }}\n"
        );
        let read = top_read(&src, &[("AFKD_PASSWORD", "s3cret")])
            .unwrap_or_else(|e| panic!("`{color}` drops only the colour:\n{e}"));
        let keys: Vec<&str> = read
            .settings
            .entries
            .iter()
            .map(|s| s.key.as_str())
            .collect();
        assert_eq!(keys, ["endpoint", "password", "keys"], "`{color}`");
        let fault = read.color_fault.expect("the colour fault");
        let rendered = fault.render(&SourceFile::new("top.afkd", src.as_str()));
        assert_eq!(rendered.lines().next(), Some(headline), "`{color}`");
    }
}

#[test]
fn top_reads_env_get_without_an_import() {
    // A settings file imports nothing, yet reads a variable: set, empty (a value, not
    // unset) and unset, which falls back. An empty password is an error of its own
    // (`top_password_rules`), so `endpoint` reads the empty one.
    let src = "endpoint env.get(\"AFKD_ENDPOINT\") ?? \"orion:8788\"\npassword env.get(\"AFKD_PASSWORD\") ?? \"REPLACE_ME\"\n";
    for (vars, endpoint, password) in [
        (
            &[("AFKD_PASSWORD", "s3cret — 日本 ✓")][..],
            "orion:8788",
            "s3cret — 日本 ✓",
        ),
        (&[("AFKD_ENDPOINT", "")][..], "", "REPLACE_ME"),
        (&[][..], "orion:8788", "REPLACE_ME"),
    ] {
        assert_eq!(top(src, vars), "", "{vars:?}");
        let read_back = top_read(src, vars).expect("reads clean");
        assert_eq!(
            read_back.settings.get("endpoint"),
            Some(&text(endpoint)),
            "{vars:?}"
        );
        assert_eq!(
            read_back.settings.get("password"),
            Some(&text(password)),
            "{vars:?}"
        );
    }
    // A read is a `string?`: a `string` key asks for its fallback.
    assert_text(
        &top(
            "password env.get(\"AFKD_PASSWORD\")\nendpoint env.get(\"AFKD_ENDPOINT\") ?? env.get(\"AFKD_HOST\") ?? 8788\ncolor env.get(3) ?? \"ansi\"\n",
            &[],
        ),
        r#"top.afkd:1:10: error: expected string, found string?
password env.get("AFKD_PASSWORD")
         ^^^^^^^^^^^^^^^^^^^^^^^^
  note: setting "password" takes a string
  hint: env.get("AFKD_PASSWORD") may be nil: give a fallback with env.get("AFKD_PASSWORD") ?? …
top.afkd:2:62: error: expected string, found int
endpoint env.get("AFKD_ENDPOINT") ?? env.get("AFKD_HOST") ?? 8788
                                                             ^^^^
  hint: the default of a variable is a string: write "…"
top.afkd:3:7: error: color takes a bare word
color env.get(3) ?? "ansi"
      ^^^^^^^^^^^^^^^^^^^^
  hint: write one of ansi, truecolor or auto
top.afkd:3:15: error: expected string, found int
color env.get(3) ?? "ansi"
              ^
  hint: write "3"
"#,
    );
}

#[test]
fn top_password_rules() {
    // §17.2: the client has no unauthenticated login to ask for, and leaving `password`
    // out already means "prompt me", so `nil`, `none` and an empty password are each an
    // error whose hint is to leave it out.
    let refused = [
        (
            "nil",
            &[][..],
            "2:10: error: password takes a string, not nil",
        ),
        (
            "none",
            &[][..],
            "2:10: error: password takes a string, not none",
        ),
        ("\"\"", &[][..], "2:10: error: password is empty"),
        (
            "env.get(\"AFKD_PASSWORD\") ?? \"s3cret ✓ 日本\"",
            &[("AFKD_PASSWORD", "")][..],
            "2:10: error: password is empty: AFKD_PASSWORD is set but empty",
        ),
    ];
    for (password, vars, headline) in refused {
        let src = format!("endpoint \"orion:8788\"\npassword {password}\n");
        let rendered = top(&src, vars);
        assert_eq!(
            rendered.lines().next(),
            Some(format!("top.afkd:{headline}").as_str()),
            "password {password}"
        );
        assert!(
            rendered.ends_with("  hint: leave password out to be prompted for it\n"),
            "password {password}: {rendered}"
        );
        assert!(top_read(&src, vars).is_err(), "password {password}");
    }
    // A non-empty password reads back as itself; none at all is no `password` setting.
    for (password, vars, read) in [
        ("\"s3cret — 日本 ✓\"", &[][..], "s3cret — 日本 ✓"),
        (
            "env.get(\"AFKD_PASSWORD\") ?? \"fallback\"",
            &[("AFKD_PASSWORD", "s3cret ✓")][..],
            "s3cret ✓",
        ),
        ("\"none\"", &[][..], "none"),
    ] {
        let src = format!("endpoint \"orion:8788\"\npassword {password}\n");
        assert_eq!(top(&src, vars), "", "password {password}");
        let read_back = top_read(&src, vars).expect("reads clean");
        assert_eq!(read_back.settings.get("password"), Some(&text(read)));
    }
    let read_back = top_read("endpoint \"orion:8788\"\n", &[]).expect("reads clean");
    assert_eq!(read_back.settings.get("password"), None);
}

#[test]
fn an_env_name_in_a_top_file_is_an_error_whose_fix_is_env_get() {
    // `env.NAME` is an error in a settings file too, one per read whether the variable is
    // set or not, and nothing after it is reported again: not unset, not never nil.
    let src = "password env.AFKD_PASSWORD\nendpoint env.get(\"AFKD_HOST\") ?? env.AFKD_ENDPOINT ?? \"orion:8788\"\n";
    let expected = r#"top.afkd:1:10: error: env.AFKD_PASSWORD is now env.get("AFKD_PASSWORD")
password env.AFKD_PASSWORD
         ^^^^^^^^^^^^^^^^^
  hint: write env.get("AFKD_PASSWORD")
  note: env.get(name) reads a variable when it is evaluated, and is nil when it is unset
top.afkd:2:34: error: env.AFKD_ENDPOINT is now env.get("AFKD_ENDPOINT")
endpoint env.get("AFKD_HOST") ?? env.AFKD_ENDPOINT ?? "orion:8788"
                                 ^^^^^^^^^^^^^^^^^
  hint: write env.get("AFKD_ENDPOINT")
  note: env.get(name) reads a variable when it is evaluated, and is nil when it is unset
"#;
    for vars in [
        &[][..],
        &[
            ("AFKD_PASSWORD", "s3cret — 日本 ✓"),
            ("AFKD_ENDPOINT", "orion:8788"),
        ][..],
    ] {
        assert_text(&top(src, vars), expected);
        assert_eq!(
            top_read(src, vars).err().as_deref(),
            Some(expected),
            "{vars:?}"
        );
    }
}

#[test]
fn an_error_outside_color_drops_the_whole_file() {
    // A fault anywhere else is the whole file's, and every diagnostic comes back — the
    // colour fault beside it too, so nothing is hidden.
    assert_text(
        &top_read("endpoint 5\ncolor neon\n", &[]).expect_err("an endpoint fault"),
        r#"top.afkd:1:10: error: expected string, found int
endpoint 5
         ^
  note: setting "endpoint" takes a string
  hint: write "5"
top.afkd:2:7: error: color has no value "neon"
color neon
      ^^^^
  hint: write one of its words, such as color ansi
  note: color takes ansi, truecolor or auto
"#,
    );
    assert!(top_read("endpoint \"h:1\"\ncolor truecolor\nkeys {\n", &[]).is_err());
    assert!(top_read("password env.get(\"AFKD_PASSWORD\")\ncolor ansi\n", &[]).is_err());
}

#[test]
fn a_setting_reads_the_same_in_a_definition_and_a_settings_file() {
    // `password` is a key of both the `daemon` block and `top.afkd`, checked by the
    // one shared rule, so a wrong value reads the same on both surfaces.
    let dir = config_dir(&[(
        "daemon.afkd",
        "\n\ndaemon {\nlisten \"127.0.0.1:8788\"\npassword 8788\n}\n",
    )]);
    let program = support::typecheck(dir.path(), &[], &[]);
    let file = top("endpoint \"orion:8788\"\npassword 8788\n", &[]);
    let body = |rendered: &str| rendered.split_once(": ").map(|(_, rest)| rest.to_string());
    assert_eq!(body(&program), body(&file));
    assert!(
        program.contains("error: expected string, found int"),
        "{program}"
    );
}
