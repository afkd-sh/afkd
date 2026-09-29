//! The proto 2 plugin manifest (ADR-0083, lang-v2 §16.2-§16.4): what a plugin provides to a
//! v2 config, read into [`afkd_lang::PluginSchema`], the checker's schema interface.
//!
//! A proto 2 manifest keeps the proto 1 header (`name`, `version`, `proto`, `shape`,
//! `source`, `exec`, `build`), which [`crate::plugins`] reads, and replaces the untyped
//! `[[trigger]]`/`[[worker]]`/`[[command]]` lists with typed tables, read here:
//!
//! - `[[kind]]`: `name`, `role` (`trigger` or `worker`), `main = true` on at most one kind,
//!   and `claims = true` on a trigger that takes one item per run (afkd's claim keys and
//!   `session per_claim` apply). Its `[[kind.setting]]` tables are typed settings; its
//!   `[[kind.hook]]` tables (triggers only) are code slots, `when = "pre"` or `"post"` the
//!   run; its `[[kind.reply]]` tables (workers only) are reply fields. A trigger's `on_run`
//!   and hooks are passed the run, a claiming one's the claimed item too, and a post-run
//!   hook's the outcome (lang-v2 §12.6). Until manifests declare handle types, the item
//!   is the provisional handle `<leaf>.Item`.
//! - `[[action]]` with typed `[[action.param]]`s, each returning `afkd.Result`; `[[value]]`
//!   with a `type`; `[[withable]]` with params like an action, each returning `afkd.Scope`.
//! - `[config]` with `[[config.setting]]`s: a companion's config file schema.
//!
//! A setting is `name`, `type`, and optionally `values` (enum only), `jitter` (duration
//! only), `required` and `default` (never both). A param takes the same keys but `jitter`,
//! plus `named_only`, §8.1's `~`. A `type` is `int`, `bool`, `string`, `duration`, `enum`,
//! `list[T]` (T a scalar or `enum`) or `map[T]` (T a scalar); a value's and a reply
//! field's `type` takes the same grammar without `enum`. A duration default is written as
//! a v2 duration literal in a string, `"30s"`.
//!
//! [`read`] also holds the rules that make a manifest one a v2 config can use. Discovery
//! runs it, and install validates a staged tree through discovery, so each rule is an
//! install refusal too:
//! - the plugin's leaf is an identifier, not `_` and not a reserved word (§16.2);
//! - every declared name is an identifier, not `_` and not a keyword, which the lexer would
//!   read as the keyword, so no config could spell it; a param name is no reserved word at
//!   all (§2.5);
//! - at most one kind is main (§16.3);
//! - a trigger kind declares no reserved service key (§12.1) as a setting or hook;
//! - a plugin's kinds, actions, values and withables share one namespace (§16.3): a
//!   withable is used as `with leaf.name(…)` and an action as `leaf.name(…)`, so the two
//!   read alike.
//!
//! It names no tracker: a plugin's vocabulary is its manifest's.

use std::collections::BTreeMap;

use serde::Deserialize;

use afkd_lang::schema::{self, CallSchema, Key, KindSchema, MapKeys, ParamSchema, SlotSig, Timing};
use afkd_lang::types::Type;
use afkd_lang::{Keyword, PluginSchema, Schema, TokenKind, Value, ValueType};

use crate::plugins::Shape;

/// The v2 tables of a manifest, read from the same text as its header. Unknown fields are
/// tolerated, as in the header's `Manifest`: the proto 1 tables are refused by the caller,
/// by name.
#[derive(Debug, Deserialize)]
struct ManifestV2 {
    #[serde(default)]
    kind: Vec<KindDecl>,
    #[serde(default)]
    action: Vec<CallDecl>,
    #[serde(default)]
    value: Vec<TypedDecl>,
    #[serde(default)]
    withable: Vec<CallDecl>,
    #[serde(default)]
    config: Option<ConfigDecl>,
}

/// One `[[kind]]` table.
#[derive(Debug, Deserialize)]
struct KindDecl {
    name: String,
    /// `trigger` or `worker`.
    role: String,
    /// Written as the bare leaf (§16.3).
    #[serde(default)]
    main: bool,
    #[serde(default)]
    claims: bool,
    #[serde(default)]
    setting: Vec<SettingDecl>,
    #[serde(default)]
    hook: Vec<HookDecl>,
    #[serde(default)]
    reply: Vec<TypedDecl>,
}

/// One `[[kind.setting]]`, `[[config.setting]]` or `[[action.param]]` table: `jitter` is a
/// setting's, `named_only` a param's.
#[derive(Debug, Deserialize)]
struct SettingDecl {
    name: String,
    #[serde(rename = "type")]
    ty: String,
    #[serde(default)]
    values: Option<Vec<String>>,
    #[serde(default)]
    jitter: bool,
    #[serde(default)]
    required: bool,
    #[serde(default)]
    default: Option<toml::Value>,
    #[serde(default)]
    named_only: bool,
}

/// One `[[kind.hook]]` table: a code slot of the kind's services.
#[derive(Debug, Deserialize)]
struct HookDecl {
    name: String,
    /// `pre` or `post` the run.
    when: String,
}

/// One `[[value]]` or `[[kind.reply]]` table: a name and its type.
#[derive(Debug, Deserialize)]
struct TypedDecl {
    name: String,
    #[serde(rename = "type")]
    ty: String,
}

/// One `[[action]]` or `[[withable]]` table.
#[derive(Debug, Deserialize)]
struct CallDecl {
    name: String,
    #[serde(default)]
    param: Vec<SettingDecl>,
}

/// The `[config]` table.
#[derive(Debug, Deserialize)]
struct ConfigDecl {
    #[serde(default)]
    setting: Vec<SettingDecl>,
}

/// A proto 2 manifest, read.
#[derive(Debug)]
pub(crate) struct V2 {
    /// What a v2 config's checker reads.
    pub(crate) schema: PluginSchema,
    /// What `afkd plugins` lists, each worded as a config writes it: `service kanban`,
    /// `agent kanban.fast`, `action kanban.move_to`.
    pub(crate) listing: Vec<String>,
    /// A companion's `[config]` as the v1 `plugin NAME { … }` block's vocabulary, so a v1
    /// config still runs a proto 2 companion.
    pub(crate) config_vocab: Option<ConfigVocab>,
}

/// A companion's typed `[config]` folded into the four v1 vocabulary lists.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ConfigVocab {
    pub(crate) settings: Vec<String>,
    pub(crate) required: Vec<String>,
    /// The `list[…]`-typed settings.
    pub(crate) repeatable: Vec<String>,
    /// The `duration`-typed settings.
    pub(crate) durations: Vec<String>,
}

