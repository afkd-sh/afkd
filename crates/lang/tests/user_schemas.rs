//! User schemas (reference §5.4): `Name :: schema { field: type, … }` declares a settings
//! type whose fields may carry a default, be optional, or be a code slot typed
//! `proc(params) -> T`, filled in at the top level as `name :: Name { key value … }` under
//! every rule of a settings body. An instance is a value of its schema's type: its fields
//! are read with `.`, its slots are called, and it is fixed at load. What loads clean and
//! what each mistake reports are the cases in `conformance/schemas/`; these tests pin
//! what a load makes of one: its syntax tree, its instances' values, its slots' procs
//! and how `afkd fmt` prints it.

use std::fmt::Write as _;

use afkd_lang::ir::Program;
use afkd_lang::{format, resolve, Value};

use crate::support::{
    self, assert_text, build_ir, case_source, check_diagnostics, config_dir, env_of, load_dir,
    tree, with_env,
};

/// The reference §5.4 example with a proc that ships every instance: the case that checks it
/// clean.
const EXAMPLE: &str = include_str!("conformance/schemas/the_card_example_validates.afk");

/// The IR of a tree of `files`, which must build clean.
#[track_caller]
fn ir_of(files: &[(&str, &str)]) -> Program {
    let dir = config_dir(files);
    build_ir(dir.path(), &[], &[])
        .unwrap_or_else(|errors| panic!("expected a clean build:\n{errors}"))
}

