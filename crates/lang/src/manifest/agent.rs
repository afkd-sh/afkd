//! An agent kind's manifest: the `afkd-plugin.toml` that declares a kind afkd builds a
//! worker for, a plugin's header with an `[agent]` table, read into the kind's
//! [`AgentDecl`]. Its settings are `[[agent.setting]]` tables of a plugin's
//! `[[kind.setting]]` shape, read by the same rules, and [`read_agent`] holds the facts a load
//! relies on to agree with each other, so a manifest that breaks one is refused here.

use std::collections::BTreeMap;

use serde::Deserialize;

use super::{declared, one_line, setting_type, SettingDecl};
use crate::agent::{AgentDecl, AgentSetting, Bypass, SettingType};
use crate::lexer::is_identifier;
use crate::package::PluginShape;
use crate::resolve::is_reserved_word;
use crate::schema::{worker_common, ValueType};
use crate::types::{Described, StdTypeDoc, EFFORT, EFFORT_TYPE, MESSAGE};

/// The manifest protocol an agent kind's manifest declares.
const PROTO: u32 = 2;

/// The types an agent kind's package may declare: a reference to an agent of it, a
/// conversation with one (§9.5), the `Err` of a failed call, and the enum of its `effort`
/// words (§9.2).
///
/// Each is described the way its package states it (§2.8, §2.9). An agent and a session list
/// every spend field a kind may declare, of which a kind's package keeps its own; an Effort
/// lists no values, which are the manifest's `effort` words.
pub(crate) const KIND_TYPES: [StdTypeDoc; 4] = [
    StdTypeDoc::new(
        "Agent",
        "A reference to an agent of this kind, which reads what its calls have spent this run.",
    )
    .fields(&SPEND),
    StdTypeDoc::new(
        "Session",
        "A conversation with an agent of this kind, which reads what its calls have spent this run.",
    )
    .fields(&SPEND),
    StdTypeDoc::new(
        "Error",
        "Why a call to an agent or a session of this kind failed: the `Err` of the call.",
    )
    .fields(&[MESSAGE]),
    StdTypeDoc::new(
        EFFORT_TYPE,
        "One of the kind's `effort` words, which a local, a field or a parameter may hold.",
    ),
];

/// What an agent's sends may have spent, as its fields (§7.4, §9.3, §9.5).
pub(crate) const SPEND: [Described; 3] = [
    Described::new(
        "cost",
        "The US dollars the agent's calls cost this run, `0.0` when the kind reported none.",
    ),
    Described::new("turns", "The turns the agent's calls took this run."),
    Described::new("duration", "The wall time the agent's calls took this run."),
];

/// An agent kind's manifest as written. Unknown fields are tolerated, as in a plugin's.
#[derive(Debug, Deserialize)]
struct AgentManifest {
    name: String,
    proto: u32,
    shape: PluginShape,
    agent: AgentTable,
}

/// The `[agent]` table.
#[derive(Debug, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is a fact of its own the kind declares, as `AgentDecl` holds it"
)]
struct AgentTable {
    #[serde(default)]
    types: Vec<String>,
    #[serde(default)]
    setting: Vec<SettingDecl>,
    #[serde(default)]
    session: bool,
    #[serde(default)]
    reply: bool,
    #[serde(default)]
    spend: Vec<String>,
    /// `[agent.words]`: each setting word the worker spells otherwise, with that spelling.
    #[serde(default)]
    words: BTreeMap<String, String>,
    #[serde(default)]
    rules: bool,
    #[serde(default)]
    bypass: Option<BypassDecl>,
    #[serde(default)]
    tools: bool,
}

/// `bypass = { setting = "…", word = "…" }`.
#[derive(Debug, Deserialize)]
struct BypassDecl {
    setting: String,
    word: String,
}

