//! The agent kinds a load knows (lang-v2 §9.2), each an [`AgentDecl`]: everything lang reads
//! about the kind and its `agent` package. A load reads its set from
//! [`Schemas::agents`](crate::schema::Schemas::agents) and nowhere else, so the package
//! table, the session procs, the settings checks and lowering all agree on it.

use crate::schema::{worker_common, Key, Schema, ValueType};

mod builtin;

/// A declared agent kind (§9.2): everything lang reads about it and its `agent` package.
#[derive(Debug, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is a fact of its own the kind declares, as a plugin's manifest writes it"
)]
pub struct AgentDecl {
    /// Its package's import path: `agent:claude`.
    pub path: &'static str,
    /// The kind's name, which its package's import binds when it has no `as`: `claude`.
    pub kind: &'static str,
    /// The types its package declares, written `<kind>.<Type>`: `Agent`, `Session`, `Error`
    /// and `Effort`.
    pub types: &'static [&'static str],
    /// The kind's own settings, its call's arguments after afkd's common keys, in the
    /// spec's order (§9.1).
    pub settings: &'static [AgentSetting],
    /// Whether its package has `<kind>.session(…)`, a conversation with an agent (§9.5).
    pub session: bool,
    /// Whether `<kind>.agent[T](…)` declares the type its reply is decoded into (§9.3).
    pub reply: bool,
    /// What its agents' and sessions' sends have spent this run, as their fields: of `cost`,
    /// `turns` and `duration` (§9.3, §9.5).
    pub spend: &'static [&'static str],
    /// Each word of its settings its worker spells otherwise, with that spelling; a word not
    /// listed lowers as itself.
    pub words: &'static [(&'static str, &'static str)],
    /// Whether an item of its `allow` and `deny` may be a rule, `"Bash(make *)"` (§9.1).
    pub rules: bool,
    /// The setting word under which an allow rule refuses nothing, if the kind has one.
    pub bypass: Option<Bypass>,
    /// Whether an agent of it calls procs as tools, its `~tools` (§9.8).
    pub tools: bool,
}

/// One of an [`AgentDecl`]'s own settings.
#[derive(Debug, PartialEq, Eq)]
pub struct AgentSetting {
    /// Its key.
    pub name: &'static str,
    /// What it takes.
    pub ty: SettingType,
}

/// What an [`AgentSetting`] takes.
#[derive(Debug, PartialEq, Eq)]
pub enum SettingType {
    /// A string.
    Str,
    /// A list of strings.
    StrList,
    /// One of a set of words, in the order the spec lists them.
    Words(&'static [&'static str]),
}

/// The setting word of an [`AgentDecl`] under which its allow rules refuse nothing:
/// `permission_mode` set to `bypass_permissions`.
#[derive(Debug, PartialEq, Eq)]
pub struct Bypass {
    /// The setting's key.
    pub setting: &'static str,
    /// The word.
    pub word: &'static str,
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
                let ty = match setting.ty {
                    SettingType::Str => ValueType::string(),
                    SettingType::StrList => ValueType::list(ValueType::string()),
                    SettingType::Words(words) => ValueType::words(words),
                };
                Key::new(setting.name, ty)
            })
            .collect();
        worker_common().with(&Schema::new(own))
    }

    /// How its worker spells setting word `word`.
    #[must_use]
    pub fn lowered_word(&self, word: &str) -> String {
        self.words
            .iter()
            .find(|(v2, _)| *v2 == word)
            .map_or(word, |(_, spelled)| spelled)
            .to_owned()
    }

    /// Whether the kind has its own setting `name`.
    #[must_use]
    pub fn has_setting(&self, name: &str) -> bool {
        self.setting(name).is_some()
    }

    /// The words of its own setting `name`, if that setting takes words.
    pub(crate) fn words_of(&self, name: &str) -> Option<&'static [&'static str]> {
        match self.setting(name)?.ty {
            SettingType::Words(words) => Some(words),
            SettingType::Str | SettingType::StrList => None,
        }
    }

    fn setting(&self, name: &str) -> Option<&AgentSetting> {
        self.settings.iter().find(|setting| setting.name == name)
    }
}

/// The agent kinds afkd compiles in, claude's and codex's, which a load knows when its
/// [`Schemas`](crate::schema::Schemas) declares no others.
#[must_use]
pub fn builtin() -> &'static [AgentDecl] {
    &builtin::BUILTIN
}