/// A worker reply's core fields, which every kind has (§9.3).
const CORE_REPLY: [&str; 4] = ["ok", "text", "duration", "error"];

/// The `type` spellings, for the fault naming them.
const TYPES: &str = "int, bool, string, duration, enum, list[T] or map[T]";

/// Read the v2 tables of the manifest `text` of plugin `install` (`@scope/leaf`), whose
/// header declares `shape`, or return the one-line problem that refuses it.
pub(crate) fn read(text: &str, install: &str, shape: Shape) -> Result<V2, String> {
    let manifest: ManifestV2 =
        toml::from_str(text).map_err(|err| crate::plugins::one_line(&err.to_string()))?;

    let provides = !manifest.kind.is_empty()
        || !manifest.action.is_empty()
        || !manifest.value.is_empty()
        || !manifest.withable.is_empty();
    if provides && shape != Shape::Provider {
        return Err(format!(
            "declares kinds, actions, values or withables, but its shape is `{shape}`; only a \
             `provider` provides them"
        ));
    }
    if manifest.config.is_some() && shape != Shape::Companion {
        return Err(format!(
            "declares a `[config]` table, but its shape is `{shape}`; only a `companion` has \
             a config file"
        ));
    }

    let leaf = install.rsplit('/').next().unwrap_or(install);
    if leaf == "_" {
        return Err(
            "has the leaf `_`, the discard name; a config names a proto 2 plugin by its leaf"
                .to_string(),
        );
    }
    if !afkd_lang::is_identifier(leaf) {
        return Err(format!(
            "has the leaf `{leaf}`, which is not an identifier; a config names a proto 2 \
             plugin by its leaf, so it matches [A-Za-z_][A-Za-z0-9_]*"
        ));
    }
    if afkd_lang::is_reserved_word(leaf) {
        return Err(format!(
            "has the leaf `{leaf}`, which is a reserved word; a config names a proto 2 \
             plugin by its leaf, so it cannot be one"
        ));
    }

    let mut schema = PluginSchema::default();
    let mut listing = Vec::new();
    // Every name in the plugin's one namespace, with what declared it.
    let mut names: BTreeMap<String, &'static str> = BTreeMap::new();

    let mut mains = manifest.kind.iter().filter(|kind| kind.main);
    if let (Some(first), Some(second)) = (mains.next(), mains.next()) {
        return Err(format!(
            "marks both kind `{}` and kind `{}` main; a plugin has at most one main kind",
            first.name, second.name
        ));
    }
    for decl in &manifest.kind {
        declared("kind", &decl.name, "")?;
        claim(&mut names, &decl.name, "kind")?;
        let (kind, worker) = read_kind(decl, install)?;
        if decl.main {
            schema.main = Some(decl.name.clone());
        }
        let written = match decl.main {
            true => leaf.to_string(),
            false => format!("{leaf}.{}", decl.name),
        };
        let role = match worker {
            true => {
                schema.workers.insert(decl.name.clone(), kind);
                "agent"
            }
            false => {
                schema.triggers.insert(decl.name.clone(), kind);
                "service"
            }
        };
        listing.push(format!("{role} {written}"));
    }
    for decl in &manifest.action {
        declared("action", &decl.name, "")?;
        claim(&mut names, &decl.name, "action")?;
        let call = read_call(decl, "action")?;
        schema.actions.insert(decl.name.clone(), call);
        listing.push(format!("action {leaf}.{}", decl.name));
    }
    for decl in &manifest.value {
        declared("value", &decl.name, "")?;
        claim(&mut names, &decl.name, "value")?;
        let ty = value_type(&decl.ty, None, false)
            .map_err(|problem| format!("declares value `{}` with {problem}", decl.name))?;
        schema.values.insert(decl.name.clone(), ty);
        listing.push(format!("value {leaf}.{}", decl.name));
    }
    for decl in &manifest.withable {
        declared("withable", &decl.name, "")?;
        claim(&mut names, &decl.name, "withable")?;
        let call = read_call(decl, "withable")?;
        schema.withables.insert(decl.name.clone(), call);
        listing.push(format!("withable {leaf}.{}", decl.name));
    }

    let config_vocab = match &manifest.config {
        Some(config) => {
            let mut keys = Vec::with_capacity(config.setting.len());
            let mut vocab = ConfigVocab::default();
            for decl in &config.setting {
                let key = read_setting(decl, "config setting", "")?;
                if keys.iter().any(|k: &Key| k.name == key.name) {
                    return Err(format!("declares config setting `{}` twice", key.name));
                }
                vocab.settings.push(key.name.clone());
                if key.required {
                    vocab.required.push(key.name.clone());
                }
                match key.ty {
                    ValueType::List(_) => vocab.repeatable.push(key.name.clone()),
                    ValueType::Duration => vocab.durations.push(key.name.clone()),
                    _ => {}
                }
                keys.push(key);
            }
            schema.config = Some(Schema::new(keys));
            Some(vocab)
        }
        // A companion without `[config]` takes an empty v1 block, as under proto 1.
        None if shape == Shape::Companion => Some(ConfigVocab::default()),
        None => None,
    };

    Ok(V2 {
        schema,
        listing,
        config_vocab,
    })
}

/// Holds `name` against the rules every declared name follows: an identifier, not `_`, and
/// not a keyword the lexer would read as one. `owner` is `" on kind `card`"` or empty.
fn declared(what: &str, name: &str, owner: &str) -> Result<(), String> {
    if name == "_" {
        return Err(format!(
            "declares {what} `_`{owner}, the discard name; it cannot name a plugin's {what}"
        ));
    }
    if !afkd_lang::is_identifier(name) {
        return Err(format!(
            "declares {what} `{name}`{owner}, which is not an identifier \
             ([A-Za-z_][A-Za-z0-9_]*)"
        ));
    }
    if Keyword::from_word(name).is_some() {
        return Err(format!(
            "declares {what} `{name}`{owner}, which is a keyword; a keyword cannot name a \
             plugin's {what}"
        ));
    }
    Ok(())
}

/// Enters `name`, declared as `what`, into the plugin's one namespace.
fn claim(
    names: &mut BTreeMap<String, &'static str>,
    name: &str,
    what: &'static str,
) -> Result<(), String> {
    let article = |what: &str| match what.starts_with(['a', 'e', 'i', 'o', 'u']) {
        true => format!("an {what}"),
        false => format!("a {what}"),
    };
    match names.insert(name.to_string(), what) {
        None => Ok(()),
        Some(other) if other == what => Err(format!("declares {what} `{name}` twice")),
        Some(other) => Err(format!(
            "declares `{name}` as both {} and {}; a plugin's kinds, actions, values and \
             withables share one namespace",
            article(other),
            article(what)
        )),
    }
}

