//! A struct constant written as a settings body (reference §5.3): `DEV_TEAM :: Team { key
//! "DEV" … }` is the constant the literal of the same fields makes. What loads clean and what
//! each mistake reports are the cases in `conformance/run/` and `conformance/schemas/`; these
//! tests pin what a load makes of one: its value, beside the literal's, the fields it leaves
//! out, and the procs its in-place proc fields are.

use afkd_lang::ir::Program;
use afkd_lang::{resolve, Value};

use crate::support::{build_ir, config_dir, env_of, load_dir, with_env};

/// A config of one team written both ways, and a box of ints through an alias.
const TEAMS: &str = r#"import "afkd"

Team :: struct {
  key:     str,
  labels:  list[str],
  tier:    int = 2,
  note:    str?,
  on_done: proc(),
}

DEV_TEAM :: Team {
  key    "DEV"
  labels "基盤"
  on_done proc() {
    $ echo done 日本
  }
}

LITERAL :: Team{
  key:     "DEV",
  labels:  ["基盤"],
  on_done: DEV_TEAM.on_done,
}

Box[T] :: struct { value: T }

IntBox :: Box[int]

BOXED :: IntBox { value 7 }

BOX_LITERAL :: Box{ value: 7 }
"#;

/// The value of constant `name` of package `pkg` of a tree of `files`.
#[track_caller]
fn value_of(files: &[(&str, &str)], pkg: &str, name: &str) -> Value {
    let dir = config_dir(files);
    let program = load_dir(dir.path(), &[]);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&[], &env));
    resolved.packages[pkg].names[name]
        .value
        .clone()
        .unwrap_or_else(|| panic!("{name} has no value"))
}

/// The IR of a tree of `files`, which must build clean.
#[track_caller]
fn ir_of(files: &[(&str, &str)]) -> Program {
    let dir = config_dir(files);
    build_ir(dir.path(), &[], &[])
        .unwrap_or_else(|errors| panic!("expected a clean build:\n{errors}"))
}

/// The identity of each proc of `ir`, in order.
fn procs(ir: &Program) -> Vec<&str> {
    ir.procs
        .iter()
        .map(|proc| proc.origin.identity.as_str())
        .collect()
}

#[test]
fn a_body_and_its_literal_make_equal_structs() {
    let files = [("daemon.afk", TEAMS)];
    let body = value_of(&files, "main", "DEV_TEAM");
    let literal = value_of(&files, "main", "LITERAL");
    assert_eq!(body, literal);
    // Through an alias that gives the box its type, the body is the box the literal builds.
    let boxed = value_of(&files, "main", "BOXED");
    assert_eq!(boxed, value_of(&files, "main", "BOX_LITERAL"));
    assert!(matches!(&boxed, Value::Struct { name, .. } if name == "Box"));
}

#[test]
fn a_field_left_out_holds_its_default_or_nil() {
    let files = [("daemon.afk", TEAMS)];
    let Value::Struct { name, fields } = value_of(&files, "main", "DEV_TEAM") else {
        panic!("a struct constant holds a struct");
    };
    assert_eq!(name, "Team");
    assert_eq!(fields.get("tier"), Some(&Value::Int(2)));
    assert_eq!(fields.get("note"), Some(&Value::Nil));
    // A lone label is a list of one.
    assert_eq!(
        fields.get("labels"),
        Some(&Value::List(vec![Value::Str("基盤".to_owned())]))
    );
}

#[test]
fn a_proc_written_in_place_is_the_constants_proc() {
    let ir = ir_of(&[("daemon.afk", TEAMS)]);
    assert_eq!(procs(&ir), ["DEV_TEAM::on_done"]);
}

#[test]
fn a_body_of_another_package_loads_and_is_read_by_its_package() {
    let teams = r#"Team :: struct {
  key:     str,
  on_done: proc(),
}

DEV_TEAM :: Team {
  key "DEV"
  on_done proc() {
    $ echo notify DEV
  }
}
"#;
    let daemon = r#"import "afkd"; import "svc:manual"
import "team"

site :: service(manual) {
  on_run proc(_run: afkd.Run) {
    team.DEV_TEAM.on_done()
    $ echo #{team.DEV_TEAM.key}
  }
}

OPS_TEAM :: team.Team {
  key "OPS"
  on_done proc() {
    $ echo notify OPS
  }
}
"#;
    let files = [("daemon.afk", daemon), ("team/teams.afk", teams)];
    let ir = ir_of(&files);
    assert_eq!(procs(&ir), ["OPS_TEAM::on_done", "team.DEV_TEAM::on_done"]);
    let Value::Struct { name, fields } = value_of(&files, "team", "DEV_TEAM") else {
        panic!("a struct constant holds a struct");
    };
    assert_eq!(name, "team.Team");
    assert_eq!(fields.get("key"), Some(&Value::Str("DEV".to_owned())));
}
