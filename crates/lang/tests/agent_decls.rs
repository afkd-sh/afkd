//! The agent kinds a load knows come from its `Schemas` (lang-v2 §9.2): a host that declares
//! kinds of its own gets their packages, types, session procs, settings, spend fields,
//! lowering, rules and reply, and not afkd's compiled-in ones. These tests load configs
//! against two fixture kinds, `mock`, which has everything a kind may declare, and `stub`,
//! which has almost nothing.

use std::fs;

use afkd_lang::agent::{AgentDecl, AgentSetting, Bypass, SettingType};
use afkd_lang::{load_v2, ConfigError, LoadOutcome, PluginSchema, Schemas, V2Options};

/// A kind with a session, a reply, rules, a bypass word, tools and a word its worker spells
/// otherwise.
const MOCK: AgentDecl = AgentDecl {
    path: "agent:mock",
    kind: "mock",
    types: &["Agent", "Session", "Error", "Effort"],
    settings: &[
        AgentSetting {
            name: "model",
            ty: SettingType::Str,
        },
        AgentSetting {
            name: "effort",
            ty: SettingType::Words(&["low", "high"]),
        },
        AgentSetting {
            name: "mode",
            ty: SettingType::Words(&["fast", "slow"]),
        },
        AgentSetting {
            name: "allow",
            ty: SettingType::StrList,
        },
        AgentSetting {
            name: "deny",
            ty: SettingType::StrList,
        },
    ],
    session: true,
    reply: true,
    spend: &["turns", "duration"],
    words: &[("fast", "Fast")],
    rules: true,
    bypass: Some(Bypass {
        setting: "mode",
        word: "slow",
    }),
    tools: true,
};

/// A kind with no session, no reply, no rules, no bypass and no tools.
const STUB: AgentDecl = AgentDecl {
    path: "agent:stub",
    kind: "stub",
    types: &["Agent", "Error"],
    settings: &[
        AgentSetting {
            name: "model",
            ty: SettingType::Str,
        },
        AgentSetting {
            name: "region",
            ty: SettingType::Str,
        },
        AgentSetting {
            name: "allow",
            ty: SettingType::StrList,
        },
    ],
    session: false,
    reply: false,
    spend: &["duration"],
    words: &[],
    rules: false,
    bypass: None,
    tools: false,
};

/// The fixture kinds, in the order the host declares them.
static FIXTURES: [AgentDecl; 2] = [MOCK, STUB];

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

/// `src` as a fresh directory's `daemon.afkd`, loaded against [`FixtureSchemas`].
fn load(src: &str) -> LoadOutcome {
    load_in(&FixtureSchemas, src)
}