/// One `[[kind]]`'s schema, and whether it is a worker.
fn read_kind(decl: &KindDecl, install: &str) -> Result<(KindSchema, bool), String> {
    let name = &decl.name;
    let owner = format!(" on kind `{name}`");
    let worker = match decl.role.as_str() {
        "trigger" => false,
        "worker" => true,
        other => {
            return Err(format!(
                "declares kind `{name}` with role `{other}`; a kind's role is `trigger` or \
                 `worker`"
            ))
        }
    };
    if worker && decl.claims {
        return Err(format!(
            "declares worker kind `{name}` with `claims`; only a trigger kind claims work"
        ));
    }
    if worker && !decl.hook.is_empty() {
        return Err(format!(
            "declares a hook on worker kind `{name}`; only a trigger kind has hooks"
        ));
    }
    if !worker && !decl.reply.is_empty() {
        return Err(format!(
            "declares a reply field on trigger kind `{name}`; only a worker kind replies"
        ));
    }

    // The item a claiming trigger's slots are passed: a provisional handle type until
    // manifests declare theirs (lang-v2 §12.6).
    let item = (!worker && decl.claims).then(|| Type::Handle {
        install: install.to_string(),
        name: "Item".to_string(),
    });
    let reserved = schema::service_reserved();
    let service_key = |key: &str| -> Result<(), String> {
        match !worker && reserved.key(key).is_some() {
            true => Err(format!(
                "declares `{key}`{owner}, a key every service has (lang-v2 §12.1); a trigger \
                 kind cannot redeclare it"
            )),
            false => Ok(()),
        }
    };
    let mut keys: Vec<Key> = Vec::with_capacity(decl.setting.len() + decl.hook.len());
    let mut take = |key: Key| -> Result<(), String> {
        if keys.iter().any(|k| k.name == key.name) {
            return Err(format!("declares `{}`{owner} twice", key.name));
        }
        keys.push(key);
        Ok(())
    };
    for setting in &decl.setting {
        let key = read_setting(setting, "setting", &owner)?;
        if key.name.starts_with("on_") {
            return Err(format!(
                "declares setting `{}`{owner}, which starts `on_`; a name starting `on_` is a \
                 hook, declared as `[[kind.hook]]`",
                key.name
            ));
        }
        service_key(&key.name)?;
        take(key)?;
    }
    for hook in &decl.hook {
        declared("hook", &hook.name, &owner)?;
        if !hook.name.starts_with("on_") {
            return Err(format!(
                "declares hook `{}`{owner}, which does not start `on_`; every hook does",
                hook.name
            ));
        }
        let timing = match hook.when.as_str() {
            "pre" => Timing::PreRun,
            "post" => Timing::PostRun,
            other => {
                return Err(format!(
                    "declares hook `{}`{owner} with `when = \"{other}\"`; a hook runs \
                     `\"pre\"` or `\"post\"` the run",
                    hook.name
                ))
            }
        };
        service_key(&hook.name)?;
        let params = schema::hook_params(timing, item.clone());
        take(Key::new(
            &hook.name,
            ValueType::Slot(SlotSig::new(timing, params)),
        ))?;
    }
    let mut reply = BTreeMap::new();
    for field in &decl.reply {
        declared("reply field", &field.name, &owner)?;
        if CORE_REPLY.contains(&field.name.as_str()) {
            return Err(format!(
                "declares reply field `{}`{owner}, which every reply has; a worker kind \
                 declares only the fields beyond {}",
                field.name,
                CORE_REPLY.join(", ")
            ));
        }
        let ty = value_type(&field.ty, None, false).map_err(|problem| {
            format!(
                "declares reply field `{}`{owner} with {problem}",
                field.name
            )
        })?;
        if reply.insert(field.name.clone(), ty).is_some() {
            return Err(format!(
                "declares reply field `{}`{owner} twice",
                field.name
            ));
        }
    }
    Ok((
        KindSchema {
            settings: Schema::new(keys),
            on_run: match worker {
                true => Vec::new(),
                false => schema::run_params(item),
            },
            claims: decl.claims,
            reply,
        },
        worker,
    ))
}

/// One `[[action]]`'s or `[[withable]]`'s parameters, held to §8.1's order: required
/// positionals, then defaulted ones, then the named-only ones.
fn read_call(decl: &CallDecl, what: &str) -> Result<CallSchema, String> {
    let owner = format!(" on {what} `{}`", decl.name);
    let mut params: Vec<ParamSchema> = Vec::with_capacity(decl.param.len());
    for param in &decl.param {
        declared("parameter", &param.name, &owner)?;
        if afkd_lang::is_reserved_word(&param.name) {
            return Err(format!(
                "declares parameter `{}`{owner}, which is a reserved word; a parameter \
                 cannot use one",
                param.name
            ));
        }
        if param.jitter {
            return Err(format!(
                "declares parameter `{}`{owner} with `jitter`; only a setting takes a \
                 jitter range",
                param.name
            ));
        }
        if params.iter().any(|p| p.name == param.name) {
            return Err(format!("declares parameter `{}`{owner} twice", param.name));
        }
        let key = typed(param).map_err(|problem| {
            format!("declares parameter `{}`{owner} with {problem}", param.name)
        })?;
        if !param.named_only {
            if !key.required && key.default.is_none() {
                return Err(format!(
                    "declares positional parameter `{}`{owner} with neither `required` nor a \
                     `default`; only a named-only parameter may be optional",
                    param.name
                ));
            }
            if let Some(named) = params.iter().find(|p| p.named_only) {
                return Err(format!(
                    "declares positional parameter `{}`{owner} after named-only parameter \
                     `{}`; named-only parameters come last",
                    param.name, named.name
                ));
            }
            if key.required {
                if let Some(defaulted) = params.iter().find(|p| p.default.is_some()) {
                    return Err(format!(
                        "declares required parameter `{}`{owner} after defaulted parameter \
                         `{}`; required positionals come first",
                        param.name, defaulted.name
                    ));
                }
            }
        }
        params.push(ParamSchema {
            name: key.name,
            ty: key.ty,
            named_only: param.named_only,
            required: key.required,
            default: key.default,
        });
    }
    Ok(CallSchema { params })
}