/// Reads the agent kind the manifest `text` declares, or returns the one-line problem that
/// refuses it.
///
/// # Errors
///
/// Returns the one-line problem that refuses `text`: TOML that does not parse, a header that
/// is not an agent kind's, or an `[agent]` table whose facts do not agree.
pub fn read_agent(text: &str) -> Result<AgentDecl, String> {
    let manifest: AgentManifest = toml::from_str(text).map_err(|err| one_line(&err.to_string()))?;
    let Some(kind) = manifest.name.strip_prefix("ai:") else {
        return Err(format!(
            "declares name `{}`; an agent kind's manifest is named `ai:<kind>`",
            manifest.name
        ));
    };
    if !is_identifier(kind) || kind == "_" {
        return Err(format!(
            "declares name `{}`, whose kind is not an identifier ([A-Za-z_][A-Za-z0-9_]*)",
            manifest.name
        ));
    }
    if is_reserved_word(kind) {
        return Err(format!(
            "declares name `{}`, whose kind is a reserved word; a config binds the kind's \
             name, so it cannot be one",
            manifest.name
        ));
    }
    if manifest.proto != PROTO {
        return Err(format!(
            "declares plugin protocol {}; an agent kind's manifest is proto {PROTO}",
            manifest.proto
        ));
    }
    if manifest.shape != PluginShape::Provider {
        return Err(format!(
            "declares shape `{}`; an agent kind's manifest is a `provider`",
            manifest.shape
        ));
    }

    let agent = manifest.agent;
    let owner = format!(" on agent kind `{kind}`");
    for (i, ty) in agent.types.iter().enumerate() {
        if !KIND_TYPES.iter().any(|doc| doc.name == ty) {
            return Err(format!(
                "declares type `{ty}`{owner}; an agent kind's types are Agent, Session, Error \
                 and {EFFORT_TYPE}"
            ));
        }
        if agent.types[..i].contains(ty) {
            return Err(format!("declares type `{ty}`{owner} twice"));
        }
    }
    let settings = read_settings(&agent.setting, &owner)?;
    let decl = AgentDecl {
        path: manifest.name.clone(),
        kind: kind.to_owned(),
        types: agent.types,
        settings,
        session: agent.session,
        reply: agent.reply,
        spend: agent.spend,
        words: agent.words,
        rules: agent.rules,
        bypass: agent.bypass.map(|bypass| Bypass {
            setting: bypass.setting,
            word: bypass.word,
        }),
        tools: agent.tools,
    };
    agrees(&decl, &owner)?;
    Ok(decl)
}

/// The `[[agent.setting]]`s, each held to an agent setting's rules. `owner` is
/// `" on agent kind `claude`"`.
fn read_settings(decls: &[SettingDecl], owner: &str) -> Result<Vec<AgentSetting>, String> {
    let common = worker_common();
    let mut settings: Vec<AgentSetting> = Vec::with_capacity(decls.len());
    for decl in decls {
        let name = &decl.name;
        declared("setting", name, owner)?;
        let flag = if decl.required {
            Some("required")
        } else if decl.default.is_some() {
            Some("default")
        } else if decl.jitter {
            Some("jitter")
        } else if decl.named_only {
            Some("named_only")
        } else {
            None
        };
        if let Some(flag) = flag {
            return Err(format!(
                "declares setting `{name}`{owner} with `{flag}`; an agent kind's setting has \
                 only a `name`, a `type` and an enum's `values`"
            ));
        }
        let ty = setting_type(&decl.ty, decl.values.as_deref())
            .map_err(|problem| format!("declares setting `{name}`{owner} with {problem}"))?;
        let ty = match ty {
            ValueType::Str(_) => SettingType::Str,
            ValueType::List(item) if matches!(*item, ValueType::Str(_)) => SettingType::StrList,
            ValueType::Enum(words) => SettingType::Words(words),
            _ => {
                return Err(format!(
                    "declares setting `{name}`{owner} with type `{}`; an agent kind's setting \
                     is str, list[str] or enum",
                    decl.ty
                ))
            }
        };
        if common.key(name).is_some() {
            return Err(format!(
                "declares setting `{name}`{owner}, a key every agent has (reference §7.2); an \
                 agent kind cannot redeclare it"
            ));
        }
        if settings.iter().any(|setting| setting.name == *name) {
            return Err(format!("declares setting `{name}`{owner} twice"));
        }
        settings.push(AgentSetting {
            name: name.clone(),
            ty,
        });
    }
    Ok(settings)
}

