//! The agent kinds a load knows come from its `Schemas` (reference §7.1): a host that declares
//! kinds of its own gets their packages, types, session procs, settings, spend fields,
//! lowering, rules and reply, and not afkd's compiled-in ones. These tests load configs
//! against two fixture kinds, `mock`, which has everything a kind may declare, and `stub`,
//! which has almost nothing.

use std::fs;
use std::sync::LazyLock;

use afkd_lang::agent::AgentDecl;
use afkd_lang::manifest::read_agent;
use afkd_lang::{
    load_config_from, ConfigError, ConfigOptions, LoadOutcome, PluginSchema, Schemas, Tree,
};

/// A kind with a session, a reply, rules, a bypass word, tools and a word its worker spells
/// otherwise.
const MOCK: &str = r#"
name = "ai:mock"
proto = 2
shape = "provider"

[agent]
types = ["Agent", "Session", "Error", "Effort"]
session = true
reply = true
spend = ["turns", "duration"]
rules = true
bypass = { setting = "mode", word = "Slow" }
tools = true

[agent.words]
Fast = "FAST"

[[agent.setting]]
name = "model"
type = "str"

[[agent.setting]]
name = "effort"
type = "enum"
values = ["Low", "High"]

[[agent.setting]]
name = "mode"
type = "enum"
values = ["Fast", "Slow"]

[[agent.setting]]
name = "allow"
type = "list[str]"

[[agent.setting]]
name = "deny"
type = "list[str]"
"#;

/// A kind with no session, no reply, no rules, no bypass and no tools.
const STUB: &str = r#"
name = "ai:stub"
proto = 2
shape = "provider"

[agent]
types = ["Agent", "Error"]
spend = ["duration"]

[[agent.setting]]
name = "model"
type = "str"

[[agent.setting]]
name = "region"
type = "str"

[[agent.setting]]
name = "allow"
type = "list[str]"
"#;

/// The fixture kinds, in the order the host declares them.
static FIXTURES: LazyLock<Vec<AgentDecl>> = LazyLock::new(|| {
    [MOCK, STUB]
        .into_iter()
        .map(|text| read_agent(text).expect("a fixture manifest reads"))
        .collect()
});

/// A host that declares the fixture kinds, installs no plugin, and resolves every skill.
struct FixtureSchemas;

impl Schemas for FixtureSchemas {
    fn plugin(&self, _: &str) -> Option<&PluginSchema> {
        None
    }

    fn has_skill(&self, _: &str) -> bool {
        true
    }

    fn agents(&self) -> &'static [AgentDecl] {
        &FIXTURES
    }
}

/// A host that declares no agent kind at all.
struct NoKinds;

impl Schemas for NoKinds {
    fn plugin(&self, _: &str) -> Option<&PluginSchema> {
        None
    }

    fn has_skill(&self, _: &str) -> bool {
        true
    }

    fn agents(&self) -> &'static [AgentDecl] {
        &[]
    }
}

/// `src` as a fresh directory's `daemon.afk`, loaded against [`FixtureSchemas`].
fn load(src: &str) -> LoadOutcome {
    load_in(&FixtureSchemas, src)
}

/// `src` as a fresh directory's `daemon.afk`, loaded against `schemas`.
fn load_in(schemas: &dyn Schemas, src: &str) -> LoadOutcome {
    let dir = tempfile::tempdir().expect("a temp dir");
    let entry = dir.path().join("daemon.afk");
    fs::write(&entry, src).expect("write the config");
    let env = |_: &str| None;
    load_config_from(
        Tree::Disk,
        &entry,
        &ConfigOptions {
            installed: &[],
            schemas,
            env: &env,
            hostname: &|| "build-01".to_owned(),
            zone: None,
            by_hand: false,
            tests: afkd_lang::Tests::Skip,
        },
    )
}

/// The load's errors, each in the §18.1 text form: headline, source line, carets, hints
/// and notes.
fn errors(src: &str) -> Vec<String> {
    errors_in(&FixtureSchemas, src)
}

