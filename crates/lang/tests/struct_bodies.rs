//! Struct bodies (reference §5.3): `Name :: struct { field: type, … }` declares a type
//! whose fields may carry a default, be optional, or be a proc typed `proc(params) -> T`,
//! filled in at the top level as `NAME :: Name { key value … }` under every rule of a
//! settings body. A struct constant is a value of its struct's type: its fields are read
//! with `.`, its proc fields are called, and it is fixed at load. What loads clean and
//! what each mistake reports are the cases in `conformance/structs/`; these tests pin
//! what a load makes of one: its syntax tree, its constants' values, its proc fields'
//! procs and how `afk fmt` prints it.

use std::fmt::Write as _;

use afkd_lang::ir::Program;
use afkd_lang::{format, resolve, InstalledPlugin, Lint, PluginShape, Value};

use crate::support::{
    self, assert_text, build_ir, case_source, check_diagnostics, config_dir, env_of, load_dir,
    tree, with_env,
};

/// The reference §2.5 and §5.3 example with a proc that ships every struct constant: the
/// case that checks it clean.
const EXAMPLE: &str = include_str!("conformance/structs/the_card_example_validates.afk");

/// The IR of a tree of `files`, which must build clean.
#[track_caller]
fn ir_of(files: &[(&str, &str)]) -> Program {
    let dir = config_dir(files);
    build_ir(dir.path(), &[], &[])
        .unwrap_or_else(|errors| panic!("expected a clean build:\n{errors}"))
}

/// Each struct constant of package `pkg` of a tree of `files`, under the environment
/// `vars`, one per line: its identity and struct, and each field's value; and each
/// constant list, by value.
fn struct_constants(files: &[(&str, &str)], vars: &[(&str, &str)], pkg: &str) -> String {
    let dir = config_dir(files);
    let program = load_dir(dir.path(), &[]);
    let env = env_of(vars);
    let resolved = resolve(&program, &with_env(&[], &env));
    let mut out = String::new();
    for declared in resolved.packages[pkg].names.values() {
        match &declared.value {
            Some(Value::Struct { name, fields }) => {
                let fields: Vec<String> = fields
                    .iter()
                    .map(|(name, value)| format!("{name} = {value}"))
                    .collect();
                let braced = if fields.is_empty() {
                    "{ }".to_owned()
                } else {
                    format!("{{ {} }}", fields.join(", "))
                };
                let _ = writeln!(out, "{} :: {name} {braced}", declared.identity);
            }
            Some(value @ Value::List(_)) => {
                let _ = writeln!(out, "{} = {value}", declared.identity);
            }
            _ => {}
        }
    }
    out
}

#[test]
fn the_struct_example_prints_folds_and_formats() {
    let src = case_source(EXAMPLE);
    assert_text(
        &tree(src),
        r#"import "std:int" Std
Target :: struct { host: str, retries: int = 3, notify: str?, on_done: proc()? }
STAGING :: Target
  host "staging.example.com"
  on_done()
    $ ./notify.sh staging
PRODUCTION :: Target
  host "example.com"
  retries 5
deploy :: proc(t: Target)
  $ ./deploy.sh #{t.host}
  hook := t.on_done
  if (hook != nil)
    hook()
TARGETS :: [STAGING, PRODUCTION]
ship_all :: proc()
  deploy(STAGING)
  deploy(PRODUCTION)
  hook := PRODUCTION.on_done
  if (hook != nil)
    hook()
  for t in TARGETS
    $ echo #{t.host} #{int.to_str(t.retries)} #{(t.notify ?? "–")}
"#,
    );
    // `PRODUCTION.retries` is 5 and `STAGING.retries` 3, its default; `notify`, left
    // out of both, is nil; a written proc field is the proc `<constant>::<field>`, and
    // one left out is nil.
    assert_text(
        &struct_constants(&[("daemon.afk", src)], &[], "main"),
        r#"PRODUCTION :: Target { host = "example.com", notify = nil, on_done = nil, retries = 5 }
STAGING :: Target { host = "staging.example.com", notify = nil, on_done = STAGING::on_done, retries = 3 }
TARGETS = [ Target{ host: "staging.example.com", notify: nil, on_done: STAGING::on_done, retries: 3 }, Target{ host: "example.com", notify: nil, on_done: nil, retries: 5 } ]
"#,
    );
    // `afk fmt` aligns a constant's keys and keeps a blank line around its proc field, and
    // a struct's fields print one per line.
    let formatted = format(src, support::agents()).expect("the example formats");
    assert_text(
        &formatted,
        r#"import "std:int"

Target :: struct {
  host: str,
  retries: int = 3,
  notify: str?,
  on_done: proc()?,
}

STAGING :: Target {
  host "staging.example.com"

  on_done proc() {
    $ ./notify.sh staging
  }
}

PRODUCTION :: Target {
  host    "example.com"
  retries 5
}

deploy :: proc(t: Target) {
  $ ./deploy.sh #{t.host}
  hook := t.on_done
  if hook != nil {
    hook()
  }
}

TARGETS :: [STAGING, PRODUCTION]

ship_all :: proc() {
  deploy(STAGING)
  deploy(PRODUCTION)
  hook := PRODUCTION.on_done
  if hook != nil {
    hook()
  }
  for t in TARGETS {
    $ echo #{t.host} #{int.to_str(t.retries)} #{t.notify ?? "–"}
  }
}
"#,
    );
    assert_eq!(
        format(&formatted, support::agents()).as_ref(),
        Ok(&formatted)
    );
    assert_eq!(tree(&formatted), tree(src));
}