/// Holds `decl`'s facts to each other: its spend fields, its Session and Effort types, the
/// words it lowers, its bypass word and its rules.
fn agrees(decl: &AgentDecl, owner: &str) -> Result<(), String> {
    for (i, field) in decl.spend.iter().enumerate() {
        if !SPEND.iter().any(|spend| spend.name == field) {
            return Err(format!(
                "declares spend field `{field}`{owner}; a spend field is cost, turns or \
                 duration"
            ));
        }
        if decl.spend[..i].contains(field) {
            return Err(format!("declares spend field `{field}`{owner} twice"));
        }
    }
    let has_type = |ty: &str| decl.types.iter().any(|declared| declared == ty);
    match (has_type("Session"), decl.session) {
        (true, false) => {
            return Err(format!(
                "declares type `Session`{owner} without `session = true`; a kind has a Session \
                 type exactly when it has sessions"
            ))
        }
        (false, true) => {
            return Err(format!(
                "declares `session = true`{owner} without type `Session`; a kind has a Session \
                 type exactly when it has sessions"
            ))
        }
        _ => {}
    }
    match (has_type(EFFORT_TYPE), decl.words_of(EFFORT).is_some()) {
        (true, false) => {
            return Err(format!(
                "declares type `{EFFORT_TYPE}`{owner} with no `{EFFORT}` setting of type \
                 `enum`; the {EFFORT_TYPE} type is that setting's words"
            ))
        }
        (false, true) => {
            return Err(format!(
                "declares an `{EFFORT}` setting of type `enum`{owner} without type \
                 `{EFFORT_TYPE}`; the {EFFORT_TYPE} type is that setting's words"
            ))
        }
        _ => {}
    }
    for word in decl.words.keys() {
        let takes = decl.settings.iter().any(|setting| {
            decl.words_of(&setting.name)
                .is_some_and(|words| words.contains(word))
        });
        if !takes {
            return Err(format!(
                "declares lowered word `{word}`{owner}, which none of its enum settings takes"
            ));
        }
    }
    if let Some(Bypass { setting, word }) = &decl.bypass {
        if !decl
            .words_of(setting)
            .is_some_and(|words| words.contains(word))
        {
            return Err(format!(
                "declares bypass word `{word}` of setting `{setting}`{owner}, which is not one \
                 of that setting's enum words"
            ));
        }
    }
    if decl.rules && !decl.has_setting("allow") && !decl.has_setting("deny") {
        return Err(format!(
            "declares `rules = true`{owner} with neither an `allow` nor a `deny` setting; a \
             rule is an item of one"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A header of an agent kind `mock`.
    const HEADER: &str = "name = \"ai:mock\"\nproto = 2\nshape = \"provider\"\n";

    /// A kind that declares every fact a kind may.
    const MOCK: &str = r#"
name = "ai:mock"
proto = 2
shape = "provider"

[agent]
types = ["Agent", "Session", "Error", "Effort"]
session = true
reply = true
spend = ["cost", "duration"]
rules = true
bypass = { setting = "mode", word = "Yolo" }
tools = true

[agent.words]
Yolo = "YOLO"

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
values = ["Careful", "Yolo"]

[[agent.setting]]
name = "allow"
type = "list[str]"
"#;

    /// The `[agent]` table `table` under [`HEADER`], refused, as its message.
    fn refused(table: &str) -> String {
        read_agent(&format!("{HEADER}\n[agent]\n{table}")).unwrap_err()
    }

    #[test]
    fn a_manifest_reads_into_its_declaration() {
        let words = |words: &[&str]| words.iter().map(|w| (*w).to_owned()).collect();
        let setting = |name: &str, ty| AgentSetting {
            name: name.to_owned(),
            ty,
        };
        assert_eq!(
            read_agent(MOCK).unwrap(),
            AgentDecl {
                path: "ai:mock".to_owned(),
                kind: "mock".to_owned(),
                types: words(&["Agent", "Session", "Error", "Effort"]),
                settings: vec![
                    setting("model", SettingType::Str),
                    setting("effort", SettingType::Words(words(&["Low", "High"]))),
                    setting("mode", SettingType::Words(words(&["Careful", "Yolo"]))),
                    setting("allow", SettingType::StrList),
                ],
                session: true,
                reply: true,
                spend: words(&["cost", "duration"]),
                words: BTreeMap::from([("Yolo".to_owned(), "YOLO".to_owned())]),
                rules: true,
                bypass: Some(Bypass {
                    setting: "mode".to_owned(),
                    word: "Yolo".to_owned(),
                }),
                tools: true,
            }
        );
    }

    #[test]
    fn an_empty_agent_table_declares_a_kind_with_nothing() {
        let decl = read_agent(&format!("{HEADER}[agent]\n")).unwrap();
        assert_eq!(decl.kind, "mock");
        assert!(decl.types.is_empty() && decl.settings.is_empty() && decl.spend.is_empty());
        assert!(!decl.session && !decl.reply && !decl.rules && !decl.tools);
        assert_eq!(decl.bypass, None);
    }

    #[test]
    fn unknown_keys_and_tables_are_tolerated() {
        let text = format!(
            "version = \"1.0.0\"\nexec = \"bin/mock\"\n{}\n[extra]\nnote = \"hi\"\n",
            MOCK.replace("tools = true", "tools = true\ncolour = \"blue\"")
        );
        assert_eq!(read_agent(&text).unwrap(), read_agent(MOCK).unwrap());
    }

    #[test]
    fn a_toml_error_is_one_line() {
        let problem = read_agent(&format!("{HEADER}[agent\n")).unwrap_err();
        assert!(!problem.contains('\n'), "{problem}");
        assert!(problem.starts_with("TOML parse error"), "{problem}");
        let problem = read_agent(HEADER).unwrap_err();
        assert!(problem.contains("missing field `agent`"), "{problem}");
    }

    #[test]
    fn a_header_that_is_not_an_agent_kinds_is_refused() {
        let with = |header: &str| read_agent(&format!("{header}[agent]\n")).unwrap_err();
        assert_eq!(
            with("name = \"@acme/kanban\"\nproto = 2\nshape = \"provider\"\n"),
            "declares name `@acme/kanban`; an agent kind's manifest is named `ai:<kind>`"
        );
        assert_eq!(
            with("name = \"ai:my-kind\"\nproto = 2\nshape = \"provider\"\n"),
            "declares name `ai:my-kind`, whose kind is not an identifier \
             ([A-Za-z_][A-Za-z0-9_]*)"
        );
        assert_eq!(
            with("name = \"ai:proc\"\nproto = 2\nshape = \"provider\"\n"),
            "declares name `ai:proc`, whose kind is a reserved word; a config binds the \
             kind's name, so it cannot be one"
        );
        assert_eq!(
            with("name = \"ai:mock\"\nproto = 1\nshape = \"provider\"\n"),
            "declares plugin protocol 1; an agent kind's manifest is proto 2"
        );
        assert_eq!(
            with("name = \"ai:mock\"\nproto = 2\nshape = \"companion\"\n"),
            "declares shape `companion`; an agent kind's manifest is a `provider`"
        );
    }

    #[test]
    fn types_are_the_four_an_agent_package_has() {
        assert_eq!(
            refused("types = [\"Agent\", \"Reply\"]\n"),
            "declares type `Reply` on agent kind `mock`; an agent kind's types are Agent, \
             Session, Error and Effort"
        );
        assert_eq!(
            refused("types = [\"Agent\", \"Error\", \"Agent\"]\n"),
            "declares type `Agent` on agent kind `mock` twice"
        );
    }

    #[test]
    fn a_setting_takes_a_string_a_list_of_strings_or_words() {
        let setting = |body: &str| refused(&format!("[[agent.setting]]\n{body}"));
        assert_eq!(
            setting("name = \"retries\"\ntype = \"int\"\n"),
            "declares setting `retries` on agent kind `mock` with type `int`; an agent \
             kind's setting is str, list[str] or enum"
        );
        assert_eq!(
            setting("name = \"modes\"\ntype = \"list[enum]\"\nvalues = [\"A\"]\n"),
            "declares setting `modes` on agent kind `mock` with type `list[enum]`; an agent \
             kind's setting is str, list[str] or enum"
        );
        assert_eq!(
            setting("name = \"effort\"\ntype = \"enum\"\n"),
            "declares setting `effort` on agent kind `mock` with type `enum` and no \
             `values`; an enum lists its words"
        );
        // `string` is the unknown type `strng` is, with the type it means written after.
        assert_eq!(
            setting("name = \"model\"\ntype = \"string\"\n"),
            "declares setting `model` on agent kind `mock` with type `string`; a type is int, \
             float, bool, str, duration, enum, list[T], map[str, T] or T?; write `str`"
        );
        assert_eq!(
            setting("name = \"model\"\ntype = \"strng\"\n"),
            "declares setting `model` on agent kind `mock` with type `strng`; a type is int, \
             float, bool, str, duration, enum, list[T], map[str, T] or T?"
        );
        assert_eq!(
            setting("name = \"my-model\"\ntype = \"str\"\n"),
            "declares setting `my-model` on agent kind `mock`, which is not an identifier \
             ([A-Za-z_][A-Za-z0-9_]*)"
        );
    }

    #[test]
    fn a_setting_has_no_default_and_is_never_required() {
        for (line, flag) in [
            ("required = true", "required"),
            ("default = \"opus\"", "default"),
            ("jitter = true", "jitter"),
            ("named_only = true", "named_only"),
        ] {
            assert_eq!(
                refused(&format!(
                    "[[agent.setting]]\nname = \"model\"\ntype = \"str\"\n{line}\n"
                )),
                format!(
                    "declares setting `model` on agent kind `mock` with `{flag}`; an agent \
                     kind's setting has only a `name`, a `type` and an enum's `values`"
                )
            );
        }
    }

    #[test]
    fn a_setting_is_declared_once_and_is_not_a_common_key() {
        assert_eq!(
            refused("[[agent.setting]]\nname = \"timeout\"\ntype = \"str\"\n"),
            "declares setting `timeout` on agent kind `mock`, a key every agent has \
             (reference §7.2); an agent kind cannot redeclare it"
        );
        assert_eq!(
            refused(
                "[[agent.setting]]\nname = \"model\"\ntype = \"str\"\n\
                 [[agent.setting]]\nname = \"model\"\ntype = \"str\"\n"
            ),
            "declares setting `model` on agent kind `mock` twice"
        );
    }

    #[test]
    fn spend_fields_are_cost_turns_and_duration_once_each() {
        assert_eq!(
            refused("spend = [\"turns\", \"tokens\"]\n"),
            "declares spend field `tokens` on agent kind `mock`; a spend field is cost, turns \
             or duration"
        );
        assert_eq!(
            refused("spend = [\"turns\", \"turns\"]\n"),
            "declares spend field `turns` on agent kind `mock` twice"
        );
    }

    #[test]
    fn a_session_type_goes_with_sessions() {
        assert_eq!(
            refused("types = [\"Agent\", \"Session\"]\n"),
            "declares type `Session` on agent kind `mock` without `session = true`; a kind has \
             a Session type exactly when it has sessions"
        );
        assert_eq!(
            refused("types = [\"Agent\"]\nsession = true\n"),
            "declares `session = true` on agent kind `mock` without type `Session`; a kind has \
             a Session type exactly when it has sessions"
        );
    }

    #[test]
    fn an_effort_type_goes_with_an_effort_of_words() {
        assert_eq!(
            refused("types = [\"Effort\"]\n[[agent.setting]]\nname = \"effort\"\ntype = \"str\"\n"),
            "declares type `Effort` on agent kind `mock` with no `effort` setting of type \
             `enum`; the Effort type is that setting's words"
        );
        assert_eq!(
            refused("[[agent.setting]]\nname = \"effort\"\ntype = \"enum\"\nvalues = [\"Low\"]\n"),
            "declares an `effort` setting of type `enum` on agent kind `mock` without type \
             `Effort`; the Effort type is that setting's words"
        );
    }

    #[test]
    fn a_lowered_word_is_a_word_of_an_enum_setting() {
        assert_eq!(
            refused(
                "[agent.words]\nYolo = \"YOLO\"\n\
                 [[agent.setting]]\nname = \"mode\"\ntype = \"enum\"\nvalues = [\"Careful\"]\n"
            ),
            "declares lowered word `Yolo` on agent kind `mock`, which none of its enum \
             settings takes"
        );
    }

    #[test]
    fn a_bypass_word_is_a_word_of_its_setting() {
        let mode = "[[agent.setting]]\nname = \"mode\"\ntype = \"enum\"\nvalues = [\"Careful\"]\n\
                    [[agent.setting]]\nname = \"model\"\ntype = \"str\"\n";
        assert_eq!(
            refused(&format!(
                "bypass = {{ setting = \"mode\", word = \"Yolo\" }}\n{mode}"
            )),
            "declares bypass word `Yolo` of setting `mode` on agent kind `mock`, which is not \
             one of that setting's enum words"
        );
        assert_eq!(
            refused(&format!(
                "bypass = {{ setting = \"model\", word = \"Careful\" }}\n{mode}"
            )),
            "declares bypass word `Careful` of setting `model` on agent kind `mock`, which is \
             not one of that setting's enum words"
        );
    }

    #[test]
    fn rules_need_an_allow_or_a_deny() {
        assert_eq!(
            refused("rules = true\n[[agent.setting]]\nname = \"model\"\ntype = \"str\"\n"),
            "declares `rules = true` on agent kind `mock` with neither an `allow` nor a `deny` \
             setting; a rule is an item of one"
        );
        let deny = "rules = true\n[[agent.setting]]\nname = \"deny\"\ntype = \"list[str]\"\n";
        assert!(read_agent(&format!("{HEADER}[agent]\n{deny}")).is_ok());
    }
}
