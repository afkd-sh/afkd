//! User schemas (lang-v2 §5.11): `Name :: schema { field: type, … }` declares a settings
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
use support::{assert_text, build_ir, case_source, config_dir, env_of, load_dir, tree, with_env};

mod support;

/// The lang-v2 §5.11 example with a proc that ships every instance: the case that checks it
/// clean.
const EXAMPLE: &str = include_str!("conformance/schemas/the_card_example_validates.afkd");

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
        r#"import "core" Std
Target :: schema { host: string, retries: int = 3, notify: string?, on_done: proc() }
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
        &instances(&[("daemon.afkd", src)], &[], "main"),
        r#"TARGETS = [ staging, production ]
production :: Target { host = "example.com", notify = nil, retries = 5 } slots { }
staging :: Target { host = "staging.example.com", notify = nil, retries = 3 } slots { on_done -> staging::on_done }
"#,
    );
    // `afkd fmt` aligns an instance's keys and keeps a blank line around its slot, and
    // a schema's fields print one per line, as a struct's do.
    let formatted = format(src).expect("the example formats");
    assert_text(
        &formatted,
        r#"import "core"

Target :: schema {
  host: string,
  retries: int = 3,
  notify: string?,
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
    assert_eq!(format(&formatted).as_ref(), Ok(&formatted));
    assert_eq!(tree(&formatted), tree(src));
}

#[test]
fn instances_build_slot_procs() {
    // Each written slot is a proc of its own under `<instance>::<slot>`, with its
    // parameters as the instance writes them; a slot left out builds none.
    let src = format!(
        "{}\nreviewed :: Target {{\n  host \"review ✓.example.com\"\n  on_done proc() {{\n    log :: proc(line: string) {{\n      $ echo #{{line}}\n    }}\n    log(\"done — 完了\")\n  }}\n}}\n",
        case_source(EXAMPLE)
    );
    let ir = ir_of(&[("daemon.afkd", &src)]);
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
            "daemon.afkd",
            case_source(include_str!(
                "conformance/schemas/instances_across_packages/daemon.afkd"
            )),
        ),
        (
            "deploy/targets.afkd",
            include_str!("conformance/schemas/instances_across_packages/deploy/targets.afkd"),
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
fn an_instance_setting_reads_a_constant_key_with_a_dot_or_brackets() {
    // The dot and the brackets read the same key, in an interpolation too.
    let files = [(
        "daemon.afkd",
        case_source(include_str!(
            "conformance/schemas/an_instance_setting_reads_a_constant_key_with_a_dot_or_brackets.afkd"
        )),
    )];
    let out = instances(&files, &[], "main");
    let fields = |identity: &str| {
        let line = out.lines().find(|line| line.starts_with(identity));
        line.unwrap_or_else(|| panic!("no instance {identity}:\n{out}"))
            .split_once(" :: ")
            .map(|(_, rest)| rest.to_owned())
    };
    assert_eq!(fields("dotted"), fields("bracketed"));
    assert_eq!(
        fields("dotted").as_deref(),
        Some(r#"Target { dir = "/srv/ブログ 📝", url = "https://ui — 日本/x" } slots { }"#)
    );
}

#[test]
fn settings_values_take_every_settings_form() {
    // Each settings form folds to its value: the enum's word, the lone item as a list,
    // the instance by name and `env.get(…)` under the case's `HOME`.
    let files = [(
        "daemon.afkd",
        case_source(include_str!(
            "conformance/schemas/settings_values_take_every_settings_form.afkd"
        )),
    )];
    let home = [("HOME", "/home/ünï")];
    assert_text(
        &instances(&files, &home, "main"),
        r#"pager :: Hook { command = "./page.sh --to 'on call'" } slots { }
staging :: Target { backup = pager, home = "/home/ünï", host = "staging.example.com", labels = { }, notify = nil, regions = [ "us-east" ], repo = Repo{ branch: "日本/main", path: "/srv/リポ" }, stage = "stable", stages = [ "canary" ] } slots { }
"#,
    );
}
