//! The agent kinds a load knows (reference §7.1), each an [`AgentDecl`]: everything lang reads
//! about the kind and its `ai` package. A load reads its set from
//! [`Schemas::agents`](crate::schema::Schemas::agents) and nowhere else, so the package
//! table, the session procs, the settings checks and lowering all agree on it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::schema::{worker_common, Key, Schema, ValueType};

/// A declared agent kind (§9.2): everything lang reads about it and its `ai` package.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is a fact of its own the kind declares, as a plugin's manifest writes it"
)]
pub struct AgentDecl {
    /// Its package's import path: `ai:claude`.
    pub path: String,
    /// The kind's name, which its package's import binds when it has no `as`: `claude`.
    pub kind: String,
    /// The types its package declares, written `<kind>.<Type>`: `Agent`, `Session`, `Error`
    /// and `Effort`.
    pub types: Vec<String>,
    /// The kind's own settings, its call's arguments after afkd's common keys, in the
    /// spec's order (§9.1).
    pub settings: Vec<AgentSetting>,
    /// Whether its package has `<kind>.session(…)`, a conversation with an agent (§9.5).
    pub session: bool,
    /// Whether a call to its agents, `ask critic[T](…)`, names the type its reply is decoded
    /// into (§9.3).
    pub reply: bool,
    /// What its agents' and sessions' sends have spent this run, as their fields: of `cost`,
    /// `turns` and `duration` (§9.3, §9.5).
    pub spend: Vec<String>,
    /// Each word of its settings its worker spells otherwise, with that spelling; a word not
    /// listed lowers as itself.
    pub words: BTreeMap<String, String>,
    /// Whether an item of its `allow` and `deny` may be a rule, `"Bash(make *)"` (§9.1).
    pub rules: bool,
    /// The setting word under which `allow` refuses nothing, if the kind has one: a rule in it
    /// refuses nothing, and an MCP tool's full name gives its whole server.
    pub bypass: Option<Bypass>,
    /// Whether an agent of it calls procs as tools, its `~tools` (§9.8).
    pub tools: bool,
}

/// One of an [`AgentDecl`]'s own settings.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSetting {
    /// Its key.
    pub name: String,
    /// What it takes.
    pub ty: SettingType,
}

/// What an [`AgentSetting`] takes.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SettingType {
    /// A string.
    Str,
    /// A list of strings.
    StrList,
    /// One of a set of words, in the order the spec lists them.
    Words(Vec<String>),
}

/// The setting word of an [`AgentDecl`] under which its `allow` refuses nothing, as
/// `permission_mode` set to `Bypass_Permissions` does: an allow rule refuses nothing, and an
/// MCP tool's full name gives its whole server, so the two are load errors.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bypass {
    /// The setting's key.
    pub setting: String,
    /// The word.
    pub word: String,
}

impl AgentDecl {
    /// The settings of an agent of the kind, its call's arguments (§9.1): afkd's common keys,
    /// then the kind's own.
    #[must_use]
    pub fn schema(&self) -> Schema {
        let own = self
            .settings
            .iter()
            .map(|setting| {
                let ty = match &setting.ty {
                    SettingType::Str => ValueType::string(),
                    SettingType::StrList => ValueType::list(ValueType::string()),
                    SettingType::Words(words) => ValueType::Enum(words.clone()),
                };
                Key::new(&setting.name, ty)
            })
            .collect();
        worker_common().with(&Schema::new(own))
    }

    /// How its worker spells setting word `word`.
    #[must_use]
    pub fn lowered_word(&self, word: &str) -> String {
        self.words.get(word).map_or(word, String::as_str).to_owned()
    }

    /// Whether the kind has its own setting `name`.
    #[must_use]
    pub fn has_setting(&self, name: &str) -> bool {
        self.setting(name).is_some()
    }

    /// The words of its own setting `name`, if that setting takes words.
    pub(crate) fn words_of(&self, name: &str) -> Option<&[String]> {
        match &self.setting(name)?.ty {
            SettingType::Words(words) => Some(words),
            SettingType::Str | SettingType::StrList => None,
        }
    }

    fn setting(&self, name: &str) -> Option<&AgentSetting> {
        self.settings.iter().find(|setting| setting.name == name)
    }
}