/// [`errors`], loaded against `schemas`.
fn errors_in(schemas: &dyn Schemas, src: &str) -> Vec<String> {
    load_in(schemas, src)
        .errors
        .into_iter()
        .map(|finding| match finding.error {
            ConfigError::Lang { rendered, .. } => rendered,
            error => panic!("a language fault, not {error:?}"),
        })
        .collect()
}

/// A config of the fixture kinds' imports, then `decls`, then a manual service whose run
/// holds `steps`.
fn config(decls: &str, steps: &str) -> String {
    format!(
        "import \"afkd\"\nimport \"svc:manual\"\nimport \"ai:mock\"\nimport \"ai:stub\"\n\n\
         {decls}\n\
         go :: service(manual) {{\n  on_run proc(run: afkd.Run) {{\n{steps}  }}\n}}\n"
    )
}

/// The one error a load of `src` gives.
#[track_caller]
fn error(src: &str) -> String {
    let errors = errors(src);
    let [error] = <[_; 1]>::try_from(errors.clone())
        .unwrap_or_else(|_| panic!("exactly one error: {errors:#?}"));
    error
}

/// The lowered agent `name` of `src`, which loads clean.
#[track_caller]
fn lowered(src: &str, name: &str) -> afkd_lang::Agent {
    let outcome = load(src);
    let config = outcome
        .config
        .unwrap_or_else(|| panic!("the config loads: {:#?}", outcome.errors));
    let agent = config.agents.iter().find(|agent| agent.name == name);
    agent.unwrap_or_else(|| panic!("an agent {name}")).clone()
}

#[test]
fn a_declared_kind_loads_from_the_seam() {
    let src = config(
        "import \"std:bool\"; import \"std:int\"\na :: agent(mock) { model \"m\"; effort High }\nb :: agent(stub) { model \"m\" }\n",
        "    s := mock.session(a)\n    n := a.turns\n    $ echo #{int.to_str(n)} #{bool.to_str(s == s)}\n",
    );
    let outcome = load(&src);
    assert!(outcome.errors.is_empty(), "{:#?}", outcome.errors);
    let config = outcome.config.expect("a clean load lowers");
    let kinds: Vec<(&str, Option<&str>)> = config
        .agents
        .iter()
        .map(|agent| {
            let declared = agent.declared.map(|decl| decl.kind.as_str());
            (agent.worker_kind.as_str(), declared)
        })
        .collect();
    assert_eq!(kinds, [("mock", Some("mock")), ("stub", Some("stub"))]);
}

#[test]
fn a_kind_the_seam_does_not_declare_is_unknown() {
    assert_eq!(
        error("import \"ai:claude\"\n"),
        "daemon.afk:1:8: error: unknown agent package \"ai:claude\"\n\
         import \"ai:claude\"\n       \
         ^^^^^^^^^^^\n  \
         hint: import one of the packages the note lists\n  \
         note: the agent packages are ai:mock, ai:stub\n"
    );
}

#[test]
fn a_kind_without_a_session_has_no_session_proc() {
    let src = config(
        "b :: agent(stub) { model \"m\" }\n",
        "    _s := stub.session(b)\n",
    );
    assert_eq!(
        error(&src),
        "daemon.afk:10:16: error: std package stub has no value \"session\"\n    \
         _s := stub.session(b)\n               \
         ^^^^^^^\n  \
         hint: stub declares only agent kind stub and types, such as stub.Agent\n"
    );
}

#[test]
fn spend_fields_come_from_the_declaration() {
    let src = config(
        "b :: agent(stub) { model \"m\" }\n",
        "    n := b.turns\n    $ echo #{n}\n",
    );
    assert_eq!(
        error(&src),
        "daemon.afk:10:12: error: stub.Agent has no field \"turns\"\n    \
         n := b.turns\n           \
         ^^^^^\n  \
         hint: its only field is duration\n"
    );
}

#[test]
fn the_effort_enum_is_the_declarations() {
    let src = config("E :: mock.Effort.High\na :: agent(mock) { effort E }\n", "");
    assert_eq!(
        lowered(&src, "a").settings.opt_scalar("effort"),
        Some("High")
    );
    let src = config("a :: agent(mock) { effort Medium }\n", "");
    assert_eq!(
        error(&src),
        "daemon.afk:6:27: error: effort has no value \"Medium\"\n\
         a :: agent(mock) { effort Medium }\n                          \
         ^^^^^^\n  \
         hint: write one of its words, such as effort Low\n  \
         note: effort takes Low or High\n"
    );
}

