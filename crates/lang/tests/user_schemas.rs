//! User schemas (lang-v2 §5.11): `Name :: schema { field: type, … }` declares a settings
//! type whose fields may carry a default, be optional, or be a code slot typed
//! `proc(params) -> T`, filled in at the top level as `name :: Name { key value … }` under
//! every rule of a settings body. An instance is a value of its schema's type: its fields
//! are read with `.`, its slots are called, and it is fixed at load. Each load error is a
//! golden of the full §18.1 text a user reads.

mod support;

use afkd_lang::ir::Program;
use afkd_lang::{format, resolve, Value};
use support::{
    assert_text, build_ir, config_dir, env_of, load_dir, provider, tree, typecheck, with_env,
};

const EXAMPLE: &str = r##"import "core"

Target :: schema {
  host:    string,
  retries: int = 3,
  notify:  string?,
  on_done: proc(),
}

staging :: Target {
  host "staging.example.com"
  on_done() {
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
"##;

/// A schema with every kind of field, which the error goldens below fill in.
const SCHEMA: &str = r##"import "core"

Target :: schema {
  host:    string,
  retries: int = 3,
  notify:  string?,
  on_done: proc(),
  pick:    proc(xs: list[string]) -> string,
}
"##;

/// The diagnostics of a tree whose `daemon.afkd` is `src`, with `@test/kanban`
/// installed.
fn diagnostics(src: &str) -> String {
    let dir = config_dir(&[("daemon.afkd", src)]);
    let installed = [provider(dir.path(), "@test/kanban")];
    typecheck(dir.path(), &installed, &[])
}

/// The diagnostics of [`SCHEMA`] followed by `rest`.
fn with_schema(rest: &str) -> String {
    diagnostics(&format!("{SCHEMA}\n{rest}"))
}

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
                let braced = |items: Vec<String>| match items.is_empty() {
                    true => "{ }".to_string(),
                    false => format!("{{ {} }}", items.join(", ")),
                };
                out += &format!(
                    "{} :: {} {} slots {}\n",
                    instance.identity,
                    instance.schema,
                    braced(fields),
                    braced(slots)
                );
            }
            Some(value @ Value::List(_)) => out += &format!("{} = {value}\n", declared.identity),
            _ => {}
        }
    }
    out
}


#[test]
fn the_card_example_validates() {
    // A constant list holds instances by name, a proc passes them as their schema's
    // type, and a slot an instance leaves out is called all the same: it does nothing.
    let src = format!(
        "{EXAMPLE}\nTARGETS :: [ staging, production ]\n\nship_all :: proc() {{\n  deploy(staging)\n  deploy(production)\n  production.on_done()\n  for t in TARGETS {{\n    $ echo #{{t.host}} #{{t.retries}} #{{t.notify ?? \"–\"}}\n  }}\n}}\n"
    );
    assert_text(&diagnostics(&src), "");
    assert_text(
        &tree(&src),
        r##"import "core" Std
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
"##,
    );
    // `production.retries` is 5 and `staging.retries` 3, its default; `notify`, left
    // out of both, is nil; a written slot is the proc `<instance>::<slot>`.
    assert_text(
        &instances(&[("daemon.afkd", &src)], &[], "main"),
        r##"TARGETS = [ staging, production ]
production :: Target { host = "example.com", notify = nil, retries = 5 } slots { }
staging :: Target { host = "staging.example.com", notify = nil, retries = 3 } slots { on_done -> staging::on_done }
"##,
    );
    // `afkd fmt` aligns an instance's keys and keeps a blank line around its slot, and
    // a schema's fields print one per line, as a struct's do.
    let formatted = format(&src).expect("the example formats");
    assert_text(
        &formatted,
        r##"import "core"

Target :: schema {
  host: string,
  retries: int = 3,
  notify: string?,
  on_done: proc(),
}

staging :: Target {
  host "staging.example.com"

  on_done() {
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
"##,
    );
    assert_eq!(format(&formatted).as_ref(), Ok(&formatted));
    assert_eq!(tree(&formatted), tree(&src));
}

#[test]
fn instances_build_slot_procs() {
    // Each written slot is a proc of its own under `<instance>::<slot>`, with its
    // parameters as the instance writes them; a slot left out builds none.
    let src = format!(
        "{EXAMPLE}\nreviewed :: Target {{\n  host \"review ✓.example.com\"\n  on_done() {{\n    log :: proc(line: string) {{\n      $ echo #{{line}}\n    }}\n    log(\"done — 完了\")\n  }}\n}}\n"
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
            ("reviewed::on_done::log", 30, vec!["line"]),
            ("reviewed::on_done", 29, vec![]),
        ]
    );
}

#[test]
fn instances_across_packages() {
    // A schema and its instances are exported like any definition: `deploy.Target` is
    // a type and an instance header, `deploy.staging` a value and the receiver of a
    // slot call, and its slot's proc is `deploy.staging::on_done`.
    let deploy = r##"

Target :: schema {
  host:    string,
  on_done: proc(),
}

staging :: Target {
  host "staging.example.com"
  on_done() {
    $ ./notify.sh "stäging"
  }
}
"##;
    let main = r##"import "core"; import "core:manual"
import "deploy"

ship :: proc(t: deploy.Target) {
  $ ./deploy.sh #{t.host}
  t.on_done()
}

local_target :: deploy.Target {
  host "localhost"
  on_done() {
    $ ./notify.sh local
  }
}

site :: service(manual) {
  on_run(run: core.Run) {
    deploy.staging.on_done()
    ship(local_target)
    ship(deploy.staging)
  }
}
"##;
    let files = [("daemon.afkd", main), ("deploy/targets.afkd", deploy)];
    let dir = config_dir(&files);
    assert_text(&typecheck(dir.path(), &[], &[]), "");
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
        r##"deploy.staging :: deploy.Target { host = "staging.example.com" } slots { on_done -> deploy.staging::on_done }
"##,
    );
    assert_text(
        &instances(&files, &[], "main"),
        r##"local_target :: deploy.Target { host = "localhost" } slots { on_done -> local_target::on_done }
"##,
    );
}