#[test]
fn struct_constants_build_proc_field_procs() {
    // Each written proc field is a proc of its own under `<constant>::<field>`, with its
    // parameters as the constant writes them; a proc field left out builds none.
    let src = format!(
        "{}\nREVIEWED :: Target {{\n  host \"review ✓.example.com\"\n  on_done proc() {{\n    log :: proc(line: str) {{\n      $ echo #{{line}}\n    }}\n    log(\"done — 完了\")\n  }}\n}}\n",
        case_source(EXAMPLE)
    );
    let ir = ir_of(&[("daemon.afk", &src)]);
    let procs: Vec<(&str, usize, Vec<&str>)> = ir
        .procs
        .iter()
        .map(|p| {
            let params = p.code.params.iter().map(|p| p.name.as_str()).collect();
            (p.origin.identity.as_str(), p.origin.line, params)
        })
        .collect();
    assert_eq!(
        procs,
        [
            ("STAGING::on_done", 11, vec![]),
            ("deploy", 21, vec!["t"]),
            ("ship_all", 31, vec![]),
            ("REVIEWED::on_done::log", 46, vec!["line"]),
            ("REVIEWED::on_done", 45, vec![]),
        ]
    );
}

#[test]
fn struct_constants_across_packages() {
    // `deploy.STAGING`'s proc field's proc is `deploy.STAGING::on_done`.
    let files = [
        (
            "daemon.afk",
            case_source(include_str!(
                "conformance/structs/struct_constants_across_packages/daemon.afk"
            )),
        ),
        (
            "deploy/targets.afk",
            include_str!("conformance/structs/struct_constants_across_packages/deploy/targets.afk"),
        ),
    ];
    let ir = ir_of(&files);
    let procs: Vec<&str> = ir
        .procs
        .iter()
        .map(|p| p.origin.identity.as_str())
        .collect();
    assert_eq!(
        procs,
        ["deploy.STAGING::on_done", "ship", "LOCAL_TARGET::on_done"]
    );
    assert_text(
        &struct_constants(&files, &[], "deploy"),
        r#"deploy.STAGING :: deploy.Target { host = "staging.example.com", on_done = deploy.STAGING::on_done }
"#,
    );
    assert_text(
        &struct_constants(&files, &[], "main"),
        r#"LOCAL_TARGET :: deploy.Target { host = "localhost", on_done = LOCAL_TARGET::on_done }
"#,
    );
}