#[test]
fn lowering_respells_by_the_declarations_words() {
    let fast = config("a :: agent(mock) { mode Fast }\n", "");
    assert_eq!(
        lowered(&fast, "a").settings.opt_scalar("mode"),
        Some("FAST")
    );
    let slow = config("a :: agent(mock) { mode Slow }\n", "");
    assert_eq!(
        lowered(&slow, "a").settings.opt_scalar("mode"),
        Some("Slow")
    );
    // A declared kind's settings go to its worker as a tree, not typed as a plugin's.
    let stub = lowered(
        &config("b :: agent(stub) { region \"eu — 欧州\" }\n", ""),
        "b",
    );
    assert_eq!(stub.settings.opt_scalar("region"), Some("eu — 欧州"));
    assert!(
        stub.plugin_settings.is_empty(),
        "{:?}",
        stub.plugin_settings
    );
}

#[test]
fn a_kind_without_rules_refuses_a_rule() {
    let src = config("b :: agent(stub) { allow \"Bash(make *)\" }\n", "");
    assert_eq!(
        error(&src),
        "daemon.afk:6:26: error: agent(stub) takes no rules in allow\n\
         b :: agent(stub) { allow \"Bash(make *)\" }\n                         \
         ^^^^^^^^^^^^^^\n  \
         hint: write the tool's name alone: \"Bash\"\n"
    );
    // A kind declared with rules takes one.
    let src = config("a :: agent(mock) { allow \"Bash(make *)\" }\n", "");
    assert_eq!(errors(&src), Vec::<String>::new());
}

#[test]
fn the_bypass_word_is_the_declarations() {
    let src = config("a :: agent(mock) { mode Slow; allow \"Bash(x)\" }\n", "");
    assert_eq!(
        error(&src),
        "daemon.afk:6:37: error: under Slow the rule \"Bash(x)\" refuses nothing\n\
         a :: agent(mock) { mode Slow; allow \"Bash(x)\" }\n                                    \
         ^^^^^^^^^\n  \
         hint: drop mode Slow, write \"Bash\" alone, or put what is refused in deny\n"
    );
    // Under any other word the rule refuses what it names.
    let src = config("a :: agent(mock) { mode Fast; allow \"Bash(x)\" }\n", "");
    assert_eq!(errors(&src), Vec::<String>::new());
}

#[test]
fn the_other_kinds_parameter_is_noted() {
    let src = config("a :: agent(mock) { region \"x\" }\n", "");
    assert_eq!(
        error(&src),
        "daemon.afk:6:20: error: unknown setting \"region\" for agent(mock)\n\
         a :: agent(mock) { region \"x\" }\n                   \
         ^^^^^^\n  \
         note: region is a setting of agent(stub)\n  \
         hint: its settings are timeout, skills, session, model, effort, mode, allow or deny\n"
    );
}

#[test]
fn a_kind_without_a_reply_refuses_a_calls_brackets() {
    let decls = |kind: &str| {
        format!(
            "Report :: struct {{ ok: bool }}\nb :: agent({kind}) {{ model \"m\" }}\n\
             f :: proc(a: {kind}.Agent) -> bool {{ a == a }}\n"
        )
    };
    let steps = |value: &str, kind: &str| {
        format!(
            "    jailed unconfined {{\n      t: result[{value}, {kind}.Error] = ask b[Report](\"go\")\n      _ = t\n    }}\n"
        )
    };
    // The call's value is text: the brackets are refused, and nothing on the `t` line is.
    let errors = errors(&config(&decls("stub"), &steps("str", "stub")));
    let tails: Vec<&str> = errors
        .iter()
        .map(|error| error.split_once('\n').map_or("", |(_, tail)| tail))
        .collect();
    assert_eq!(
        tails,
        [
            "      t: result[str, stub.Error] = ask b[Report](\"go\")\n                                         \
             ^^^^^^\n  \
             note: a stub agent replies with text\n  \
             hint: drop the brackets: ask b(…)\n",
        ],
        "{errors:#?}"
    );
    assert!(
        errors[0].contains(": error: only a mock agent declares its reply type\n"),
        "{errors:#?}"
    );
    // A kind declared with a reply replies with the call's `[T]`.
    let src = config(&decls("mock"), &steps("Report", "mock"));
    assert_eq!(self::errors(&src), Vec::<String>::new());
}