/// One `[[kind.setting]]` or `[[config.setting]]` as a [`Key`]. `what` and `owner` name it
/// in a fault.
fn read_setting(decl: &SettingDecl, what: &str, owner: &str) -> Result<Key, String> {
    declared(what, &decl.name, owner)?;
    let key = typed(decl)
        .map_err(|problem| format!("declares {what} `{}`{owner} with {problem}", decl.name))?;
    if decl.named_only {
        return Err(format!(
            "declares {what} `{}`{owner} with `named_only`; only a parameter is named-only",
            decl.name
        ));
    }
    if decl.jitter {
        if key.ty != ValueType::Duration {
            return Err(format!(
                "declares {what} `{}`{owner} with `jitter`, but its type is not `duration`",
                decl.name
            ));
        }
        return Ok(key.jitter());
    }
    Ok(key)
}

/// A setting's or param's type, `required` and `default` as a [`Key`], or the clause its
/// caller hangs off `declares … with`.
fn typed(decl: &SettingDecl) -> Result<Key, String> {
    let ty = value_type(&decl.ty, decl.values.as_deref(), true)?;
    let mut key = Key::new(&decl.name, ty);
    match (&decl.default, decl.required) {
        (Some(_), true) => {
            return Err("both `required` and a `default`; a required key has no default".into())
        }
        (Some(default), false) => {
            let value = default_value(default, &key.ty)
                .ok_or_else(|| format!("a `default` that is not of type `{}`", decl.ty))?;
            key = key.default(value);
        }
        (None, true) => key = key.required(),
        (None, false) => {}
    }
    Ok(key)
}

/// The [`ValueType`] `ty` spells, with the enum words `values`. `enum` is allowed where
/// `enums` is, as a type or a `list[…]`'s item.
fn value_type(ty: &str, values: Option<&[String]>, enums: bool) -> Result<ValueType, String> {
    let (outer, inner) = match ty.strip_suffix(']').and_then(|t| t.split_once('[')) {
        Some((outer, inner)) => (outer, Some(inner)),
        None => (ty, None),
    };
    let scalar = |word: &str| -> Option<ValueType> {
        Some(match word {
            "int" => ValueType::Int {
                min: i64::MIN,
                max: i64::MAX,
            },
            "bool" => ValueType::Bool,
            "string" => ValueType::string(),
            "duration" => ValueType::Duration,
            _ => return None,
        })
    };
    let unknown = || {
        let takes = match enums {
            true => TYPES.to_string(),
            false => TYPES.replace(", enum", ""),
        };
        format!("type `{ty}`; a type is {takes}")
    };
    let enum_of = |values: Option<&[String]>| -> Result<ValueType, String> {
        let words = values.unwrap_or_default();
        if words.is_empty() {
            return Err(format!(
                "type `{ty}` and no `values`; an enum lists its words"
            ));
        }
        for (i, word) in words.iter().enumerate() {
            if !afkd_lang::is_identifier(word) {
                return Err(format!(
                    "enum word `{word}`, which is not an identifier; a config writes it bare"
                ));
            }
            if words[..i].contains(word) {
                return Err(format!("enum word `{word}` listed twice"));
            }
        }
        Ok(ValueType::Enum(words.to_vec()))
    };
    let is_enum = outer == "enum" || (outer == "list" && inner == Some("enum"));
    if values.is_some() && !(enums && is_enum) {
        return Err(format!("`values`, but its type `{ty}` is not an enum"));
    }
    match (outer, inner) {
        ("enum", None) if enums => enum_of(values),
        ("list", Some("enum")) if enums => Ok(ValueType::list(enum_of(values)?)),
        ("list", Some(item)) => scalar(item).map(ValueType::list).ok_or_else(unknown),
        ("map", Some(item)) => scalar(item)
            .map(|item| ValueType::Map(Box::new(item), MapKeys::Any))
            .ok_or_else(unknown),
        (word, None) => scalar(word).ok_or_else(unknown),
        _ => Err(unknown()),
    }
}

/// `default` as a value of `ty`, if it is one. A duration is a v2 duration literal in a
/// string (`"90s"`), with no jitter range; an enum default is its word.
fn default_value(default: &toml::Value, ty: &ValueType) -> Option<Value> {
    Some(match (ty, default) {
        (ValueType::Int { .. }, toml::Value::Integer(n)) => Value::Int(*n),
        (ValueType::Bool, toml::Value::Boolean(b)) => Value::Bool(*b),
        (ValueType::Str(_), toml::Value::String(s)) => Value::Str(s.clone()),
        (ValueType::Duration, toml::Value::String(s)) => Value::Duration(duration_ms(s)?),
        (ValueType::Enum(words), toml::Value::String(s)) if words.contains(s) => {
            Value::Str(s.clone())
        }
        (ValueType::List(item), toml::Value::Array(items)) => Value::List(
            items
                .iter()
                .map(|v| default_value(v, item))
                .collect::<Option<_>>()?,
        ),
        (ValueType::Map(item, _), toml::Value::Table(entries)) => Value::Map(
            entries
                .iter()
                .map(|(k, v)| Some((k.clone(), default_value(v, item)?)))
                .collect::<Option<_>>()?,
        ),
        _ => return None,
    })
}

/// `text` as one v2 duration literal, in milliseconds, read by the language's own lexer.
fn duration_ms(text: &str) -> Option<i64> {
    let lexed = afkd_lang::lex(text);
    match (lexed.diagnostics.is_empty(), lexed.tokens.as_slice()) {
        (true, [one, eof]) if eof.kind == TokenKind::Eof => match one.kind {
            TokenKind::Duration { value, unit } => {
                i64::try_from(value.checked_mul(unit.millis())?).ok()
            }
            _ => None,
        },
        _ => None,
    }
}