#[test]
fn a_body_setting_reads_a_constant_key_with_brackets() {
    let files = [(
        "daemon.afk",
        case_source(include_str!(
            "conformance/structs/a_body_setting_reads_a_constant_key_with_brackets.afk"
        )),
    )];
    let out = struct_constants(&files, &[], "main");
    let fields = |identity: &str| {
        let line = out.lines().find(|line| line.starts_with(identity));
        line.unwrap_or_else(|| panic!("no struct constant {identity}:\n{out}"))
            .split_once(" :: ")
            .map(|(_, rest)| rest.to_owned())
    };
    assert_eq!(
        fields("BRACKETED").as_deref(),
        Some(r#"Target { dir = "/srv/ブログ 📝", url = "https://ui — 日本/x" }"#)
    );
}

#[test]
fn settings_values_take_every_settings_form() {
    // Each settings form folds to its value: the enum's word, the lone item as a list,
    // the struct constant by name and `env.get(…)` under the case's `HOME`.
    let files = [(
        "daemon.afk",
        case_source(include_str!(
            "conformance/structs/settings_values_take_every_settings_form.afk"
        )),
    )];
    let home = [("HOME", "/home/ünï")];
    assert_text(
        &struct_constants(&files, &home, "main"),
        r#"PAGER :: Hook { command = "./page.sh --to 'on call'" }
STAGING :: Target { backup = Hook{ command: "./page.sh --to 'on call'" }, home = "/home/ünï", host = "staging.example.com", labels = { }, notify = nil, regions = [ "us-east" ], repo = Repo{ branch: "日本/main", path: "/srv/リポ" }, stage = "Stable", stages = [ "Canary" ] }
"#,
    );
}

/// What [`a_default_typed_field_folds_as_a_typed_one`] declares beside its structs: the
/// enums, a proc and a struct constant named for an enum's members, and the constants and
/// the struct constant of another struct the defaults read an enum member through.
const SHADOWED: &str = r#"Mode :: enum { Fast, Safe }
Stage :: enum { Canary, Stable }

safe :: proc() {
}

STABLE :: Base { }

SHARED :: Base { }

DEFAULT_MODE :: Mode.Fast
MODES :: { a: Mode.Fast }
MODE_LIST :: [ Mode.Fast ]

Defaults :: struct { mode: Mode }
PRESET :: Defaults{ mode: Mode.Fast }

ONE :: Target {
  host   "one — 一"
  mode   Safe
  mode2  Safe
  mode3  Safe
  mode4  Safe
  mode5  Safe
  mode6  Safe
  tags   Stable
  labels { a: Stable, b: Canary }
  names  "日本語"
}

TWO :: Target {
  host    "two"
  retries 5
  tags    [ Canary, Stable ]
  labels  { }
}

THREE :: Target {
  host "three"
}
"#;

#[test]
fn a_default_typed_field_folds_as_a_typed_one() {
    // Each field written `name := default` takes a setting as the same field written
    // with its type: a bare word that names a proc or a struct constant as well as a member
    // of the field's enum is that member, through every read a default reaches the enum by,
    // a lone item is a list of it, and a field left out is its default.
    let untyped = r#"Base :: struct { mode := Mode.Fast }

Target :: struct {
  host:   str,
  retries := 3,
  pause   := 5s,
  label   := "café — カフェ",
  mode    := Mode.Fast,
  mode2   := DEFAULT_MODE,
  mode3   := SHARED.mode,
  mode4   := MODES["a"] ?? Mode.Fast,
  mode5   := MODE_LIST[0] ?? Mode.Fast,
  mode6   := PRESET.mode,
  tags    := [ Stage.Canary ],
  labels  := { a: Stage.Canary },
  names   := [ "日本" ],
}
"#;
    let typed = r#"Base :: struct { mode: Mode = Mode.Fast }

Target :: struct {
  host:    str,
  retries: int = 3,
  pause:   duration = 5s,
  label:   str = "café — カフェ",
  mode:    Mode = Mode.Fast,
  mode2:   Mode = DEFAULT_MODE,
  mode3:   Mode = SHARED.mode,
  mode4:   Mode = MODES["a"] ?? Mode.Fast,
  mode5:   Mode = MODE_LIST[0] ?? Mode.Fast,
  mode6:   Mode = PRESET.mode,
  tags:    list[Stage] = [ Stage.Canary ],
  labels:  map[str, Stage] = { a: Stage.Canary },
  names:   list[str] = [ "日本" ],
}
"#;
    let folded = |structs: &str| {
        let src = format!("{structs}\n{SHADOWED}");
        let files = [("daemon.afk", src.as_str())];
        let dir = config_dir(&files);
        assert_eq!(check_diagnostics(dir.path()), [], "{structs}");
        ir_of(&files);
        struct_constants(&files, &[], "main")
    };
    let out = folded(untyped);
    assert_eq!(out, folded(typed));
    assert_text(
        &out,
        r#"MODE_LIST = [ "Fast" ]
ONE :: Target { host = "one — 一", label = "café — カフェ", labels = { a: "Stable", b: "Canary" }, mode = "Safe", mode2 = "Safe", mode3 = "Safe", mode4 = "Safe", mode5 = "Safe", mode6 = "Safe", names = [ "日本語" ], pause = 5s, retries = 3, tags = [ "Stable" ] }
PRESET :: Defaults { mode = "Fast" }
SHARED :: Base { mode = "Fast" }
STABLE :: Base { mode = "Fast" }
THREE :: Target { host = "three", label = "café — カフェ", labels = { a: "Canary" }, mode = "Fast", mode2 = "Fast", mode3 = "Fast", mode4 = "Fast", mode5 = "Fast", mode6 = "Fast", names = [ "日本" ], pause = 5s, retries = 3, tags = [ "Canary" ] }
TWO :: Target { host = "two", label = "café — カフェ", labels = { }, mode = "Fast", mode2 = "Fast", mode3 = "Fast", mode4 = "Fast", mode5 = "Fast", mode6 = "Fast", names = [ "日本" ], pause = 5s, retries = 5, tags = [ "Canary", "Stable" ] }
"#,
    );
}

#[test]
fn a_conf_packs_struct_literal_is_not_asked_for_a_body() {
    // `afk fmt` does not read a conf pack's package, so it would not write the literal of a
    // struct the pack declares as a body, and the rule does not report it; the literal of the
    // config's own struct beside it is reported.
    let dir = config_dir(&[
        (
            "daemon.afk",
            "import \"@test/notes\"\n\nTeam :: struct {\n  key: str,\n}\n\n\
             MINE :: Team{ key: \"a\" }\n\nPACKED :: notes.Team{ key: \"b\" }\n",
        ),
        (
            "plugins/@test/notes/notes.afk",
            "Team :: struct {\n  key: str,\n}\n",
        ),
    ]);
    let installed = [InstalledPlugin {
        name: "@test/notes".into(),
        dir: dir.path().join("plugins/@test/notes"),
        shape: PluginShape::ConfPack,
    }];
    let program = load_dir(dir.path(), &installed);
    assert!(
        !program.has_errors(),
        "{}",
        support::rendered(&program, &program.diagnostics)
    );
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&installed, &env));
    let flagged: Vec<&str> = resolved
        .diagnostics
        .iter()
        .filter(|d| d.diagnostic.lint == Some(Lint::StructConstantBody))
        .map(|d| d.diagnostic.message.as_str())
        .collect();
    assert_eq!(flagged, ["write MINE as a settings body"]);
}