/// The declaration of kind `kind` in `agents`.
#[must_use]
pub fn find(agents: &'static [AgentDecl], kind: &str) -> Option<&'static AgentDecl> {
    agents.iter().find(|decl| decl.kind == kind)
}

/// The kinds of `agents` that `has`, as prose: `claude and codex`.
pub(crate) fn and_kinds(agents: &[AgentDecl], has: impl Fn(&AgentDecl) -> bool) -> String {
    let kinds: Vec<&str> = agents.iter().filter(|d| has(d)).map(|d| d.kind).collect();
    crate::resolve::and_list(&kinds)
}

/// The kinds of `agents` that `has`, as alternatives: `claude or codex`.
pub(crate) fn or_kinds(agents: &[AgentDecl], has: impl Fn(&AgentDecl) -> bool) -> String {
    let kinds: Vec<String> = agents
        .iter()
        .filter(|d| has(d))
        .map(|d| d.kind.to_owned())
        .collect();
    crate::schema::or_list(&kinds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{EFFORT, EFFORT_TYPE};

    #[test]
    fn each_declaration_is_consistent() {
        for decl in builtin() {
            let kind = decl.kind;
            assert_eq!(decl.path, format!("agent:{kind}"));
            assert_eq!(
                decl.types.contains(&"Session"),
                decl.session,
                "{kind}: a Session type exactly when it has a session"
            );
            assert_eq!(
                decl.types.contains(&EFFORT_TYPE),
                decl.words_of(EFFORT).is_some(),
                "{kind}: an Effort type exactly when its effort takes words"
            );
            for field in decl.spend {
                assert!(
                    ["cost", "turns", "duration"].contains(field),
                    "{kind}: spend field {field}"
                );
            }
            let words: Vec<&str> = decl
                .settings
                .iter()
                .filter_map(|setting| decl.words_of(setting.name))
                .flatten()
                .copied()
                .collect();
            for (word, _) in decl.words {
                assert!(words.contains(word), "{kind}: lowers no word {word}");
            }
            if let Some(bypass) = &decl.bypass {
                assert!(
                    decl.words_of(bypass.setting)
                        .is_some_and(|words| words.contains(&bypass.word)),
                    "{kind}: bypass {}={}",
                    bypass.setting,
                    bypass.word
                );
            }
            if decl.rules {
                assert!(
                    decl.has_setting("allow") || decl.has_setting("deny"),
                    "{kind}: rules with no allow or deny"
                );
            }
        }
    }

    #[test]
    fn the_builtin_schemas_are_the_specs() {
        let names = |kind: &str| -> Vec<String> {
            let schema = find(builtin(), kind).unwrap().schema();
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
            let schema = find(builtin(), kind).unwrap().schema();
            schema.key(key).unwrap().ty.clone()
        };
        assert_eq!(ty("claude", "model"), ValueType::string());
        assert_eq!(ty("claude", "allow"), ValueType::list(ValueType::string()));
        assert_eq!(
            ty("claude", "permission_mode"),
            ValueType::words(&[
                "accept_edits",
                "auto",
                "bypass_permissions",
                "dont_ask",
                "manual",
                "plan",
            ])
        );
        assert_eq!(
            ty("codex", "effort"),
            ValueType::words(&["minimal", "low", "medium", "high", "xhigh"])
        );
        assert!(find(builtin(), "kanban").is_none());
    }

    #[test]
    fn a_word_lowers_by_its_kinds_spelling() {
        let claude = find(builtin(), "claude").unwrap();
        assert_eq!(
            claude.lowered_word("bypass_permissions"),
            "bypassPermissions"
        );
        assert_eq!(claude.lowered_word("accept_edits"), "acceptEdits");
        assert_eq!(claude.lowered_word("dont_ask"), "dontAsk");
        assert_eq!(claude.lowered_word("manual"), "manual");
        assert_eq!(claude.lowered_word("high"), "high");
        let codex = find(builtin(), "codex").unwrap();
        assert_eq!(codex.lowered_word("accept_edits"), "accept_edits");
    }

    #[test]
    fn kinds_join_as_prose() {
        assert_eq!(
            and_kinds(builtin(), |d| d.has_setting(EFFORT)),
            "claude and codex"
        );
        assert_eq!(and_kinds(builtin(), |d| d.rules), "claude");
        assert_eq!(and_kinds(&[], |_| true), "");
        assert_eq!(or_kinds(builtin(), |d| d.reply), "claude or codex");
        assert_eq!(or_kinds(builtin(), |d| d.rules), "claude");
        assert_eq!(or_kinds(&[], |_| true), "");
    }
}