/// `src` as a fresh directory's `daemon.afkd`, loaded against `schemas`.
fn load_in(schemas: &dyn Schemas, src: &str) -> LoadOutcome {
    let dir = tempfile::tempdir().expect("a temp dir");
    let entry = dir.path().join("daemon.afkd");
    fs::write(&entry, src).expect("write the config");
    let env = |_: &str| None;
    load_v2(
        &entry,
        &V2Options {
            installed: &[],
            schemas,
            env: &env,
            hostname: &|| "build-01".to_owned(),
            by_hand: false,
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
        "import \"afkd\"\nimport \"service:manual\"\nimport \"agent:mock\"\nimport \"agent:stub\"\n\n\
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
        "a :: mock.agent(~model=\"m\", ~effort=.high)\nb :: stub.agent(~model=\"m\")\n",
        "    s := mock.session(a)\n    n := a.turns\n    $ echo #{n} #{s == s}\n",
    );
    let outcome = load(&src);
    assert!(outcome.errors.is_empty(), "{:#?}", outcome.errors);
    let config = outcome.config.expect("a clean load lowers");
    let kinds: Vec<(&str, Option<&str>)> = config
        .agents
        .iter()
        .map(|agent| {
            let declared = agent.declared.map(|decl| decl.kind);
            (agent.worker_kind.as_str(), declared)
        })
        .collect();
    assert_eq!(kinds, [("mock", Some("mock")), ("stub", Some("stub"))]);
}

#[test]
fn a_kind_the_seam_does_not_declare_is_unknown() {
    assert_eq!(
        error("import \"agent:claude\"\n"),
        "daemon.afkd:1:8: error: unknown agent package \"agent:claude\"\n\
         import \"agent:claude\"\n       \
         ^^^^^^^^^^^^^^\n  \
         hint: import one of the packages the note lists\n  \
         note: the agent packages are agent:mock, agent:stub\n"
    );
}

#[test]
fn a_kind_without_a_session_has_no_session_proc() {
    let src = config(
        "b :: stub.agent(~model=\"m\")\n",
        "    s := stub.session(b)\n",
    );
    assert_eq!(
        error(&src),
        "daemon.afkd:10:15: error: std package stub has no value \"session\"\n    \
         s := stub.session(b)\n              \
         ^^^^^^^\n  \
         hint: stub declares only agent kind stub and types, such as stub.Agent\n"
    );
}

#[test]
fn spend_fields_come_from_the_declaration() {
    let src = config(
        "b :: stub.agent(~model=\"m\")\n",
        "    n := b.turns\n    $ echo #{n}\n",
    );
    assert_eq!(
        error(&src),
        "daemon.afkd:10:12: error: stub.Agent has no field \"turns\"\n    \
         n := b.turns\n           \
         ^^^^^\n  \
         hint: its only field is duration\n"
    );
}

#[test]
fn the_effort_enum_is_the_declarations() {
    let src = config("E :: mock.Effort.high\na :: mock.agent(~effort=E)\n", "");
    assert_eq!(
        lowered(&src, "a").settings.opt_scalar("effort"),
        Some("high")
    );
    let src = config("a :: mock.agent(~effort=.medium)\n", "");
    assert_eq!(
        error(&src),
        "daemon.afkd:6:26: error: mock.Effort has no member \"medium\"\n\
         a :: mock.agent(~effort=.medium)\n                         \
         ^^^^^^\n  \
         hint: its members are .low and .high\n"
    );
}

#[test]
fn lowering_respells_by_the_declarations_words() {
    let fast = config("a :: mock.agent(~mode=.fast)\n", "");
    assert_eq!(
        lowered(&fast, "a").settings.opt_scalar("mode"),
        Some("Fast")
    );
    let slow = config("a :: mock.agent(~mode=.slow)\n", "");
    assert_eq!(
        lowered(&slow, "a").settings.opt_scalar("mode"),
        Some("slow")
    );
    // A declared kind's settings go to its worker as a tree, not typed as a plugin's.
    let stub = lowered(&config("b :: stub.agent(~region=\"eu — 欧州\")\n", ""), "b");
    assert_eq!(stub.settings.opt_scalar("region"), Some("eu — 欧州"));
    assert!(
        stub.plugin_settings.is_empty(),
        "{:?}",
        stub.plugin_settings
    );
}

#[test]
fn a_kind_without_rules_refuses_a_rule() {
    let src = config("b :: stub.agent(~allow=[\"Bash(make *)\"])\n", "");
    assert_eq!(
        error(&src),
        "daemon.afkd:6:25: error: stub.agent takes no rules in ~allow\n\
         b :: stub.agent(~allow=[\"Bash(make *)\"])\n                        \
         ^^^^^^^^^^^^^^\n  \
         hint: write the tool's name alone: \"Bash\"\n"
    );
    // A kind declared with rules takes one.
    let src = config("a :: mock.agent(~allow=[\"Bash(make *)\"])\n", "");
    assert_eq!(errors(&src), Vec::<String>::new());
}

#[test]
fn the_bypass_word_is_the_declarations() {
    let src = config("a :: mock.agent(~mode=.slow, ~allow=[\"Bash(x)\"])\n", "");
    assert_eq!(
        error(&src),
        "daemon.afkd:6:38: error: under .slow the rule \"Bash(x)\" refuses nothing\n\
         a :: mock.agent(~mode=.slow, ~allow=[\"Bash(x)\"])\n                                     \
         ^^^^^^^^^\n  \
         hint: drop ~mode=.slow, write \"Bash\" alone, or put what is refused in ~deny\n"
    );
    // Under any other word the rule refuses what it names.
    let src = config("a :: mock.agent(~mode=.fast, ~allow=[\"Bash(x)\"])\n", "");
    assert_eq!(errors(&src), Vec::<String>::new());
}

#[test]
fn the_other_kinds_parameter_is_noted() {
    let src = config("a :: mock.agent(~region=\"x\")\n", "");
    assert_eq!(
        error(&src),
        "daemon.afkd:6:18: error: mock.agent has no parameter \"region\"\n\
         a :: mock.agent(~region=\"x\")\n                 \
         ^^^^^^\n  \
         note: region is a parameter of stub.agent\n  \
         hint: remove it, or call stub.agent(…)\n"
    );
}

#[test]
fn a_kind_without_a_reply_refuses_brackets() {
    let decls = |kind: &str| {
        format!(
            "Report :: struct {{ ok: bool }}\nb :: {kind}.agent[Report](~model=\"m\")\n\
             f :: proc(a: {kind}.Agent[Report]) -> bool {{ a == a }}\n"
        )
    };
    let steps = |value: &str, kind: &str| {
        format!("    t: Result[{value}, {kind}.Error] = b(\"go\")\n    _ = t\n")
    };
    // The call's value is text: nothing on the `t` line is reported.
    let errors = errors(&config(&decls("stub"), &steps("str", "stub")));
    let tails: Vec<&str> = errors
        .iter()
        .map(|error| error.split_once('\n').map_or("", |(_, tail)| tail))
        .collect();
    assert_eq!(
        tails,
        [
            "b :: stub.agent[Report](~model=\"m\")\n                \
             ^^^^^^\n  \
             note: a stub agent replies with text\n  \
             hint: drop the brackets: stub.agent(…)\n",
            "f :: proc(a: stub.Agent[Report]) -> bool { a == a }\n             \
             ^^^^^^^^^^^^^^^^^^\n  \
             note: a stub agent replies with text\n  \
             hint: drop the brackets and their type\n",
        ],
        "{errors:#?}"
    );
    assert!(
        errors[0].starts_with("daemon.afkd:7:17: error: "),
        "{errors:#?}"
    );
    assert!(
        errors[1].starts_with("daemon.afkd:8:14: error: "),
        "{errors:#?}"
    );
    // A kind declared with a reply replies with its `[T]`.
    let src = config(&decls("mock"), &steps("Report", "mock"));
    assert_eq!(self::errors(&src), Vec::<String>::new());
}

#[test]
fn the_tools_note_names_the_declared_kinds() {
    let src = config(
        "/// Says hello.\np :: proc(name: str) -> str { \"hi #{name}\" }\n\
         b :: stub.agent(~tools=[p])\n",
        "",
    );
    assert_eq!(
        error(&src),
        "daemon.afkd:8:18: error: stub.agent takes no ~tools\n\
         b :: stub.agent(~tools=[p])\n                 \
         ^^^^^\n  \
         note: only a mock agent calls procs as tools\n  \
         hint: drop ~tools, or make the agent with mock.agent(…)\n"
    );
}

#[test]
fn the_reply_message_names_the_declared_kinds() {
    let src = config(
        "Report :: struct { ok: bool }\nb :: stub.agent[Report](~model=\"m\")\n\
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
            "daemon.afkd:7:17: error: only a mock agent declares its reply type",
            "daemon.afkd:8:14: error: only a mock agent or session type has a reply type",
        ]
    );
}

#[test]
fn the_parser_hint_names_the_declared_kinds() {
    assert_eq!(
        error("f :: proc(x: agent) { }\n"),
        "daemon.afkd:1:14: error: unknown type `agent`\n\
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
            "and agent kinds from agent, as in import \"agent:mock\"; the runtime's own \
             package is import \"afkd\""
        ),
        "{error}"
    );
}

#[test]
fn the_unknown_type_hint_names_a_declared_kind() {
    let error = error("import \"agent:stub\"\n\nf :: proc(x: Qzxwv) { }\n");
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
        ["daemon.afkd:1:14: error: unknown type `agent`\n\
             f :: proc(x: agent) { }\n             \
             ^^^^^\n  \
             hint: an agent's type names its kind: write a plugin's `<leaf>.Agent`\n"]
    );
    let errors = errors_in(&NoKinds, "import \"nope:x\"\n");
    assert!(
        errors[0].contains("and agent kinds from agent; the runtime's own package"),
        "{errors:#?}"
    );
    let errors = errors_in(&NoKinds, "f :: proc(x: Qzxwv) { }\n");
    assert!(
        errors[0].contains("a std package's types such as fs.Error,"),
        "{errors:#?}"
    );
}