/// A realistic proto 2 provider manifest declaring `name`: [`tests::KANBAN`]'s tables under
/// a provider header, shared by the tests of discovery, install and the v2 config load so
/// they all read the one plugin.
#[cfg(test)]
pub(crate) fn kanban_fixture(name: &str) -> String {
    format!(
        "name = \"{name}\"\nversion = \"0.1.0\"\nproto = 2\nshape = \"provider\"\n\
         source = \"https://example.com/afkd-kanban\"\nexec = \"afkd-kanban\"\n{}",
        tests::KANBAN
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The header every fixture shares; `read` sees only the tables after it.
    const HEADER: &str = "name = \"@acme/kanban\"\nversion = \"0.1.0\"\nproto = 2\n\
                          shape = \"provider\"\nsource = \"https://example.com/afkd-kanban\"\n\
                          exec = \"afkd-kanban\"\n";

    /// A realistic provider: a claiming main trigger with typed settings of every shape (a
    /// wide-glyph default among them) and hooks either side of the run, a second trigger, a
    /// worker with reply fields, an action with positional and named-only params, a value
    /// and a withable.
    pub(super) const KANBAN: &str = r#"
[[kind]]
name = "card"
role = "trigger"
main = true
claims = true

  [[kind.setting]]
  name = "board"
  type = "string"
  required = true

  [[kind.setting]]
  name = "discuss_with"
  type = "enum"
  values = ["owner", "anyone"]
  default = "owner"

  [[kind.setting]]
  name = "min_age"
  type = "duration"
  jitter = true
  default = "90m"

  [[kind.setting]]
  name = "settle"
  type = "duration"
  default = "30s"

  [[kind.setting]]
  name = "review_list"
  type = "string"
  default = "Revue — 監視 ✓"

  [[kind.setting]]
  name = "labels"
  type = "list[enum]"
  values = ["bug", "chore"]
  default = ["bug"]

  [[kind.setting]]
  name = "limits"
  type = "map[int]"
  default = { open = 3, "in review" = 1 }

  [[kind.hook]]
  name = "on_claim"
  when = "pre"

  [[kind.hook]]
  name = "on_done"
  when = "post"

  [[kind.hook]]
  name = "on_park"
  when = "post"

  [[kind.hook]]
  name = "on_fail"
  when = "post"

[[kind]]
name = "pr"
role = "trigger"
claims = true

  [[kind.setting]]
  name = "repo"
  type = "string"
  required = true

  [[kind.hook]]
  name = "on_merged"
  when = "post"

[[kind]]
name = "fast"
role = "worker"

  [[kind.setting]]
  name = "tier"
  type = "enum"
  values = ["small", "large"]

  [[kind.reply]]
  name = "tokens"
  type = "int"

  [[kind.reply]]
  name = "labels"
  type = "list[string]"

[[action]]
name = "move_to"

  [[action.param]]
  name = "list"
  type = "string"
  required = true

  [[action.param]]
  name = "at"
  type = "enum"
  values = ["top", "bottom"]
  named_only = true
  default = "top"

  [[action.param]]
  name = "note"
  type = "string"
  named_only = true

[[value]]
name = "me"
type = "string"

[[withable]]
name = "lock"

  [[withable.param]]
  name = "card"
  type = "string"
  required = true

  [[withable.param]]
  name = "ttl"
  type = "duration"
  named_only = true
  default = "5m"
"#;

    fn kanban() -> V2 {
        read(
            &kanban_fixture("@acme/kanban"),
            "@acme/kanban",
            Shape::Provider,
        )
        .unwrap_or_else(|problem| panic!("the kanban manifest reads: {problem}"))
    }

    /// The problem `read` refuses `tables` with, under the provider header.
    fn problem(tables: &str) -> String {
        problem_as(tables, "@acme/kanban", Shape::Provider)
    }

    fn problem_as(tables: &str, install: &str, shape: Shape) -> String {
        match read(&format!("{HEADER}{tables}"), install, shape) {
            Ok(read) => panic!("{tables} was accepted: {:?}", read.schema),
            Err(problem) => problem,
        }
    }

    /// `[[kind]]` `name` of `role` holding `body`.
    fn kind(name: &str, role: &str, body: &str) -> String {
        format!("[[kind]]\nname = \"{name}\"\nrole = \"{role}\"\n{body}")
    }

    /// A `[[kind.setting]]` table of `name` with `rest`.
    fn setting(name: &str, rest: &str) -> String {
        format!("[[kind.setting]]\nname = \"{name}\"\n{rest}\n")
    }

    fn param(name: &str, rest: &str) -> String {
        format!("[[action.param]]\nname = \"{name}\"\n{rest}\n")
    }

    fn action(name: &str, params: &str) -> String {
        format!("[[action]]\nname = \"{name}\"\n{params}")
    }

    fn param_schema(
        name: &str,
        ty: ValueType,
        named_only: bool,
        required: bool,
        default: Option<Value>,
    ) -> ParamSchema {
        ParamSchema {
            name: name.into(),
            ty,
            named_only,
            required,
            default,
        }
    }

    #[test]
    fn a_provider_manifest_reads_into_its_schema() {
        let int = || ValueType::Int {
            min: i64::MIN,
            max: i64::MAX,
        };
        // A claiming trigger's slots are passed the run and its provisional item handle,
        // and a post-run hook the outcome too.
        let item = || {
            Some(Type::Handle {
                install: "@acme/kanban".into(),
                name: "Item".into(),
            })
        };
        let hook =
            |timing| ValueType::Slot(SlotSig::new(timing, schema::hook_params(timing, item())));
        let card = KindSchema {
            settings: Schema::new(vec![
                Key::new("board", ValueType::string()).required(),
                Key::new("discuss_with", ValueType::words(&["owner", "anyone"]))
                    .default(Value::Str("owner".into())),
                Key::new("min_age", ValueType::Duration)
                    .jitter()
                    .default(Value::Duration(90 * 60_000)),
                Key::new("settle", ValueType::Duration).default(Value::Duration(30_000)),
                Key::new("review_list", ValueType::string())
                    .default(Value::Str("Revue — 監視 ✓".into())),
                Key::new(
                    "labels",
                    ValueType::list(ValueType::words(&["bug", "chore"])),
                )
                .default(Value::List(vec![Value::Str("bug".into())])),
                Key::new("limits", ValueType::Map(Box::new(int()), MapKeys::Any)).default(
                    Value::Map(BTreeMap::from([
                        ("in review".into(), Value::Int(1)),
                        ("open".into(), Value::Int(3)),
                    ])),
                ),
                Key::new("on_claim", hook(Timing::PreRun)),
                Key::new("on_done", hook(Timing::PostRun)),
                Key::new("on_park", hook(Timing::PostRun)),
                Key::new("on_fail", hook(Timing::PostRun)),
            ]),
            on_run: schema::run_params(item()),
            claims: true,
            reply: BTreeMap::new(),
        };
        let pr = KindSchema {
            settings: Schema::new(vec![
                Key::new("repo", ValueType::string()).required(),
                Key::new("on_merged", hook(Timing::PostRun)),
            ]),
            on_run: schema::run_params(item()),
            claims: true,
            reply: BTreeMap::new(),
        };
        let fast = KindSchema {
            settings: Schema::new(vec![Key::new(
                "tier",
                ValueType::words(&["small", "large"]),
            )]),
            on_run: Vec::new(),
            claims: false,
            reply: BTreeMap::from([
                ("labels".into(), ValueType::list(ValueType::string())),
                ("tokens".into(), int()),
            ]),
        };
        let expected = PluginSchema {
            main: Some("card".into()),
            triggers: BTreeMap::from([("card".into(), card), ("pr".into(), pr)]),
            workers: BTreeMap::from([("fast".into(), fast)]),
            config: None,
            actions: BTreeMap::from([(
                "move_to".into(),
                CallSchema {
                    params: vec![
                        param_schema("list", ValueType::string(), false, true, None),
                        param_schema(
                            "at",
                            ValueType::words(&["top", "bottom"]),
                            true,
                            false,
                            Some(Value::Str("top".into())),
                        ),
                        param_schema("note", ValueType::string(), true, false, None),
                    ],
                },
            )]),
            values: BTreeMap::from([("me".into(), ValueType::string())]),
            withables: BTreeMap::from([(
                "lock".into(),
                CallSchema {
                    params: vec![
                        param_schema("card", ValueType::string(), false, true, None),
                        param_schema(
                            "ttl",
                            ValueType::Duration,
                            true,
                            false,
                            Some(Value::Duration(5 * 60_000)),
                        ),
                    ],
                },
            )]),
        };
        let read = kanban();
        assert_eq!(read.schema, expected);
        assert_eq!(
            read.listing,
            [
                "service kanban",
                "service kanban.pr",
                "agent kanban.fast",
                "action kanban.move_to",
                "value kanban.me",
                "withable kanban.lock",
            ]
        );
        assert_eq!(read.config_vocab, None);
    }

    #[test]
    fn a_main_worker_is_listed_as_the_bare_leaf() {
        let read = read(
            &format!("{HEADER}{}", kind("fast", "worker", "main = true\n")),
            "@local/kanban",
            Shape::Provider,
        )
        .expect("a main worker reads");
        assert_eq!(read.schema.main.as_deref(), Some("fast"));
        assert_eq!(read.listing, ["agent kanban"]);
    }

    #[test]
    fn a_companion_config_is_typed_and_folds_into_the_v1_vocabulary() {
        let tables = "[config]\n\
            [[config.setting]]\nname = \"port\"\ntype = \"int\"\ndefault = 8770\n\
            [[config.setting]]\nname = \"token\"\ntype = \"string\"\nrequired = true\n\
            [[config.setting]]\nname = \"allow\"\ntype = \"list[string]\"\n\
            [[config.setting]]\nname = \"refresh\"\ntype = \"duration\"\ndefault = \"30s\"\n\
            [[config.setting]]\nname = \"env\"\ntype = \"map[string]\"\n";
        let read = read(
            &format!("{HEADER}{tables}"),
            "@examples/web_ui",
            Shape::Companion,
        )
        .expect("a companion config reads");
        let config = read.schema.config.expect("the config schema");
        assert_eq!(config.names(), ["port", "token", "allow", "refresh", "env"]);
        assert_eq!(
            config.key("refresh").and_then(|k| k.default.clone()),
            Some(Value::Duration(30_000))
        );
        assert_eq!(
            read.config_vocab,
            Some(ConfigVocab {
                settings: vec![
                    "port".into(),
                    "token".into(),
                    "allow".into(),
                    "refresh".into(),
                    "env".into()
                ],
                required: vec!["token".into()],
                repeatable: vec!["allow".into()],
                durations: vec!["refresh".into()],
            })
        );
        assert!(read.listing.is_empty());

        // A companion with no `[config]` takes an empty v1 block, and has no schema.
        let bare = super::read(HEADER, "@examples/web_ui", Shape::Companion).expect("reads");
        assert_eq!(bare.config_vocab, Some(ConfigVocab::default()));
        assert_eq!(bare.schema.config, None);
    }

    #[test]
    fn what_a_shape_may_declare_is_refused_otherwise() {
        assert_eq!(
            problem_as(
                &kind("card", "trigger", ""),
                "@acme/kanban",
                Shape::Companion
            ),
            "declares kinds, actions, values or withables, but its shape is `companion`; \
             only a `provider` provides them"
        );
        assert_eq!(
            problem_as(
                "[[value]]\nname = \"me\"\ntype = \"string\"\n",
                "@acme/kanban",
                Shape::ConfPack
            ),
            "declares kinds, actions, values or withables, but its shape is `conf-pack`; \
             only a `provider` provides them"
        );
        assert_eq!(
            problem("[config]\n"),
            "declares a `[config]` table, but its shape is `provider`; only a `companion` \
             has a config file"
        );
    }

    #[test]
    fn a_leaf_a_config_cannot_write_is_refused() {
        for (install, expected) in [
            (
                "@acme/kan-ban",
                "has the leaf `kan-ban`, which is not an identifier; a config names a proto 2 \
                 plugin by its leaf, so it matches [A-Za-z_][A-Za-z0-9_]*",
            ),
            (
                "@local/9lives",
                "has the leaf `9lives`, which is not an identifier; a config names a proto 2 \
                 plugin by its leaf, so it matches [A-Za-z_][A-Za-z0-9_]*",
            ),
            (
                "@acme/queue",
                "has the leaf `queue`, which is a reserved word; a config names a proto 2 \
                 plugin by its leaf, so it cannot be one",
            ),
            (
                "@acme/afkd",
                "has the leaf `afkd`, which is a reserved word; a config names a proto 2 \
                 plugin by its leaf, so it cannot be one",
            ),
            (
                "@acme/for",
                "has the leaf `for`, which is a reserved word; a config names a proto 2 \
                 plugin by its leaf, so it cannot be one",
            ),
            (
                "@acme/_",
                "has the leaf `_`, the discard name; a config names a proto 2 plugin by its \
                 leaf",
            ),
        ] {
            assert_eq!(
                problem_as("", install, Shape::Provider),
                expected,
                "{install}"
            );
        }
    }

    #[test]
    fn a_keyword_cannot_name_anything_a_config_would_spell() {
        let cases = [
            (
                kind("for", "trigger", ""),
                "declares kind `for`, which is a keyword; a keyword cannot name a plugin's kind",
            ),
            (
                action("return", ""),
                "declares action `return`, which is a keyword; a keyword cannot name a \
                 plugin's action",
            ),
            (
                "[[value]]\nname = \"true\"\ntype = \"bool\"\n".to_string(),
                "declares value `true`, which is a keyword; a keyword cannot name a plugin's \
                 value",
            ),
            (
                "[[withable]]\nname = \"with\"\n".to_string(),
                "declares withable `with`, which is a keyword; a keyword cannot name a \
                 plugin's withable",
            ),
            (
                kind("card", "trigger", &setting("if", "type = \"bool\"")),
                "declares setting `if` on kind `card`, which is a keyword; a keyword cannot \
                 name a plugin's setting",
            ),
            (
                kind(
                    "fast",
                    "worker",
                    "[[kind.reply]]\nname = \"in\"\ntype = \"string\"\n",
                ),
                "declares reply field `in` on kind `fast`, which is a keyword; a keyword \
                 cannot name a plugin's reply field",
            ),
            (
                action(
                    "move_to",
                    &param("to", "type = \"string\"\nnamed_only = true"),
                ),
                "declares parameter `to` on action `move_to`, which is a keyword; a keyword \
                 cannot name a plugin's parameter",
            ),
        ];
        for (tables, expected) in cases {
            assert_eq!(problem(&tables), expected, "{tables}");
        }
    }

    #[test]
    fn a_name_that_is_not_an_identifier_or_is_the_discard_is_refused() {
        assert_eq!(
            problem(&kind("card", "trigger", &setting("_", "type = \"string\""))),
            "declares setting `_` on kind `card`, the discard name; it cannot name a plugin's \
             setting"
        );
        assert_eq!(
            problem(&kind("pick-from", "trigger", "")),
            "declares kind `pick-from`, which is not an identifier ([A-Za-z_][A-Za-z0-9_]*)"
        );
        assert_eq!(
            problem(&action("move to", "")),
            "declares action `move to`, which is not an identifier ([A-Za-z_][A-Za-z0-9_]*)"
        );
    }

    #[test]
    fn a_parameter_cannot_use_any_reserved_word() {
        for word in ["env", "sandbox"] {
            assert_eq!(
                problem(&action(
                    "move_to",
                    &param(word, "type = \"string\"\nrequired = true")
                )),
                format!(
                    "declares parameter `{word}` on action `move_to`, which is a reserved \
                     word; a parameter cannot use one"
                )
            );
        }
    }

    #[test]
    fn a_setting_may_share_a_reserved_word_that_is_no_keyword() {
        // Settings get the keyword rule only: afkd's own schemas use `sandbox`/`env`/`queue`
        // keys, and a plugin's worker or companion may too. (A trigger kind may not, but for
        // §12.1's reason, pinned below.)
        let worker = kind(
            "fast",
            "worker",
            &["sandbox", "env", "queue"]
                .map(|name| setting(name, "type = \"string\""))
                .concat(),
        );
        let read = read(
            &format!("{HEADER}{worker}"),
            "@acme/kanban",
            Shape::Provider,
        )
        .expect("reserved-word settings on a worker read");
        assert_eq!(
            read.schema.workers["fast"].settings.names(),
            ["sandbox", "env", "queue"]
        );
        let config = "[config]\n[[config.setting]]\nname = \"env\"\ntype = \"string\"\n";
        assert!(super::read(&format!("{HEADER}{config}"), "@acme/web", Shape::Companion).is_ok());
    }

    #[test]
    fn a_trigger_kind_cannot_redeclare_a_service_key() {
        assert_eq!(
            problem(&kind(
                "card",
                "trigger",
                &setting("work_dir", "type = \"string\"")
            )),
            "declares `work_dir` on kind `card`, a key every service has (lang-v2 §12.1); a \
             trigger kind cannot redeclare it"
        );
        assert_eq!(
            problem(&kind(
                "card",
                "trigger",
                "[[kind.hook]]\nname = \"on_run\"\nwhen = \"pre\"\n"
            )),
            "declares `on_run` on kind `card`, a key every service has (lang-v2 §12.1); a \
             trigger kind cannot redeclare it"
        );
    }

    #[test]
    fn at_most_one_kind_is_main() {
        let two =
            kind("card", "trigger", "main = true\n") + &kind("fast", "worker", "main = true\n");
        assert_eq!(
            problem(&two),
            "marks both kind `card` and kind `fast` main; a plugin has at most one main kind"
        );
    }

    #[test]
    fn kinds_actions_values_and_withables_share_one_namespace() {
        let value = |name: &str| format!("[[value]]\nname = \"{name}\"\ntype = \"string\"\n");
        let withable = |name: &str| format!("[[withable]]\nname = \"{name}\"\n");
        let cases = [
            (
                kind("move_to", "trigger", "") + &action("move_to", ""),
                "declares `move_to` as both a kind and an action; a plugin's kinds, actions, \
                 values and withables share one namespace",
            ),
            (
                kind("me", "worker", "") + &value("me"),
                "declares `me` as both a kind and a value; a plugin's kinds, actions, values \
                 and withables share one namespace",
            ),
            (
                action("move_to", "") + &value("move_to"),
                "declares `move_to` as both an action and a value; a plugin's kinds, actions, \
                 values and withables share one namespace",
            ),
            (
                action("lock", "") + &withable("lock"),
                "declares `lock` as both an action and a withable; a plugin's kinds, actions, \
                 values and withables share one namespace",
            ),
            (
                kind("card", "trigger", "") + &kind("card", "worker", ""),
                "declares kind `card` twice",
            ),
        ];
        for (tables, expected) in cases {
            assert_eq!(problem(&tables), expected, "{tables}");
        }
    }

    #[test]
    fn a_kind_is_held_to_its_role() {
        let cases = [
            (
                kind("card", "tracker", ""),
                "declares kind `card` with role `tracker`; a kind's role is `trigger` or \
                 `worker`",
            ),
            (
                kind("fast", "worker", "claims = true\n"),
                "declares worker kind `fast` with `claims`; only a trigger kind claims work",
            ),
            (
                kind(
                    "fast",
                    "worker",
                    "[[kind.hook]]\nname = \"on_done\"\nwhen = \"post\"\n",
                ),
                "declares a hook on worker kind `fast`; only a trigger kind has hooks",
            ),
            (
                kind(
                    "card",
                    "trigger",
                    "[[kind.reply]]\nname = \"tokens\"\ntype = \"int\"\n",
                ),
                "declares a reply field on trigger kind `card`; only a worker kind replies",
            ),
            (
                kind(
                    "fast",
                    "worker",
                    "[[kind.reply]]\nname = \"text\"\ntype = \"string\"\n",
                ),
                "declares reply field `text` on kind `fast`, which every reply has; a worker \
                 kind declares only the fields beyond ok, text, duration, error",
            ),
        ];
        for (tables, expected) in cases {
            assert_eq!(problem(&tables), expected, "{tables}");
        }
    }

    #[test]
    fn hooks_start_on_and_run_pre_or_post() {
        let hook = |name: &str, when: &str| {
            kind(
                "card",
                "trigger",
                &format!("[[kind.hook]]\nname = \"{name}\"\nwhen = \"{when}\"\n"),
            )
        };
        assert_eq!(
            problem(&hook("claimed", "pre")),
            "declares hook `claimed` on kind `card`, which does not start `on_`; every hook \
             does"
        );
        assert_eq!(
            problem(&hook("on_claim", "during")),
            "declares hook `on_claim` on kind `card` with `when = \"during\"`; a hook runs \
             `\"pre\"` or `\"post\"` the run"
        );
        assert_eq!(
            problem(&kind(
                "card",
                "trigger",
                &setting("on_claim", "type = \"string\"")
            )),
            "declares setting `on_claim` on kind `card`, which starts `on_`; a name starting \
             `on_` is a hook, declared as `[[kind.hook]]`"
        );
        let twice = kind(
            "card",
            "trigger",
            &(setting("board", "type = \"string\"")
                + "[[kind.hook]]\nname = \"on_done\"\nwhen = \"post\"\n"
                + "[[kind.hook]]\nname = \"on_done\"\nwhen = \"pre\"\n"),
        );
        assert_eq!(problem(&twice), "declares `on_done` on kind `card` twice");
        let twice = kind(
            "card",
            "trigger",
            &(setting("board", "type = \"string\"") + &setting("board", "type = \"int\"")),
        );
        assert_eq!(problem(&twice), "declares `board` on kind `card` twice");
    }

    #[test]
    fn a_setting_is_typed_and_its_default_fits() {
        let on_card = |rest: &str| problem(&kind("card", "trigger", &setting("pick_from", rest)));
        let cases = [
            (
                "type = \"text\"",
                "declares setting `pick_from` on kind `card` with type `text`; a type is int, \
                 bool, string, duration, enum, list[T] or map[T]",
            ),
            (
                "type = \"map[enum]\"\nvalues = [\"a\"]",
                "declares setting `pick_from` on kind `card` with `values`, but its type \
                 `map[enum]` is not an enum",
            ),
            (
                "type = \"list[list[int]]\"",
                "declares setting `pick_from` on kind `card` with type `list[list[int]]`; a \
                 type is int, bool, string, duration, enum, list[T] or map[T]",
            ),
            (
                "type = \"enum\"",
                "declares setting `pick_from` on kind `card` with type `enum` and no \
                 `values`; an enum lists its words",
            ),
            (
                "type = \"enum\"\nvalues = []",
                "declares setting `pick_from` on kind `card` with type `enum` and no \
                 `values`; an enum lists its words",
            ),
            (
                "type = \"enum\"\nvalues = [\"To Do\"]",
                "declares setting `pick_from` on kind `card` with enum word `To Do`, which is \
                 not an identifier; a config writes it bare",
            ),
            (
                "type = \"enum\"\nvalues = [\"top\", \"top\"]",
                "declares setting `pick_from` on kind `card` with enum word `top` listed twice",
            ),
            (
                "type = \"string\"\nvalues = [\"top\"]",
                "declares setting `pick_from` on kind `card` with `values`, but its type \
                 `string` is not an enum",
            ),
            (
                "type = \"string\"\njitter = true",
                "declares setting `pick_from` on kind `card` with `jitter`, but its type is \
                 not `duration`",
            ),
            (
                "type = \"string\"\nrequired = true\ndefault = \"Backlog\"",
                "declares setting `pick_from` on kind `card` with both `required` and a \
                 `default`; a required key has no default",
            ),
            (
                "type = \"int\"\ndefault = \"3\"",
                "declares setting `pick_from` on kind `card` with a `default` that is not of \
                 type `int`",
            ),
            (
                "type = \"duration\"\ndefault = \"90\"",
                "declares setting `pick_from` on kind `card` with a `default` that is not of \
                 type `duration`",
            ),
            (
                "type = \"duration\"\ndefault = \"1m to 3m\"",
                "declares setting `pick_from` on kind `card` with a `default` that is not of \
                 type `duration`",
            ),
            (
                "type = \"enum\"\nvalues = [\"top\"]\ndefault = \"bottom\"",
                "declares setting `pick_from` on kind `card` with a `default` that is not of \
                 type `enum`",
            ),
            (
                "type = \"list[int]\"\ndefault = [1, \"2\"]",
                "declares setting `pick_from` on kind `card` with a `default` that is not of \
                 type `list[int]`",
            ),
            (
                "type = \"string\"\nnamed_only = true",
                "declares setting `pick_from` on kind `card` with `named_only`; only a \
                 parameter is named-only",
            ),
        ];
        for (rest, expected) in cases {
            assert_eq!(on_card(rest), expected, "{rest}");
        }
        // A value's and a reply field's type has no `enum`.
        assert_eq!(
            problem("[[value]]\nname = \"me\"\ntype = \"enum\"\n"),
            "declares value `me` with type `enum`; a type is int, bool, string, duration, \
             list[T] or map[T]"
        );
    }

    #[test]
    fn parameters_follow_the_proc_order() {
        let cases = [
            (
                param("at", "type = \"string\"\nnamed_only = true")
                    + &param("list", "type = \"string\"\nrequired = true"),
                "declares positional parameter `list` on action `move_to` after named-only \
                 parameter `at`; named-only parameters come last",
            ),
            (
                param("at", "type = \"string\"\ndefault = \"top\"")
                    + &param("list", "type = \"string\"\nrequired = true"),
                "declares required parameter `list` on action `move_to` after defaulted \
                 parameter `at`; required positionals come first",
            ),
            (
                param("list", "type = \"string\""),
                "declares positional parameter `list` on action `move_to` with neither \
                 `required` nor a `default`; only a named-only parameter may be optional",
            ),
            (
                param(
                    "ttl",
                    "type = \"duration\"\njitter = true\nnamed_only = true",
                ),
                "declares parameter `ttl` on action `move_to` with `jitter`; only a setting \
                 takes a jitter range",
            ),
            (
                param("list", "type = \"string\"\nrequired = true")
                    + &param("list", "type = \"int\"\nrequired = true"),
                "declares parameter `list` on action `move_to` twice",
            ),
        ];
        for (params, expected) in cases {
            assert_eq!(problem(&action("move_to", &params)), expected, "{params}");
        }
    }
}