/// Each instance of package `pkg` of a tree of `files`, under the environment `vars`, one
/// per line: its identity and schema, each field's value and each written slot's proc;
/// and each constant list, by value.
fn instances(files: &[(&str, &str)], vars: &[(&str, &str)], pkg: &str) -> String {
    let dir = config_dir(files);
    let program = load_dir(dir.path(), &[]);
    let env = env_of(vars);
    let resolved = resolve(&program, &with_env(&[], &env));
    let mut out = String::new();
    for declared in resolved.packages[pkg].names.values() {
        match &declared.value {
            Some(Value::Instance(instance)) => {
                let fields: Vec<String> = instance
                    .fields
                    .iter()
                    .map(|(name, value)| format!("{name} = {value}"))
                    .collect();
                let slots: Vec<String> = instance
                    .slots
                    .iter()
                    .map(|(name, proc)| format!("{name} -> {proc}"))
                    .collect();
                let braced = |items: Vec<String>| {
                    if items.is_empty() {
                        "{ }".to_owned()
                    } else {
                        format!("{{ {} }}", items.join(", "))
                    }
                };
                let _ = writeln!(
                    out,
                    "{} :: {} {} slots {}",
                    instance.identity,
                    instance.schema,
                    braced(fields),
                    braced(slots)
                );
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
fn the_schema_example_prints_folds_and_formats() {
    let src = case_source(EXAMPLE);
    assert_text(
        &tree(src),
        r#"import "afkd" Std
Target :: schema { host: str, retries: int = 3, notify: str?, on_done: proc() }
staging :: Target
  host "staging.example.com"
  on_done()
    $ ./notify.sh staging
production :: Target
  host "example.com"
  retries 5
deploy :: proc(t: Target)
  $ ./deploy.sh #{t.host}
  t.on_done()
TARGETS :: [staging, production]
ship_all :: proc()
  deploy(staging)
  deploy(production)
  production.on_done()
  for t in TARGETS
    $ echo #{t.host} #{t.retries} #{(t.notify ?? "–")}
"#,
    );
    // `production.retries` is 5 and `staging.retries` 3, its default; `notify`, left
    // out of both, is nil; a written slot is the proc `<instance>::<slot>`.
    assert_text(
        &instances(&[("daemon.afk", src)], &[], "main"),
        r#"TARGETS = [ staging, production ]
production :: Target { host = "example.com", notify = nil, retries = 5 } slots { }
staging :: Target { host = "staging.example.com", notify = nil, retries = 3 } slots { on_done -> staging::on_done }
"#,
    );
    // `afkd fmt` aligns an instance's keys and keeps a blank line around its slot, and
    // a schema's fields print one per line, as a struct's do.
    let formatted = format(src, support::agents()).expect("the example formats");
    assert_text(
        &formatted,
        r#"import "afkd"

Target :: schema {
  host: str,
  retries: int = 3,
  notify: str?,
  on_done: proc(),
}

staging :: Target {
  host "staging.example.com"

  on_done proc() {
    $ ./notify.sh staging
  }
}

production :: Target {
  host    "example.com"
  retries 5
}

deploy :: proc(t: Target) {
  $ ./deploy.sh #{t.host}
  t.on_done()
}

TARGETS :: [ staging, production ]

ship_all :: proc() {
  deploy(staging)
  deploy(production)
  production.on_done()
  for t in TARGETS {
    $ echo #{t.host} #{t.retries} #{t.notify ?? "–"}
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
fn instances_build_slot_procs() {
    // Each written slot is a proc of its own under `<instance>::<slot>`, with its
    // parameters as the instance writes them; a slot left out builds none.
    let src = format!(
        "{}\nreviewed :: Target {{\n  host \"review ✓.example.com\"\n  on_done proc() {{\n    log :: proc(line: str) {{\n      $ echo #{{line}}\n    }}\n    log(\"done — 完了\")\n  }}\n}}\n",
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
            ("staging::on_done", 12, vec![]),
            ("deploy", 22, vec!["t"]),
            ("ship_all", 29, vec![]),
            ("reviewed::on_done::log", 41, vec!["line"]),
            ("reviewed::on_done", 40, vec![]),
        ]
    );
}

#[test]
fn instances_across_packages() {
    // `deploy.staging`'s slot's proc is `deploy.staging::on_done`.
    let files = [
        (
            "daemon.afk",
            case_source(include_str!(
                "conformance/schemas/instances_across_packages/daemon.afk"
            )),
        ),
        (
            "deploy/targets.afk",
            include_str!("conformance/schemas/instances_across_packages/deploy/targets.afk"),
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
        ["deploy.staging::on_done", "ship", "local_target::on_done"]
    );
    assert_text(
        &instances(&files, &[], "deploy"),
        r#"deploy.staging :: deploy.Target { host = "staging.example.com" } slots { on_done -> deploy.staging::on_done }
"#,
    );
    assert_text(
        &instances(&files, &[], "main"),
        r#"local_target :: deploy.Target { host = "localhost" } slots { on_done -> local_target::on_done }
"#,
    );
}

#[test]
fn an_instance_setting_reads_a_constant_key_with_brackets() {
    let files = [(
        "daemon.afk",
        case_source(include_str!(
            "conformance/schemas/an_instance_setting_reads_a_constant_key_with_brackets.afk"
        )),
    )];
    let out = instances(&files, &[], "main");
    let fields = |identity: &str| {
        let line = out.lines().find(|line| line.starts_with(identity));
        line.unwrap_or_else(|| panic!("no instance {identity}:\n{out}"))
            .split_once(" :: ")
            .map(|(_, rest)| rest.to_owned())
    };
    assert_eq!(
        fields("bracketed").as_deref(),
        Some(r#"Target { dir = "/srv/ブログ 📝", url = "https://ui — 日本/x" } slots { }"#)
    );
}

#[test]
fn settings_values_take_every_settings_form() {
    // Each settings form folds to its value: the enum's word, the lone item as a list,
    // the instance by name and `env.get(…)` under the case's `HOME`.
    let files = [(
        "daemon.afk",
        case_source(include_str!(
            "conformance/schemas/settings_values_take_every_settings_form.afk"
        )),
    )];
    let home = [("HOME", "/home/ünï")];
    assert_text(
        &instances(&files, &home, "main"),
        r#"pager :: Hook { command = "./page.sh --to 'on call'" } slots { }
staging :: Target { backup = pager, home = "/home/ünï", host = "staging.example.com", labels = { }, notify = nil, regions = [ "us-east" ], repo = Repo{ branch: "日本/main", path: "/srv/リポ" }, stage = "Stable", stages = [ "Canary" ] } slots { }
"#,
    );
}

/// What [`a_default_typed_field_folds_as_a_typed_one`] declares beside its schemas: the
/// enums, a proc and an instance named for an enum's members, and the constants and the
/// instance of another schema the defaults read an enum member through.
const SHADOWED: &str = r#"Mode :: enum { Fast, Safe }
Stage :: enum { Canary, Stable }

safe :: proc() {
}

stable :: Base { }

shared :: Base { }

DEFAULT_MODE :: Mode.Fast
MODES :: { a: Mode.Fast }
MODE_LIST :: [ Mode.Fast ]

Defaults :: struct { mode: Mode }
PRESET :: Defaults{ mode: Mode.Fast }

one :: Target {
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

two :: Target {
  host    "two"
  retries 5
  tags    [ Canary, Stable ]
  labels  { }
}

three :: Target {
  host "three"
}
"#;

#[test]
fn a_default_typed_field_folds_as_a_typed_one() {
    // Each field written `name := default` takes a setting as the same field written
    // with its type: a bare word that names a proc or an instance as well as a member of
    // the field's enum is that member, through every read a default reaches the enum by,
    // a lone item is a list of it, and a field left out is its default.
    let untyped = r#"Base :: schema { mode := Mode.Fast }

Target :: schema {
  host:   str,
  retries := 3,
  pause   := 5s,
  label   := "café — カフェ",
  mode    := Mode.Fast,
  mode2   := DEFAULT_MODE,
  mode3   := shared.mode,
  mode4   := MODES["a"] ?? Mode.Fast,
  mode5   := MODE_LIST[0],
  mode6   := PRESET.mode,
  tags    := [ Stage.Canary ],
  labels  := { a: Stage.Canary },
  names   := [ "日本" ],
}
"#;
    let typed = r#"Base :: schema { mode: Mode = Mode.Fast }

Target :: schema {
  host:    str,
  retries: int = 3,
  pause:   duration = 5s,
  label:   str = "café — カフェ",
  mode:    Mode = Mode.Fast,
  mode2:   Mode = DEFAULT_MODE,
  mode3:   Mode = shared.mode,
  mode4:   Mode = MODES["a"] ?? Mode.Fast,
  mode5:   Mode = MODE_LIST[0],
  mode6:   Mode = PRESET.mode,
  tags:    list[Stage] = [ Stage.Canary ],
  labels:  map[str, Stage] = { a: Stage.Canary },
  names:   list[str] = [ "日本" ],
}
"#;
    let folded = |schemas: &str| {
        let src = format!("{schemas}\n{SHADOWED}");
        let files = [("daemon.afk", src.as_str())];
        let dir = config_dir(&files);
        assert_eq!(check_diagnostics(dir.path()), [], "{schemas}");
        ir_of(&files);
        instances(&files, &[], "main")
    };
    let out = folded(untyped);
    assert_eq!(out, folded(typed));
    assert_text(
        &out,
        r#"MODE_LIST = [ "Fast" ]
one :: Target { host = "one — 一", label = "café — カフェ", labels = { a: "Stable", b: "Canary" }, mode = "Safe", mode2 = "Safe", mode3 = "Safe", mode4 = "Safe", mode5 = "Safe", mode6 = "Safe", names = [ "日本語" ], pause = 5s, retries = 3, tags = [ "Stable" ] } slots { }
shared :: Base { mode = "Fast" } slots { }
stable :: Base { mode = "Fast" } slots { }
three :: Target { host = "three", label = "café — カフェ", labels = { a: "Canary" }, mode = "Fast", mode2 = "Fast", mode3 = "Fast", mode4 = "Fast", mode5 = "Fast", mode6 = "Fast", names = [ "日本" ], pause = 5s, retries = 3, tags = [ "Canary" ] } slots { }
two :: Target { host = "two", label = "café — カフェ", labels = { }, mode = "Fast", mode2 = "Fast", mode3 = "Fast", mode4 = "Fast", mode5 = "Fast", mode6 = "Fast", names = [ "日本" ], pause = 5s, retries = 5, tags = [ "Canary", "Stable" ] } slots { }
"#,
    );
}

#[test]
fn a_field_and_a_parameter_default_report_alike() {
    // A default that does not show its type is one error on a schema field and on a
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
        let field = reported(format!("Target :: schema {{ x := {default} }}\n"));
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
            "Stage :: enum {{ Canary }}\nTarget :: schema {{ x := {default} }}\n"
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