#[test]
fn the_tools_note_names_the_declared_kinds() {
    let src = config(
        "/// Says hello.\n///\n/// Parameters:\n///   name : Whom to greet.\n///\n/// Returns the greeting.\np :: proc(name: str) -> str { \"hi #{name}\" }\n\
         b :: agent(stub) { tools p }\n",
        "",
    );
    assert_eq!(
        error(&src),
        "daemon.afk:13:20: error: agent(stub) takes no tools\n\
         b :: agent(stub) { tools p }\n                   \
         ^^^^^\n  \
         note: only a mock agent calls procs as tools\n  \
         hint: drop tools, or declare the agent as agent(mock)\n"
    );
}

#[test]
fn the_reply_message_names_the_declared_kinds() {
    let src = config(
        "Report :: struct { ok: bool }\nb :: agent(stub) { model \"m\" }\n",
        "    jailed unconfined {\n      _ = ask b[Report](\"go\")\n    }\n",
    );
    let heads: Vec<String> = errors(&src)
        .iter()
        .map(|error| error.lines().next().unwrap_or("").to_owned())
        .collect();
    assert_eq!(
        heads,
        ["daemon.afk:12:17: error: only a mock agent declares its reply type"]
    );
    // An agent and a session type take no reply type, whatever kinds are declared.
    let src = config(
        "Report :: struct { ok: bool }\nb :: agent(stub) -> Report { model \"m\" }\n\
         f :: proc(a: stub.Agent[Report]) -> bool { a == a }\n",
        "",
    );
    let heads: Vec<String> = errors(&src)
        .iter()
        .map(|error| error.lines().next().unwrap_or("").to_owned())
        .collect();
    assert_eq!(
        heads,
        [
            "daemon.afk:7:18: error: an agent takes no reply type",
            "daemon.afk:8:14: error: stub.Agent takes no reply type",
        ]
    );
}

#[test]
fn the_parser_hint_names_the_declared_kinds() {
    assert_eq!(
        error("f :: proc(x: agent) { }\n"),
        "daemon.afk:1:14: error: unknown type \"agent\"\n\
         f :: proc(x: agent) { }\n             \
         ^^^^^\n  \
         hint: an agent's type names its kind: write `mock.Agent`, `stub.Agent` or a plugin's \
         `<leaf>.Agent`\n"
    );
}

#[test]
fn the_collection_hint_names_the_first_declared_package() {
    let error = error("import \"nope:x\"\n");
    assert!(
        error.contains(
            "and agent kinds from ai, as in import \"ai:mock\"; the runtime's own \
             package is import \"afkd\""
        ),
        "{error}"
    );
}

#[test]
fn the_unknown_type_hint_names_a_declared_kind() {
    let error = error("import \"ai:stub\"\n\nf :: proc(x: Qzxwv) { }\n");
    assert!(
        error.contains("a std package's types such as mock.Agent and fs.Error,"),
        "{error}"
    );
}

#[test]
fn an_empty_set_drops_the_kinds_clause() {
    let errors = errors_in(&NoKinds, "f :: proc(x: agent) { }\n");
    assert_eq!(
        errors,
        ["daemon.afk:1:14: error: unknown type \"agent\"\n\
             f :: proc(x: agent) { }\n             \
             ^^^^^\n  \
             hint: an agent's type names its kind: write a plugin's `<leaf>.Agent`\n"]
    );
    let errors = errors_in(&NoKinds, "import \"nope:x\"\n");
    assert!(
        errors[0].contains("and agent kinds from ai; the runtime's own package"),
        "{errors:#?}"
    );
    let errors = errors_in(&NoKinds, "f :: proc(x: Qzxwv) { }\n");
    assert!(
        errors[0].contains("a std package's types such as fs.Error,"),
        "{errors:#?}"
    );
}