#[test]
fn an_instance_setting_reads_a_constant_key_with_a_dot_or_brackets() {
    // An instance's setting is a settings line, so it keeps the dot (§4.3), in an
    // interpolation too, and reads the key the brackets do.
    let files = [(
        "daemon.afkd",
        r##"
SITES :: { blog: { dir: "/srv/ブログ 📝" }, "web-ui": { dir: "ui — 日本" } }

Target :: schema { dir: string, url: string }

dotted :: Target {
  dir SITES.blog.dir
  url "https://#{SITES["web-ui"].dir}/x"
}

bracketed :: Target {
  dir SITES["blog"]["dir"]
  url "https://#{SITES["web-ui"]["dir"]}/x"
}
"##,
    )];
    let dir = config_dir(&files);
    assert_text(&typecheck(dir.path(), &[], &[]), "");
    let out = instances(&files, &[], "main");
    let fields = |identity: &str| {
        let line = out.lines().find(|line| line.starts_with(identity));
        line.unwrap_or_else(|| panic!("no instance {identity}:\n{out}"))
            .split_once(" :: ")
            .map(|(_, rest)| rest.to_string())
    };
    assert_eq!(fields("dotted"), fields("bracketed"));
    assert_eq!(
        fields("dotted").as_deref(),
        Some(r##"Target { dir = "/srv/ブログ 📝", url = "https://ui — 日本/x" } slots { }"##)
    );
}

// --- Slots in the call graph -------------------------------------------------------------

#[test]
fn slot_cycles_are_recursion() {
    // A written slot is a node of the acyclic call graph (§8.2): called through its
    // instance, it is one edge; through a value of the schema's type, an edge to every
    // instance's slot of the name.
    let schema =
        "import \"core\"\n\nTarget :: schema {\n  host:    string,\n  on_done: proc(),\n}\n";
    assert_text(
        &diagnostics(&format!(
            "{schema}\nstaging :: Target {{\n  host \"staging.example.com\"\n  on_done() {{\n    staging.on_done()\n  }}\n}}\n"
        )),
        r##"daemon.afkd:11:5: error: recursive call: staging::on_done -> staging::on_done
    staging.on_done()
    ^^^^^^^^^^^^^^^^^
  hint: a proc cannot call itself, directly or through other procs
"##,
    );
    assert_text(
        &diagnostics(&format!(
            "{schema}\ndeploy :: proc(t: Target) {{\n  t.on_done()\n}}\n\nprod :: Target {{\n  host \"例え.example.com\"\n  on_done() {{\n    deploy(prod)\n  }}\n}}\n"
        )),
        r##"daemon.afkd:9:3: error: recursive call: deploy -> prod::on_done -> deploy
  t.on_done()
  ^^^^^^^^^^^
  hint: a proc cannot call itself, directly or through other procs
"##,
    );
    // Conservative: `production` writes no slot, but `deploy`'s call reaches every
    // instance's `on_done`, `staging`'s among them.
    assert_text(
        &diagnostics(&format!(
            "{schema}\ndeploy :: proc(t: Target) {{\n  t.on_done()\n}}\n\nstaging :: Target {{\n  host \"staging.example.com\"\n  on_done() {{\n    deploy(production)\n  }}\n}}\n\nproduction :: Target {{\n  host \"example.com\"\n}}\n"
        )),
        r##"daemon.afkd:9:3: error: recursive call: deploy -> staging::on_done -> deploy
  t.on_done()
  ^^^^^^^^^^^
  hint: a proc cannot call itself, directly or through other procs
"##,
    );
    // No false edge: a slot left out, a slot that calls another instance's, and a
    // value passed down a proc that calls none back.
    assert_text(
        &diagnostics(&format!(
            "{schema}\ndeploy :: proc(t: Target) {{\n  t.on_done()\n}}\n\nstaging :: Target {{\n  host \"staging.example.com\"\n  on_done() {{\n    production.on_done()\n  }}\n}}\n\nproduction :: Target {{\n  host \"example.com\"\n}}\n\nrun_all :: proc() {{\n  deploy(staging)\n  staging.on_done()\n}}\n"
        )),
        "",
    );
}

#[test]
fn slot_cycles_cross_packages() {
    // Across packages: a static call names the slot by its qualified proc identity, and
    // a call through a value of another package's schema reaches this package's
    // instances too.
    let deploy = r##"

Target :: schema {
  host:    string,
  on_done: proc(),
}

ship :: proc(t: Target) {
  t.on_done()
}

retry :: proc() {
  staging.on_done()
}

staging :: Target {
  host "staging.example.com"
  on_done() {
    retry()
  }
}
"##;
    let main = r##"import "core"
import "deploy"

local_target :: deploy.Target {
  host "localhost"
  on_done() {
    deploy.ship(local_target)
  }
}
"##;
    let dir = config_dir(&[("daemon.afkd", main), ("deploy/targets.afkd", deploy)]);
    assert_text(
        &typecheck(dir.path(), &[], &[]),
        r##"daemon.afkd:7:5: error: recursive call: local_target::on_done -> deploy.ship -> local_target::on_done
    deploy.ship(local_target)
    ^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: a proc cannot call itself, directly or through other procs
deploy/targets.afkd:13:3: error: recursive call: deploy.retry -> deploy.staging::on_done -> deploy.retry
  staging.on_done()
  ^^^^^^^^^^^^^^^^^
  hint: a proc cannot call itself, directly or through other procs
"##,
    );
}

#[test]
fn slot_agents_reach_per_claim() {
    // An agent a schema slot sends to is used by every service that reaches the slot,
    // through its instance or through a value of its schema's type (§9.4).
    let agents = r##"import "core"; import "core:daily"; import "vendor:claude"
import "@test/kanban"

groomer :: agent(claude) {
  session per_claim
}

Target :: schema {
  host:    string,
  on_done: proc(),
}

staging :: Target {
  host "staging.example.com"
  on_done() {
    _ = groomer <- "groom the deploy of #{staging.host} — 日本"
  }
}

deploy :: proc(t: Target) {
  t.on_done()
}
"##;
    let board =
        r#"board "https://kanban.example/b/1"; api_key "k"; token "t"; pick_from "Up for Grabs""#;
    assert_text(
        &diagnostics(&format!(
            "{agents}\nnightly :: service(daily) {{\n  at [ \"09:00\" ]\n  on_run(run: core.Run) {{\n    deploy(staging)\n  }}\n}}\n"
        )),
        r##"daemon.afkd:5:11: error: session per_claim needs a trigger that claims work
  session per_claim
          ^^^^^^^^^
  note: agent "groomer" is used by service "nightly" (daemon.afkd:24), and service(daily) claims nothing
  hint: drop session per_claim, or use the agent only under a claiming trigger
"##,
    );
    assert_text(
        &diagnostics(&format!(
            "{agents}\nnightly :: service(daily) {{\n  at [ \"09:00\" ]\n  on_run(run: core.Run) {{\n    staging.on_done()\n  }}\n}}\n"
        )),
        r##"daemon.afkd:5:11: error: session per_claim needs a trigger that claims work
  session per_claim
          ^^^^^^^^^
  note: agent "groomer" is used by service "nightly" (daemon.afkd:24), and service(daily) claims nothing
  hint: drop session per_claim, or use the agent only under a claiming trigger
"##,
    );
    // Under a claiming trigger only, it is clean.
    assert_text(
        &diagnostics(&format!(
            "{agents}\ncards :: service(kanban) {{\n  {board}\n  on_run(run: core.Run, card: kanban.Card) {{\n    deploy(staging)\n    staging.on_done()\n  }}\n}}\n"
        )),
        "",
    );
}

// --- Filling one in: the settings rules --------------------------------------------------

#[test]
fn a_required_field_left_out_is_an_error() {
    // A field with no default that is not a `T?`, and a slot that returns a value, must
    // be written; the hint writes one.
    assert_text(
        &with_schema("staging :: Target {\n  retries 5\n  notify  \"ops — 運用\"\n}\n"),
        r##"daemon.afkd:11:1: error: missing required setting "host" for instance of Target
staging :: Target {
^^^^^^^
  hint: add host "…"
daemon.afkd:11:1: error: missing required setting "pick" for instance of Target
staging :: Target {
^^^^^^^
  hint: add pick(xs: list[string]) { … }
"##,
    );
}

#[test]
fn an_unknown_key_is_an_error_with_a_did_you_mean() {
    assert_text(
        &with_schema(
            "staging :: Target {\n  host    \"staging.example.com\"\n  retires 5\n  pick(xs: list[string]) {\n    return xs[0]\n  }\n}\n",
        ),
        r##"daemon.afkd:13:3: error: unknown setting "retires" for instance of Target
  retires 5
  ^^^^^^^
  hint: did you mean "retries"?
"##,
    );
}

#[test]
fn a_key_written_twice_is_an_error() {
    assert_text(
        &with_schema(
            "staging :: Target {\n  host \"staging.example.com\"\n  host \"例え.example.com\"\n  pick(xs: list[string]) {\n    return xs[0]\n  }\n}\n",
        ),
        r##"daemon.afkd:13:3: error: setting "host" is set twice
  host "例え.example.com"
  ^^^^
  note: the first is here (daemon.afkd:12)
  hint: remove one of them
"##,
    );
}

#[test]
fn a_slot_with_the_wrong_signature_is_an_error() {
    // A slot writes the schema's whole signature (§12.6): every parameter, in order,
    // each of its type; the names are free, and the return type is the schema's.
    assert_text(
        &with_schema(
            "staging :: Target {\n  host \"staging.example.com\"\n  on_done(code: int) {\n    $ echo #{code}\n  }\n  pick(xs: map[string]) {\n    return \"x\"\n  }\n}\n\nproduction :: Target {\n  host \"example.com\"\n  pick() {\n    return \"y\"\n  }\n}\n",
        ),
        r##"daemon.afkd:13:11: error: too many parameters: on_done takes none
  on_done(code: int) {
          ^^^^^^^^^
  hint: write on_done()
daemon.afkd:16:12: error: parameter "xs" of pick is list[string], not map[string]
  pick(xs: map[string]) {
           ^^^^^^^^^^^
  hint: write pick(xs: list[string])
daemon.afkd:23:7: error: pick is missing parameter "xs"
  pick() {
      ^^
  hint: write pick(xs: list[string])
"##,
    );
}

#[test]
fn a_slot_and_a_value_are_not_each_other() {
    assert_text(
        &with_schema(
            "staging :: Target {\n  host() {\n    $ echo staging\n  }\n  on_done \"./notify.sh\"\n  pick {\n    return \"x\"\n  }\n}\n",
        ),
        r##"daemon.afkd:12:7: error: "host" is not a code slot: only a slot takes parameters
  host() {
      ^^
  hint: drop the parameters: host …
daemon.afkd:15:11: error: on_done is a code slot
  on_done "./notify.sh"
          ^^^^^^^^^^^^^
  hint: write on_done() { statements }
daemon.afkd:16:3: error: slot "pick" needs parentheses
  pick {
  ^^^^
  hint: write pick(xs: list[string]) { … }
"##,
    );
}

#[test]
fn a_returning_slot_must_return_on_every_path() {
    assert_text(
        &with_schema(
            "staging :: Target {\n  host \"staging.example.com\"\n  pick(xs: list[string]) {\n    if len(xs) > 0 {\n      return xs[0]\n    }\n  }\n  on_done() {\n    return \"done\"\n  }\n}\n\nproduction :: Target {\n  host \"example.com\"\n  pick(xs: list[string]) {\n    return 1\n  }\n}\n",
        ),
        r##"daemon.afkd:17:3: error: slot "pick" of "staging" can reach its end without returning string
  }
  ^
  hint: end every path with return or fail(…)
daemon.afkd:19:12: error: slot "on_done" declares no return type, so return takes no value
    return "done"
           ^^^^^^
  hint: declare it in the schema's slot type, as in name: proc() -> T
daemon.afkd:26:12: error: expected string, found int
    return 1
           ^
  note: pick returns string (daemon.afkd:25)
  hint: write "1"
"##,
    );
}

#[test]
fn an_instance_or_schema_inside_a_proc_is_an_error() {
    assert_text(
        &with_schema(
            "ship :: proc() {\n  staging :: Target {\n    host \"staging.example.com\"\n  }\n  Local :: schema { host: string }\n  $ echo shipped\n}\n",
        ),
        r##"daemon.afkd:12:3: error: an instance is declared at the top level, not inside a proc or slot
  staging :: Target {
  ^^^^^^^
  hint: move "staging" to the top level of the file
daemon.afkd:15:3: error: a schema is declared at the top level, not inside a proc or slot
  Local :: schema { host: string }
  ^^^^^
  hint: move "Local" to the top level of the file
"##,
    );
}

#[test]
fn a_struct_literal_instance_is_an_error() {
    // An instance is a top-level settings body; the hint writes the literal as one.
    assert_text(
        &with_schema(
            "STAGING :: Target{ host: \"staging.example.com\", retries: 5 }\nEMPTY :: Target{}\n",
        ),
        r##"daemon.afkd:11:12: error: a schema's instance is a settings body, not a literal
STAGING :: Target{ host: "staging.example.com", retries: 5 }
           ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: declare it at the top level: name :: Target { host "staging.example.com"; retries 5 }
daemon.afkd:12:10: error: a schema's instance is a settings body, not a literal
EMPTY :: Target{}
         ^^^^^^^^
  hint: declare it at the top level: name :: Target { … }
"##,
    );
}

#[test]
fn assigning_an_instance_field_is_an_error() {
    // Instances are fixed at load, like constants: through the instance's name or any
    // value of its schema's type.
    assert_text(
        &with_schema(
            "staging :: Target {\n  host \"staging.example.com\"\n  pick(xs: list[string]) {\n    return xs[0]\n  }\n}\n\nretarget :: proc(t: Target) {\n  staging.host = \"例え.example.com\"\n  t.retries += 1\n  local := t\n  local.host = \"x\"\n}\n",
        ),
        r##"daemon.afkd:19:3: error: cannot assign to instance "staging"
  staging.host = "例え.example.com"
  ^^^^^^^^^^^^
  hint: an instance is fixed at load; copy the field into a local with :=
daemon.afkd:20:3: error: cannot assign to a field of t, an instance of Target
  t.retries += 1
  ^^^^^^^^^
  hint: an instance is fixed at load; copy the field into a local with :=
daemon.afkd:22:3: error: cannot assign to a field of local, an instance of Target
  local.host = "x"
  ^^^^^^^^^^
  hint: an instance is fixed at load; copy the field into a local with :=
"##,
    );
}

// --- Using one --------------------------------------------------------------------------

#[test]
fn instances_neither_compare_nor_interpolate_and_slots_are_called() {
    assert_text(
        &with_schema(
            "staging :: Target {\n  host \"staging.example.com\"\n  pick(xs: list[string]) {\n    return xs[0]\n  }\n}\n\nship :: proc(t: Target) {\n  if t == staging {\n    $ echo #{t}\n  }\n  if contains([ staging ], t) {\n    $ echo listed\n  }\n  hook := t.on_done\n  $ echo #{t.hots}\n  t.host()\n  first := t.pick([ \"a\", \"b\" ], 2)\n  staging()\n  Target()\n}\n",
        ),
        r##"daemon.afkd:19:6: error: Target values cannot be compared
  if t == staging {
     ^^^^^^^^^^^^
  hint: compare their fields one by one
daemon.afkd:20:14: error: cannot interpolate a Target
    $ echo #{t}
             ^
  hint: #{…} takes a string, int, duration or bool
daemon.afkd:22:6: error: Target values cannot be compared
  if contains([ staging ], t) {
     ^^^^^^^^^^^^^^^^^^^^^^^^
  hint: compare their fields one by one
daemon.afkd:25:13: error: "on_done" is a slot of Target, called rather than read
  hook := t.on_done
            ^^^^^^^
  hint: call it: t.on_done(…)
daemon.afkd:26:14: error: Target has no field "hots"
  $ echo #{t.hots}
             ^^^^
  hint: did you mean "host"?
daemon.afkd:27:3: error: "t.host", a string, is not callable
  t.host()
  ^^^^^^
  note: only procs, prelude functions, std functions and plugin actions are called
  hint: remove the ( ) to read it: t.host
daemon.afkd:28:33: error: t.pick takes 1 positional argument
  first := t.pick([ "a", "b" ], 2)
                                ^
  hint: remove the extra argument
daemon.afkd:29:3: error: instance "staging" is not callable
  staging()
  ^^^^^^^
  note: only procs, prelude functions, std functions and plugin actions are called
  hint: call one of its slots: staging.<slot>(…)
daemon.afkd:30:3: error: schema "Target" is not callable
  Target()
  ^^^^^^
  note: only procs, prelude functions, std functions and plugin actions are called
  hint: fill it in at the top level: name :: Target { … }
"##,
    );
}

#[test]
fn settings_values_take_every_settings_form() {
    // A value is written as in any settings body: a bare word of an enum field, a lone
    // item of a list field, an instance by name for a field of a schema's type, `nil`
    // for a `T?`, a struct literal, a constant and `env.get(…)`.
    let src = r##"import "core"; import "core:env"

Stage :: enum { canary, stable }

Repo :: struct { path: string, branch: string }

Hook :: schema {
  command: string,
}

Target :: schema {
  host:    string,
  stage:   Stage = .canary,
  regions: list[string] = [ "eu" ],
  stages:  list[Stage],
  backup:  Hook?,
  notify:  string?,
  repo:    Repo,
  labels:  map[string] = { team: "ops" },
  home:    string = env.get("HOME") ?? "/home/afkd",
}

MAIN_BRANCH :: "日本/main"

pager :: Hook {
  command "./page.sh --to 'on call'"
}

staging :: Target {
  host    "staging.example.com"
  stage   stable
  regions "us-east"
  stages  canary
  backup  pager
  notify  nil
  repo    Repo{ path: "/srv/リポ", branch: MAIN_BRANCH }
  labels  { }
}
"##;
    let files = [("daemon.afkd", src)];
    let dir = config_dir(&files);
    let home = [("HOME", "/home/ünï")];
    assert_text(&typecheck(dir.path(), &[], &home), "");
    assert_text(
        &instances(&files, &home, "main"),
        r##"pager :: Hook { command = "./page.sh --to 'on call'" } slots { }
staging :: Target { backup = pager, home = "/home/ünï", host = "staging.example.com", labels = { }, notify = nil, regions = [ "us-east" ], repo = Repo{ branch: "日本/main", path: "/srv/リポ" }, stage = "stable", stages = [ "canary" ] } slots { }
"##,
    );
}

// --- Declaring one ----------------------------------------------------------------------

#[test]
fn slot_fields_keep_their_rules() {
    // A proc type goes wherever a type goes (§5.1); only a field whose whole type it is
    // is a slot, with a slot's rules.
    assert_text(
        &diagnostics(
            "\nship :: proc(on_done: proc()) {\n}\n\nHooks :: struct { done: proc() }\n\nTarget :: schema {\n  on_done: proc(note: string) = \"./notify.sh\",\n  on_fail: proc()?,\n  retries := 3,\n  pick:    proc(xs) -> string,\n  hooks:   list[proc()],\n}\n\nEmpty :: schema { }\n",
        ),
        r##"daemon.afkd:8:33: error: a slot field has no default
  on_done: proc(note: string) = "./notify.sh",
                                ^^^^^^^^^^^^^
  hint: leave it out of an instance to do nothing, or write it there: `on_done(note: string) { … }`
daemon.afkd:9:18: error: a slot field is never optional
  on_fail: proc()?,
                 ^
  hint: a slot that returns nothing may be left out of an instance already
daemon.afkd:10:11: error: schema field `retries` needs a type
  retries := 3,
          ^^^^
  hint: write `retries: T = default`
daemon.afkd:11:17: error: parameter `xs` of a slot type needs a type
  pick:    proc(xs) -> string,
                ^^
  hint: write `xs: T`
daemon.afkd:15:10: error: a schema declares at least one field
Empty :: schema { }
         ^^^^^^^^^^
  hint: write its fields: `Name :: schema { field: type, … }`
"##,
    );
}

#[test]
fn an_instance_header_names_a_schema() {
    assert_text(
        &with_schema(
            "Repo :: struct { path: string }\n\nStage :: enum { canary, stable }\n\nmain_repo :: Repo {\n  path \"/srv/リポ\"\n}\n\nfirst :: Stage {\n}\n\nstaging :: Targte {\n  host \"staging.example.com\"\n}\n\nrun_data :: core.Run {\n}\n",
        ),
        r##"daemon.afkd:15:14: error: "Repo" is a struct, not a schema
main_repo :: Repo {
             ^^^^
  hint: a struct's value is a literal: NAME :: Repo{ … }
daemon.afkd:19:10: error: "Stage" is an enum, not a schema
first :: Stage {
         ^^^^^
  hint: an enum's value is a member: NAME :: Stage.canary
daemon.afkd:22:12: error: unknown type "Targte"
staging :: Targte {
           ^^^^^^
  hint: did you mean "Target"?
daemon.afkd:26:13: error: "core.Run" is not a schema
run_data :: core.Run {
            ^^^^^^^^
  hint: an instance fills in a schema, declared with Name :: schema { field: type, … }
"##,
    );
}

#[test]
fn a_default_is_a_load_time_value_of_its_field_type() {
    assert_text(
        &diagnostics(
            "import \"core:time\"\n\nTarget :: schema {\n  retries: int = \"three\",\n  host:    string = run.scratch_dir,\n  stamp:   string = time.now(),\n  notify:  string? = nil,\n}\n",
        ),
        r#"daemon.afkd:5:21: error: unknown name "run"
  host:    string = run.scratch_dir,
                    ^^^
  hint: settings and constants are read at load, before any run; commands see the run's scratch dir as $AFKD_SCRATCH_DIR
daemon.afkd:6:21: error: a constant must be known at load: a call is not
  stamp:   string = time.now(),
                    ^^^^^^^^^^
  hint: a constant holds literals, other constants, env.get(…), operators, interpolation, lists, maps and struct literals
daemon.afkd:4:18: error: expected int, found string
  retries: int = "three",
                 ^^^^^^^
  note: field retries is declared here (daemon.afkd:4)
"#,
    );
}

#[test]
fn schemas_and_instances_are_named_in_their_case() {
    assert_text(
        &with_schema(
            "deploy_target :: schema { host: string }\n\nStaging :: Target {\n  host \"staging.example.com\"\n  pick(xs: list[string]) {\n    return xs[0]\n  }\n}\n",
        ),
        r##"daemon.afkd:11:1: error: schema "deploy_target" is not Ada_Case
deploy_target :: schema { host: string }
^^^^^^^^^^^^^
  hint: rename it to "Deploy_Target"
daemon.afkd:13:1: error: instance "Staging" is not lower_snake
Staging :: Target {
^^^^^^^
  hint: rename it to "staging"
"##,
    );
}

#[test]
fn self_is_not_a_schema_slot_name() {
    // A schema's slot is called from code, as a proc is: it has no running service.
    assert_text(
        &with_schema(
            "staging :: Target {\n  host \"staging.example.com\"\n  on_done() {\n    $ echo #{self.name}\n  }\n  pick(xs: list[string]) {\n    return xs[0]\n  }\n}\n",
        ),
        r##"daemon.afkd:14:14: error: self is valid only in a service's own slots
    $ echo #{self.name}
             ^^^^
  hint: a proc takes the service as a parameter, such as s: core.Service, and the slot passes self
"##,
    );
}