#[test]
fn a_field_and_a_parameter_default_report_alike() {
    // A default that does not show its type is one error on a struct field and on a
    // parameter, with the same message and hint.
    let reported = |src: String| {
        let dir = config_dir(&[("daemon.afk", &src)]);
        let diagnostics = check_diagnostics(dir.path());
        let [one] = diagnostics.as_slice() else {
            panic!("expected one diagnostic for {src}, got {diagnostics:?}");
        };
        let hints: Vec<&str> = one.labels.iter().map(|l| l.message.as_str()).collect();
        (one.message.clone(), hints.join("\n"))
    };
    for default in ["nil", "( nil )", "[ ]", "{ }"] {
        let field = reported(format!("Target :: struct {{ x := {default} }}\n"));
        let param = reported(format!("p :: proc(x := {default}) {{\n}}\n"));
        assert_eq!(field, param, "{default}");
        assert!(
            field.1.contains("write `x: T = default`"),
            "{default}: {field:?}"
        );
    }
    // A member's word is no type either, and is an unknown name that writes its enum in full.
    for default in ["Canary", "( Canary )"] {
        let field = reported(format!(
            "Stage :: enum {{ Canary }}\nTarget :: struct {{ x := {default} }}\n"
        ));
        let param = reported(format!(
            "Stage :: enum {{ Canary }}\np :: proc(x := {default}) {{\n}}\n"
        ));
        assert_eq!(field, param, "{default}");
        assert_eq!(field.0, "unknown name \"Canary\"", "{default}");
        assert!(
            field.1.contains("did you mean Stage.Canary?"),
            "{default}: {field:?}"
        );
    }
}