/// The declaration of kind `kind` in `agents`.
#[must_use]
pub fn find(agents: &'static [AgentDecl], kind: &str) -> Option<&'static AgentDecl> {
    agents.iter().find(|decl| decl.kind == kind)
}

/// The kinds of `agents` that `has`, as prose: `claude and codex`.
pub(crate) fn and_kinds(agents: &[AgentDecl], has: impl Fn(&AgentDecl) -> bool) -> String {
    let kinds: Vec<&str> = agents
        .iter()
        .filter(|d| has(d))
        .map(|d| d.kind.as_str())
        .collect();
    crate::resolve::and_list(&kinds)
}

/// The kinds of `agents` that `has`, as alternatives: `claude or codex`.
pub(crate) fn or_kinds(agents: &[AgentDecl], has: impl Fn(&AgentDecl) -> bool) -> String {
    let kinds: Vec<String> = agents
        .iter()
        .filter(|d| has(d))
        .map(|d| d.kind.clone())
        .collect();
    crate::schema::or_list(&kinds)
}

/// claude's and codex's declarations, read from their crates' manifests: the kinds lang's
/// own tests load with.
#[cfg(test)]
pub(crate) fn fixture() -> &'static [AgentDecl] {
    static FIXTURE: std::sync::LazyLock<Vec<AgentDecl>> = std::sync::LazyLock::new(|| {
        [
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../claude/afkd-plugin.toml"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../codex/afkd-plugin.toml"
            )),
        ]
        .into_iter()
        .map(|text| crate::manifest::read_agent(text).expect("a crate's agent manifest reads"))
        .collect()
    });
    &FIXTURE
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::EFFORT;

    #[test]
    fn the_kinds_schemas_are_the_specs() {
        let names = |kind: &str| -> Vec<String> {
            let schema = find(fixture(), kind).unwrap().schema();
            schema.names().into_iter().map(str::to_owned).collect()
        };
        assert_eq!(
            names("claude"),
            [
                "timeout",
                "skills",
                "session",
                "model",
                "effort",
                "permission_mode",
                "allow",
                "deny"
            ]
        );
        assert_eq!(
            names("codex"),
            ["timeout", "skills", "session", "model", "effort"]
        );
        let ty = |kind: &str, key: &str| {
            let schema = find(fixture(), kind).unwrap().schema();
            schema.key(key).unwrap().ty.clone()
        };
        assert_eq!(ty("claude", "model"), ValueType::string());
        assert_eq!(ty("claude", "allow"), ValueType::list(ValueType::string()));
        assert_eq!(
            ty("claude", "permission_mode"),
            ValueType::words(&[
                "Accept_Edits",
                "Auto",
                "Bypass_Permissions",
                "Dont_Ask",
                "Manual",
                "Plan",
            ])
        );
        assert_eq!(
            ty("codex", "effort"),
            ValueType::words(&["Minimal", "Low", "Medium", "High", "Xhigh"])
        );
        assert!(find(fixture(), "kanban").is_none());
    }

    #[test]
    fn a_word_lowers_by_its_kinds_spelling() {
        let claude = find(fixture(), "claude").unwrap();
        assert_eq!(
            claude.lowered_word("Bypass_Permissions"),
            "bypassPermissions"
        );
        assert_eq!(claude.lowered_word("Accept_Edits"), "acceptEdits");
        assert_eq!(claude.lowered_word("Dont_Ask"), "dontAsk");
        assert_eq!(claude.lowered_word("Manual"), "manual");
        assert_eq!(claude.lowered_word("High"), "high");
        assert_eq!(claude.lowered_word("Xhigh"), "xhigh");
        let codex = find(fixture(), "codex").unwrap();
        assert_eq!(codex.lowered_word("Accept_Edits"), "Accept_Edits");
        assert_eq!(codex.lowered_word("Minimal"), "minimal");
    }

    #[test]
    fn kinds_join_as_prose() {
        assert_eq!(
            and_kinds(fixture(), |d| d.has_setting(EFFORT)),
            "claude and codex"
        );
        assert_eq!(and_kinds(fixture(), |d| d.rules), "claude");
        assert_eq!(and_kinds(&[], |_| true), "");
        assert_eq!(or_kinds(fixture(), |d| d.reply), "claude or codex");
        assert_eq!(or_kinds(fixture(), |d| d.rules), "claude");
        assert_eq!(or_kinds(&[], |_| true), "");
    }
}
