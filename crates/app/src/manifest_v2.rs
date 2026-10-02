//! The proto 2 plugin manifest (ADR-0083, lang-v2 §16.2-§16.4): what a plugin provides to a
//! v2 config, read into [`afkd_lang::PluginSchema`], the checker's schema interface.
//!
//! A proto 2 manifest keeps the proto 1 header (`name`, `version`, `proto`, `shape`,
//! `source`, `exec`, `build`), which [`crate::plugins`] reads, and replaces the untyped
//! `[[trigger]]`/`[[worker]]`/`[[command]]` lists with typed tables, read here:
//!
//! - `[[handle]]`: a handle type (lang-v2 §5.9), `name` and its read-only `[[handle.field]]`s,
//!   each a `name` and a `type`. Every handle also has the fields `id` and `key`, strings:
//!   the plugin's own id for the item and afkd's claim key, which a manifest does not
//!   declare. A config writes the type `<leaf>.<name>`, `kanban.Card`.
//! - `[[kind]]`: `name`, `role` (`trigger` or `worker`), `main = true` on at most one kind,
//!   and `claims = true` on a trigger that takes one item per run (afkd's claim keys and
//!   `session per_claim` apply). Its `[[kind.setting]]` tables are typed settings; its
//!   `[[kind.slot]]` tables (triggers only) are its run slots, each a `name`, a `when` and
//!   the `param` list it is passed, each param a `name` and a `type`; its `[[kind.reply]]`
//!   tables (workers only) are reply fields. `on_run` is a slot with no `when`, and every
//!   other slot runs `when = "pre"` or `"post"` the run.
//! - `[[action]]` with typed `[[action.param]]`s, each returning `afkd.Result`; `[[value]]`
//!   with a `type`; `[[withable]]` with params like an action, each returning `afkd.Scope`.
//! - `[config]` with `[[config.setting]]`s: a companion's config file schema.
//!
//! A setting is `name`, `type`, and optionally `values` (enum only), `jitter` (duration
//! only), `required` and `default` (never both). A param takes the same keys but `jitter`,
//! plus `named_only`, §8.1's `~`. A `type` is `int`, `float`, `bool`, `string`, `duration`,
//! `enum`, `list[T]` (T a scalar or `enum`) or `map[T]` (T a scalar); a value's and a reply
//! field's and a handle field's `type` takes the same grammar without `enum`. A param's
//! `type` may also name a handle type the manifest declares, bare (`Card`). A slot param's
//! `type` is `afkd.Run`, `afkd.Outcome` or a declared handle type. A duration default is
//! written as a v2 duration literal in a string, `"30s"`; a float default is a TOML float,
//! `1.5`, never an integer, as a float and an int never mix in a config.
//!
//! [`read`] also holds the rules that make a manifest one a v2 config can use. Discovery
//! runs it, and install validates a staged tree through discovery, so each rule is an
//! install refusal too:
//! - the plugin's leaf is an identifier, not `_` and not a reserved word (§16.2);
//! - every declared name is an identifier, not `_` and not a keyword, which the lexer would
//!   read as the keyword, so no config could spell it; a param name is no reserved word at
//!   all (§2.5);
//! - at most one kind is main (§16.3);
//! - a trigger kind declares no reserved service key (§12.1) as a setting or slot, and
//!   declares `on_run`: the kind owns the signature of each of its run slots (§12.6);
//! - a slot is passed exactly what afkd passes it, in order: the run, then the claimed
//!   item's handle when the kind claims work, then the outcome when it runs after the run
//!   (§12.6, §13.8). Every slot of one kind is passed the same handle type;
//! - a slot or param names only a handle type the manifest declares, and a handle param
//!   is its action's or withable's first, positional and required, with no `default`: the
//!   item it acts on (§16.3);
//! - a handle type is `Ada_Case`, as every type is (§2.4): `Card`, `Pull_Request`;
//! - a handle type declares neither `id` nor `key`, which every handle has;
//! - a plugin's kinds, actions, values, withables and handle types share one namespace
//!   (§16.3): a withable is used as `with leaf.name(…)` and an action as `leaf.name(…)`,
//!   so the two read alike, and a handle type as `leaf.Name`.
//!
//! It names no tracker: a plugin's vocabulary is its manifest's.

use std::collections::BTreeMap;

use serde::Deserialize;

use afkd_lang::schema::{
    CallSchema, HandleSchema, Key, KindSchema, MapKeys, ParamSchema, ParamType, SlotParam, SlotSig,
    Timing, HANDLE_CORE,
};
use afkd_lang::types::Type;
use afkd_lang::{schema, Case, Float, Keyword, PluginSchema, Schema, TokenKind, Value, ValueType};

use crate::plugins::Shape;

/// The v2 tables of a manifest, read from the same text as its header. Unknown fields are
/// tolerated, as in the header's `Manifest`: the proto 1 tables are refused by the caller,
/// by name.
#[derive(Debug, Deserialize)]
struct ManifestV2 {
    #[serde(default)]
    handle: Vec<HandleDecl>,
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
    slot: Vec<SlotDecl>,
    #[serde(default)]
    reply: Vec<TypedDecl>,
}

/// One `[[handle]]` table: a handle type and its fields beyond the core ones.
#[derive(Debug, Deserialize)]
struct HandleDecl {
    name: String,
    #[serde(default)]
    field: Vec<TypedDecl>,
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

/// One `[[kind.slot]]` table: a run slot of the kind's services, and what it is passed.
#[derive(Debug, Deserialize)]
struct SlotDecl {
    name: String,
    /// `pre` or `post` the run; `on_run`, the run itself, has none.
    #[serde(default)]
    when: Option<String>,
    #[serde(default)]
    param: Vec<TypedDecl>,
}

/// One `[[value]]`, `[[kind.reply]]`, `[[handle.field]]` or `[[kind.slot.param]]` table: a
/// name and its type.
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
const TYPES: &str = "int, float, bool, string, duration, enum, list[T] or map[T]";

/// Read the v2 tables of the manifest `text` of plugin `install` (`@scope/leaf`), whose
/// header declares `shape`, or return the one-line problem that refuses it.
pub(crate) fn read(text: &str, install: &str, shape: Shape) -> Result<V2, String> {
    let manifest: ManifestV2 =
        toml::from_str(text).map_err(|err| crate::plugins::one_line(&err.to_string()))?;

    let provides = !manifest.kind.is_empty()
        || !manifest.action.is_empty()
        || !manifest.value.is_empty()
        || !manifest.withable.is_empty()
        || !manifest.handle.is_empty();
    if provides && shape != Shape::Provider {
        return Err(format!(
            "declares kinds, actions, values, withables or handle types, but its shape is \
             `{shape}`; only a `provider` provides them"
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

    // Handle types first: the slots and params below name them.
    let mut declared_handles = BTreeMap::new();
    for decl in &manifest.handle {
        declared("handle type", &decl.name, "")?;
        ada_case(&decl.name)?;
        claim(&mut names, &decl.name, "handle type")?;
        declared_handles.insert(decl.name.clone(), read_handle(decl)?);
    }
    let handles = Handles {
        install,
        declared: &declared_handles,
    };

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
        let (kind, worker) = read_kind(decl, &handles)?;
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
        let call = read_call(decl, "action", &handles)?;
        schema.actions.insert(decl.name.clone(), call);
        listing.push(format!("action {leaf}.{}", decl.name));
    }
    for decl in &manifest.value {
        declared("value", &decl.name, "")?;
        claim(&mut names, &decl.name, "value")?;
        let ty = value_type(&decl.ty, None, false, "")
            .map_err(|problem| format!("declares value `{}` with {problem}", decl.name))?;
        schema.values.insert(decl.name.clone(), ty);
        listing.push(format!("value {leaf}.{}", decl.name));
    }
    for decl in &manifest.withable {
        declared("withable", &decl.name, "")?;
        claim(&mut names, &decl.name, "withable")?;
        let call = read_call(decl, "withable", &handles)?;
        schema.withables.insert(decl.name.clone(), call);
        listing.push(format!("withable {leaf}.{}", decl.name));
    }

    schema.handles = declared_handles;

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

/// Holds a handle type's `name` to the case every type is written in (lang-v2 §2.4), so a
/// config names it as it names its own structs.
fn ada_case(name: &str) -> Result<(), String> {
    if Case::Ada.fits(name) {
        return Ok(());
    }
    let fix = match Case::Ada.fix(name) {
        Some(fixed) => format!("name it `{fixed}`"),
        None => "start it with a letter".to_string(),
    };
    Err(format!(
        "declares handle type `{name}`, which is not {}; {fix}",
        Case::Ada.label()
    ))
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
            "declares `{name}` as both {} and {}; a plugin's kinds, actions, values, \
             withables and handle types share one namespace",
            article(other),
            article(what)
        )),
    }
}

/// The handle types a manifest declares, which its slots and params name bare.
struct Handles<'a> {
    /// The plugin's install name, whose handle types these are.
    install: &'a str,
    declared: &'a BTreeMap<String, HandleSchema>,
}

impl Handles<'_> {
    /// The type `name` names, if it is a declared handle type.
    fn get(&self, name: &str) -> Option<Type> {
        self.declared.contains_key(name).then(|| Type::Handle {
            install: self.install.to_string(),
            name: name.to_string(),
        })
    }

    /// ` or a handle type it declares (Card, Pull_Request)`, or nothing when it declares
    /// none: the tail of a fault listing what a `type` may be.
    fn listed(&self) -> String {
        match self.declared.is_empty() {
            true => String::new(),
            false => {
                let names: Vec<&str> = self.declared.keys().map(String::as_str).collect();
                format!(" or a handle type it declares ({})", names.join(", "))
            }
        }
    }
}

/// One `[[handle]]`'s fields.
fn read_handle(decl: &HandleDecl) -> Result<HandleSchema, String> {
    let owner = format!(" on handle `{}`", decl.name);
    let mut fields = BTreeMap::new();
    for field in &decl.field {
        declared("field", &field.name, &owner)?;
        if HANDLE_CORE.contains(&field.name.as_str()) {
            return Err(format!(
                "declares field `{}`{owner}, which every handle has; a handle type declares \
                 only the fields beyond {}",
                field.name,
                HANDLE_CORE.join(" and ")
            ));
        }
        let ty = value_type(&field.ty, None, false, "")
            .map_err(|problem| format!("declares field `{}`{owner} with {problem}", field.name))?;
        if fields.insert(field.name.clone(), ty).is_some() {
            return Err(format!("declares field `{}`{owner} twice", field.name));
        }
    }
    Ok(HandleSchema { fields })
}

/// One `[[kind]]`'s schema, and whether it is a worker.
fn read_kind(decl: &KindDecl, handles: &Handles) -> Result<(KindSchema, bool), String> {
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
    if worker && !decl.slot.is_empty() {
        return Err(format!(
            "declares a slot on worker kind `{name}`; only a trigger kind has slots"
        ));
    }
    if !worker && !decl.reply.is_empty() {
        return Err(format!(
            "declares a reply field on trigger kind `{name}`; only a worker kind replies"
        ));
    }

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
    let mut keys: Vec<Key> = Vec::with_capacity(decl.setting.len() + decl.slot.len());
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
                 slot, declared as `[[kind.slot]]`",
                key.name
            ));
        }
        service_key(&key.name)?;
        take(key)?;
    }
    let mut on_run = None;
    // The handle type the kind's slots are passed, fixed by the first that passes one.
    let mut item: Option<(Type, &str)> = None;
    for slot in &decl.slot {
        let (timing, params) = read_slot(slot, decl.claims, handles, &owner)?;
        let passed = params
            .iter()
            .find(|param| matches!(param.ty, Type::Handle { .. }));
        if let Some(passed) = passed {
            match &item {
                Some((first, by)) if *first != passed.ty => {
                    return Err(format!(
                        "declares slot `{}`{owner} passed {}, and slot `{by}` passed {first}; \
                         every slot of a kind is passed its one item",
                        slot.name, passed.ty
                    ))
                }
                Some(_) => {}
                None => item = Some((passed.ty.clone(), &slot.name)),
            }
        }
        if timing == Timing::Run {
            if on_run.replace(params).is_some() {
                return Err(format!("declares `on_run`{owner} twice"));
            }
            continue;
        }
        service_key(&slot.name)?;
        take(Key::new(
            &slot.name,
            ValueType::Slot(SlotSig::new(timing, params)),
        ))?;
    }
    let on_run = match (worker, on_run) {
        (true, _) => Vec::new(),
        (false, Some(params)) => params,
        (false, None) => {
            return Err(format!(
                "declares trigger kind `{name}` with no `on_run` slot; a trigger kind declares \
                 the signature of each run slot, `on_run` included"
            ))
        }
    };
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
        let ty = value_type(&field.ty, None, false, "").map_err(|problem| {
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
            on_run,
            claims: decl.claims,
            reply,
        },
        worker,
    ))
}

/// One `[[kind.slot]]` of a kind that `claims` work or not: when it runs, and its
/// parameters, held to what afkd passes a slot run then (lang-v2 §12.6, §13.8). `owner` is
/// `" on kind `card`"`.
fn read_slot(
    slot: &SlotDecl,
    claims: bool,
    handles: &Handles,
    owner: &str,
) -> Result<(Timing, Vec<SlotParam>), String> {
    let name = &slot.name;
    declared("slot", name, owner)?;
    if !name.starts_with("on_") {
        return Err(format!(
            "declares slot `{name}`{owner}, which does not start `on_`; every slot does"
        ));
    }
    let timing = match (name == "on_run", slot.when.as_deref()) {
        (true, None) => Timing::Run,
        (true, Some(_)) => {
            return Err(format!(
                "declares slot `on_run`{owner} with a `when`; `on_run` is the run itself"
            ))
        }
        (false, Some("pre")) => Timing::PreRun,
        (false, Some("post")) => Timing::PostRun,
        (false, when) => {
            let written = match when {
                Some(other) => format!("`when = \"{other}\"`"),
                None => "no `when`".to_string(),
            };
            return Err(format!(
                "declares slot `{name}`{owner} with {written}; a slot other than `on_run` runs \
                 `\"pre\"` or `\"post\"` the run"
            ));
        }
    };
    let param_owner = format!(" on slot `{name}`{owner}");
    let mut params: Vec<SlotParam> = Vec::with_capacity(slot.param.len());
    for param in &slot.param {
        param_name(&param.name, &param_owner)?;
        if params.iter().any(|p| p.name == param.name) {
            return Err(format!(
                "declares parameter `{}`{param_owner} twice",
                param.name
            ));
        }
        let ty = match param.ty.as_str() {
            "afkd.Run" => Type::Run,
            "afkd.Outcome" => Type::Outcome,
            other => handles.get(other).ok_or_else(|| {
                format!(
                    "declares parameter `{}`{param_owner} with type `{other}`; a slot parameter \
                     is afkd.Run, afkd.Outcome{}",
                    param.name,
                    match handles.listed() {
                        listed if listed.is_empty() => {
                            ", or a handle type it declares, and it declares none".to_string()
                        }
                        listed => listed,
                    }
                )
            })?,
        };
        params.push(SlotParam::new(&param.name, ty));
    }

    // What afkd passes, by position (lang-v2 §12.6): the run, the item when the kind claims
    // one, whatever its handle type, and the outcome after the run.
    let mut want = vec![Some(Type::Run)];
    if claims {
        want.push(None);
    }
    if timing == Timing::PostRun {
        want.push(Some(Type::Outcome));
    }
    let fits = |ty: &Type, want: &Option<Type>| match want {
        Some(want) => ty == want,
        None => matches!(ty, Type::Handle { .. }),
    };
    let shaped =
        params.len() == want.len() && params.iter().zip(&want).all(|(p, w)| fits(&p.ty, w));
    if !shaped {
        let wanted: Vec<String> = want
            .iter()
            .map(|ty| match ty {
                Some(ty) => ty.to_string(),
                None => "its item's handle".to_string(),
            })
            .collect();
        let when = match timing {
            Timing::Run => "`on_run`",
            Timing::PostRun => "a slot run after the run",
            _ => "a slot run before the run",
        };
        let kind = match claims {
            true => "a claiming kind",
            false => "a kind that claims nothing",
        };
        let taking = match params.is_empty() {
            true => "no parameters".to_string(),
            false => SlotSig::new(timing, params).shown(),
        };
        return Err(format!(
            "declares slot `{name}`{owner} taking {taking}; afkd passes {when} of {kind} ({})",
            wanted.join(", ")
        ));
    }
    Ok((timing, params))
}

/// Holds parameter `name` to the rules a declared name follows, and to no reserved word at
/// all (§2.5): a config writes it as a local. `owner` names where it is declared.
fn param_name(name: &str, owner: &str) -> Result<(), String> {
    declared("parameter", name, owner)?;
    if afkd_lang::is_reserved_word(name) {
        return Err(format!(
            "declares parameter `{name}`{owner}, which is a reserved word; a parameter cannot \
             use one"
        ));
    }
    Ok(())
}

/// One `[[action]]`'s or `[[withable]]`'s parameters, held to §8.1's order: required
/// positionals, then defaulted ones, then the named-only ones. A handle param comes first
/// of them all: the item the call acts on (§16.3).
fn read_call(decl: &CallDecl, what: &str, handles: &Handles) -> Result<CallSchema, String> {
    let owner = format!(" on {what} `{}`", decl.name);
    let mut params: Vec<ParamSchema> = Vec::with_capacity(decl.param.len());
    for param in &decl.param {
        param_name(&param.name, &owner)?;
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
        if let Some(handle) = handles.get(&param.ty) {
            params.push(handle_param(param, handle, &params, what, &owner)?);
            continue;
        }
        let key = typed(param, &handles.listed()).map_err(|problem| {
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
            ty: ParamType::Value(key.ty),
            named_only: param.named_only,
            required: key.required,
            default: key.default,
        });
    }
    Ok(CallSchema { params })
}

/// `param`, typed as `handle`, held to a handle param's rules: the first of `before`, and
/// passed by position every call, since it is the item a `what` acts on.
fn handle_param(
    param: &SettingDecl,
    handle: Type,
    before: &[ParamSchema],
    what: &str,
    owner: &str,
) -> Result<ParamSchema, String> {
    let name = &param.name;
    let problem = if let Some(first) = before.first() {
        Some(format!("after parameter `{}`", first.name))
    } else if param.named_only {
        Some("with `named_only`".to_string())
    } else if param.default.is_some() {
        Some("with a `default`".to_string())
    } else if param.values.is_some() {
        Some("with `values`".to_string())
    } else if !param.required {
        Some("without `required`".to_string())
    } else {
        None
    };
    if let Some(problem) = problem {
        return Err(format!(
            "declares handle parameter `{name}`{owner} {problem}; a handle parameter is the \
             {what}'s first, positional and required, with no `default`: the item it acts on"
        ));
    }
    Ok(ParamSchema {
        name: name.clone(),
        ty: ParamType::Handle(handle),
        named_only: false,
        required: true,
        default: None,
    })
}

/// One `[[kind.setting]]` or `[[config.setting]]` as a [`Key`]. `what` and `owner` name it
/// in a fault.
fn read_setting(decl: &SettingDecl, what: &str, owner: &str) -> Result<Key, String> {
    declared(what, &decl.name, owner)?;
    let key = typed(decl, "")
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
/// caller hangs off `declares … with`. `handles` is [`Handles::listed`] for a param.
fn typed(decl: &SettingDecl, handles: &str) -> Result<Key, String> {
    let ty = value_type(&decl.ty, decl.values.as_deref(), true, handles)?;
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
/// `enums` is, as a type or a `list[…]`'s item. `handles` ends the list of what a type may
/// be, where a handle type is one too: [`Handles::listed`].
fn value_type(
    ty: &str,
    values: Option<&[String]>,
    enums: bool,
    handles: &str,
) -> Result<ValueType, String> {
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
            "float" => ValueType::Float,
            "bool" => ValueType::Bool,
            "string" => ValueType::string(),
            "duration" => ValueType::Duration,
            _ => return None,
        })
    };
    let unknown = || {
        let mut takes = match enums {
            true => TYPES.to_string(),
            false => TYPES.replace(", enum", ""),
        };
        if !handles.is_empty() {
            takes = takes.replace(" or map[T]", ", map[T]") + handles;
        }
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
        (ValueType::Float, toml::Value::Float(f)) => Value::Float(Float::new(*f)?),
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

    /// A realistic provider: two handle types, one with its fields inline and one with
    /// `[[handle.field]]` tables; a claiming main trigger with typed settings of every shape
    /// (a wide-glyph default among them) and slots either side of the run, each passed a
    /// `Card`; a second claiming trigger passed a `Pull_Request`; a worker with reply fields;
    /// an action taking a `Card` first, then positional and named-only params; a value; and
    /// a withable taking a `Card`.
    pub(super) const KANBAN: &str = r#"
[[handle]]
name = "Card"
field = [ { name = "title", type = "string" }, { name = "url", type = "string" } ]

[[handle]]
name = "Pull_Request"

  [[handle.field]]
  name = "number"
  type = "int"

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

  [[kind.slot]]
  name = "on_run"
  param = [ { name = "run", type = "afkd.Run" }, { name = "card", type = "Card" } ]

  [[kind.slot]]
  name = "on_claim"
  when = "pre"
  param = [ { name = "run", type = "afkd.Run" }, { name = "card", type = "Card" } ]

  [[kind.slot]]
  name = "on_done"
  when = "post"
  param = [
    { name = "run", type = "afkd.Run" },
    { name = "card", type = "Card" },
    { name = "outcome", type = "afkd.Outcome" },
  ]

  [[kind.slot]]
  name = "on_park"
  when = "post"
  param = [
    { name = "run", type = "afkd.Run" },
    { name = "card", type = "Card" },
    { name = "outcome", type = "afkd.Outcome" },
  ]

  [[kind.slot]]
  name = "on_fail"
  when = "post"
  param = [
    { name = "run", type = "afkd.Run" },
    { name = "card", type = "Card" },
    { name = "outcome", type = "afkd.Outcome" },
  ]

[[kind]]
name = "pr"
role = "trigger"
claims = true

  [[kind.setting]]
  name = "repo"
  type = "string"
  required = true

  [[kind.slot]]
  name = "on_run"
  param = [ { name = "run", type = "afkd.Run" }, { name = "pr", type = "Pull_Request" } ]

  [[kind.slot]]
  name = "on_merged"
  when = "post"
  param = [
    { name = "run", type = "afkd.Run" },
    { name = "pr", type = "Pull_Request" },
    { name = "outcome", type = "afkd.Outcome" },
  ]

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
  name = "card"
  type = "Card"
  required = true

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
  type = "Card"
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

    /// A `[[kind.slot]]` table `name`, run `when` (none when empty), passed `params`: each
    /// a `name: type` pair.
    fn slot(name: &str, when: &str, params: &[(&str, &str)]) -> String {
        let when = match when {
            "" => String::new(),
            when => format!("when = \"{when}\"\n"),
        };
        let params: Vec<String> = params
            .iter()
            .map(|(name, ty)| format!("{{ name = \"{name}\", type = \"{ty}\" }}"))
            .collect();
        format!(
            "[[kind.slot]]\nname = \"{name}\"\n{when}param = [ {} ]\n",
            params.join(", ")
        )
    }

    /// A trigger kind `name` that claims nothing, holding `body` and an `on_run` passed the
    /// run.
    fn trigger(name: &str, body: &str) -> String {
        kind(
            name,
            "trigger",
            &format!("{body}{}", slot("on_run", "", &[("run", "afkd.Run")])),
        )
    }

    /// A `[[handle]]` table `name` with the inline `fields`, each `name: type`.
    fn handle(name: &str, fields: &[(&str, &str)]) -> String {
        let fields: Vec<String> = fields
            .iter()
            .map(|(name, ty)| format!("{{ name = \"{name}\", type = \"{ty}\" }}"))
            .collect();
        format!(
            "[[handle]]\nname = \"{name}\"\nfield = [ {} ]\n",
            fields.join(", ")
        )
    }

    /// `@acme/kanban`'s handle type `name`.
    fn handle_type(name: &str) -> Type {
        Type::Handle {
            install: "@acme/kanban".into(),
            name: name.into(),
        }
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
            ty: ParamType::Value(ty),
            named_only,
            required,
            default,
        }
    }

    /// A required handle parameter `name` of `@acme/kanban`'s handle type `ty`.
    fn handle_param(name: &str, ty: &str) -> ParamSchema {
        ParamSchema {
            name: name.into(),
            ty: ParamType::Handle(handle_type(ty)),
            named_only: false,
            required: true,
            default: None,
        }
    }

    #[test]
    fn a_provider_manifest_reads_into_its_schema() {
        let int = || ValueType::Int {
            min: i64::MIN,
            max: i64::MAX,
        };
        // Each slot is passed what the manifest names: the run, the kind's handle, and after
        // the run the outcome.
        let passed = |item: &str, ty: &str, timing| {
            let mut params = vec![
                SlotParam::new("run", Type::Run),
                SlotParam::new(item, handle_type(ty)),
            ];
            if timing == Timing::PostRun {
                params.push(SlotParam::new("outcome", Type::Outcome));
            }
            params
        };
        let hook = |timing| ValueType::Slot(SlotSig::new(timing, passed("card", "Card", timing)));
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
            on_run: passed("card", "Card", Timing::Run),
            claims: true,
            reply: BTreeMap::new(),
        };
        let pr = KindSchema {
            settings: Schema::new(vec![
                Key::new("repo", ValueType::string()).required(),
                Key::new(
                    "on_merged",
                    ValueType::Slot(SlotSig::new(
                        Timing::PostRun,
                        passed("pr", "Pull_Request", Timing::PostRun),
                    )),
                ),
            ]),
            on_run: passed("pr", "Pull_Request", Timing::Run),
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
                        handle_param("card", "Card"),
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
                        handle_param("card", "Card"),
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
            handles: BTreeMap::from([
                (
                    "Card".into(),
                    HandleSchema {
                        fields: BTreeMap::from([
                            ("title".into(), ValueType::string()),
                            ("url".into(), ValueType::string()),
                        ]),
                    },
                ),
                (
                    "Pull_Request".into(),
                    HandleSchema {
                        fields: BTreeMap::from([("number".into(), int())]),
                    },
                ),
            ]),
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
            "declares kinds, actions, values, withables or handle types, but its shape is \
             `companion`; only a `provider` provides them"
        );
        assert_eq!(
            problem_as(
                "[[value]]\nname = \"me\"\ntype = \"string\"\n",
                "@acme/kanban",
                Shape::ConfPack
            ),
            "declares kinds, actions, values, withables or handle types, but its shape is \
             `conf-pack`; only a `provider` provides them"
        );
        assert_eq!(
            problem_as(
                &handle("Card", &[("title", "string")]),
                "@examples/web_ui",
                Shape::Companion
            ),
            "declares kinds, actions, values, withables or handle types, but its shape is \
             `companion`; only a `provider` provides them"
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
            problem(&trigger("card", &setting("work_dir", "type = \"string\""))),
            "declares `work_dir` on kind `card`, a key every service has (lang-v2 §12.1); a \
             trigger kind cannot redeclare it"
        );
        // `on_start` is the base service's slot, however it is passed (§12.1).
        assert_eq!(
            problem(&trigger(
                "card",
                &slot("on_start", "pre", &[("run", "afkd.Run")])
            )),
            "declares `on_start` on kind `card`, a key every service has (lang-v2 §12.1); a \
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
    fn kinds_actions_values_withables_and_handle_types_share_one_namespace() {
        let value = |name: &str| format!("[[value]]\nname = \"{name}\"\ntype = \"string\"\n");
        let withable = |name: &str| format!("[[withable]]\nname = \"{name}\"\n");
        let cases = [
            (
                trigger("move_to", "") + &action("move_to", ""),
                "declares `move_to` as both a kind and an action; a plugin's kinds, actions, \
                 values, withables and handle types share one namespace",
            ),
            (
                kind("me", "worker", "") + &value("me"),
                "declares `me` as both a kind and a value; a plugin's kinds, actions, values, \
                 withables and handle types share one namespace",
            ),
            (
                action("move_to", "") + &value("move_to"),
                "declares `move_to` as both an action and a value; a plugin's kinds, actions, \
                 values, withables and handle types share one namespace",
            ),
            (
                action("lock", "") + &withable("lock"),
                "declares `lock` as both an action and a withable; a plugin's kinds, actions, \
                 values, withables and handle types share one namespace",
            ),
            (
                handle("Card", &[]) + &trigger("Card", ""),
                "declares `Card` as both a handle type and a kind; a plugin's kinds, actions, \
                 values, withables and handle types share one namespace",
            ),
            (
                handle("Card", &[]) + &action("Card", ""),
                "declares `Card` as both a handle type and an action; a plugin's kinds, \
                 actions, values, withables and handle types share one namespace",
            ),
            (
                handle("Card", &[]) + &value("Card"),
                "declares `Card` as both a handle type and a value; a plugin's kinds, \
                 actions, values, withables and handle types share one namespace",
            ),
            (
                handle("Card", &[]) + &handle("Card", &[("title", "string")]),
                "declares handle type `Card` twice",
            ),
            (
                trigger("card", "") + &kind("card", "worker", ""),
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
                    &slot("on_run", "", &[("run", "afkd.Run")]),
                ),
                "declares a slot on worker kind `fast`; only a trigger kind has slots",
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
    fn slots_start_on_and_run_pre_or_post_the_run_or_are_on_run() {
        let run = [("run", "afkd.Run")];
        assert_eq!(
            problem(&trigger("card", &slot("claimed", "pre", &run))),
            "declares slot `claimed` on kind `card`, which does not start `on_`; every slot \
             does"
        );
        assert_eq!(
            problem(&trigger("card", &slot("on_claim", "during", &run))),
            "declares slot `on_claim` on kind `card` with `when = \"during\"`; a slot other \
             than `on_run` runs `\"pre\"` or `\"post\"` the run"
        );
        assert_eq!(
            problem(&trigger("card", &slot("on_claim", "", &run))),
            "declares slot `on_claim` on kind `card` with no `when`; a slot other than \
             `on_run` runs `\"pre\"` or `\"post\"` the run"
        );
        assert_eq!(
            problem(&kind("card", "trigger", &slot("on_run", "pre", &run))),
            "declares slot `on_run` on kind `card` with a `when`; `on_run` is the run itself"
        );
        assert_eq!(
            problem(&trigger("card", &setting("on_claim", "type = \"string\""))),
            "declares setting `on_claim` on kind `card`, which starts `on_`; a name starting \
             `on_` is a slot, declared as `[[kind.slot]]`"
        );
        let run_post = [("run", "afkd.Run"), ("outcome", "afkd.Outcome")];
        let twice = trigger(
            "card",
            &(setting("board", "type = \"string\"")
                + &slot("on_done", "post", &run_post)
                + &slot("on_done", "post", &run_post)),
        );
        assert_eq!(problem(&twice), "declares `on_done` on kind `card` twice");
        let twice = trigger("card", &slot("on_run", "", &run));
        assert_eq!(problem(&twice), "declares `on_run` on kind `card` twice");
        let twice = trigger(
            "card",
            &(setting("board", "type = \"string\"") + &setting("board", "type = \"int\"")),
        );
        assert_eq!(problem(&twice), "declares `board` on kind `card` twice");
    }

    #[test]
    fn a_float_is_a_scalar_whose_default_is_a_toml_float() {
        let tables = format!(
            "{}{}",
            handle("Card", &[("score", "float"), ("weights", "map[float]")]),
            action(
                "rank",
                &format!(
                    "{}{}",
                    param("cutoffs", "type = \"list[float]\"\nrequired = true"),
                    param("by", "type = \"float\"\nnamed_only = true\ndefault = -0.92"),
                )
            ),
        );
        let read = read(
            &format!("{HEADER}{tables}"),
            "@acme/kanban",
            Shape::Provider,
        )
        .expect("float types read");
        assert_eq!(
            read.schema.handles["Card"].fields,
            BTreeMap::from([
                ("score".into(), ValueType::Float),
                (
                    "weights".into(),
                    ValueType::Map(Box::new(ValueType::Float), MapKeys::Any)
                ),
            ])
        );
        let float = |value| Value::Float(Float::new(value).unwrap());
        assert_eq!(
            read.schema.actions["rank"].params,
            [
                param_schema(
                    "cutoffs",
                    ValueType::list(ValueType::Float),
                    false,
                    true,
                    None
                ),
                param_schema("by", ValueType::Float, true, false, Some(float(-0.92))),
            ]
        );
        // A whole-number default is an int, which a float never takes.
        assert_eq!(
            problem(&action(
                "rank",
                &param("by", "type = \"float\"\ndefault = 1")
            )),
            "declares parameter `by` on action `rank` with a `default` that is not of type \
             `float`"
        );
    }

    #[test]
    fn handle_types_are_declared_with_their_fields() {
        let read = read(
            &format!(
                "{HEADER}{}",
                handle(
                    "Card",
                    &[
                        ("title", "string"),
                        ("labels", "list[string]"),
                        ("votes", "int")
                    ]
                )
            ),
            "@acme/kanban",
            Shape::Provider,
        )
        .expect("a handle type reads");
        let int = ValueType::Int {
            min: i64::MIN,
            max: i64::MAX,
        };
        assert_eq!(
            read.schema.handles,
            BTreeMap::from([(
                "Card".into(),
                HandleSchema {
                    fields: BTreeMap::from([
                        ("labels".into(), ValueType::list(ValueType::string())),
                        ("title".into(), ValueType::string()),
                        ("votes".into(), int),
                    ]),
                }
            )])
        );
        assert!(read.listing.is_empty(), "a handle type is no listed row");

        let cases = [
            (
                handle("Card", &[("id", "int")]),
                "declares field `id` on handle `Card`, which every handle has; a handle type \
                 declares only the fields beyond id and key",
            ),
            (
                handle("Card", &[("key", "string")]),
                "declares field `key` on handle `Card`, which every handle has; a handle type \
                 declares only the fields beyond id and key",
            ),
            (
                handle("Card", &[("title", "string"), ("title", "int")]),
                "declares field `title` on handle `Card` twice",
            ),
            (
                handle("Card", &[("in", "string")]),
                "declares field `in` on handle `Card`, which is a keyword; a keyword cannot \
                 name a plugin's field",
            ),
            (
                handle("Card", &[("list", "enum")]),
                "declares field `list` on handle `Card` with type `enum`; a type is int, float, \
                 bool, string, duration, list[T] or map[T]",
            ),
            (
                handle("for", &[]),
                "declares handle type `for`, which is a keyword; a keyword cannot name a \
                 plugin's handle type",
            ),
            (
                handle("Pull-Request", &[]),
                "declares handle type `Pull-Request`, which is not an identifier \
                 ([A-Za-z_][A-Za-z0-9_]*)",
            ),
            (
                handle("card", &[]),
                "declares handle type `card`, which is not Ada_Case; name it `Card`",
            ),
            (
                handle("pull_request", &[]),
                "declares handle type `pull_request`, which is not Ada_Case; name it \
                 `Pull_Request`",
            ),
            (
                handle("PullRequest", &[]),
                "declares handle type `PullRequest`, which is not Ada_Case; name it \
                 `Pull_Request`",
            ),
            (
                handle("MR", &[]),
                "declares handle type `MR`, which is not Ada_Case; name it `Mr`",
            ),
            (
                handle("_1", &[]),
                "declares handle type `_1`, which is not Ada_Case; start it with a letter",
            ),
        ];
        for (tables, expected) in cases {
            assert_eq!(problem(&tables), expected, "{tables}");
        }
    }

    #[test]
    fn a_slot_or_action_naming_an_undeclared_handle_type_is_refused() {
        let card =
            handle("Card", &[("title", "string")]) + &handle("Pull_Request", &[("number", "int")]);
        let claiming = |body: &str| {
            kind(
                "card",
                "trigger",
                &format!(
                    "claims = true\n{}{body}",
                    slot("on_run", "", &[("run", "afkd.Run"), ("card", "Card")])
                ),
            )
        };
        let cases = [
            (
                claiming(&slot(
                    "on_claim",
                    "pre",
                    &[("run", "afkd.Run"), ("card", "Crad")],
                )),
                "declares parameter `card` on slot `on_claim` on kind `card` with type `Crad`; \
                 a slot parameter is afkd.Run, afkd.Outcome or a handle type it declares \
                 (Card, Pull_Request)",
            ),
            (
                claiming(&slot(
                    "on_claim",
                    "pre",
                    &[("run", "Run"), ("card", "Card")],
                )),
                "declares parameter `run` on slot `on_claim` on kind `card` with type `Run`; a \
                 slot parameter is afkd.Run, afkd.Outcome or a handle type it declares (Card, \
                 Pull_Request)",
            ),
            (
                action(
                    "move_to",
                    &param("card", "type = \"kanban.Card\"\nrequired = true"),
                ),
                "declares parameter `card` on action `move_to` with type `kanban.Card`; a type \
                 is int, float, bool, string, duration, enum, list[T], map[T] or a handle type \
                 it declares (Card, Pull_Request)",
            ),
            (
                "[[withable]]\nname = \"lock\"\n[[withable.param]]\nname = \"card\"\n\
                 type = \"Issue\"\nrequired = true\n"
                    .to_string(),
                "declares parameter `card` on withable `lock` with type `Issue`; a type is \
                 int, float, bool, string, duration, enum, list[T], map[T] or a handle type \
                 it declares (Card, Pull_Request)",
            ),
        ];
        for (tables, expected) in cases {
            assert_eq!(problem(&format!("{card}{tables}")), expected, "{tables}");
        }
        // With no handle type declared, the slot names none and a param's types are the
        // value types.
        assert_eq!(
            problem(&kind(
                "card",
                "trigger",
                &slot("on_run", "", &[("run", "afkd.Run"), ("card", "Card")])
            )),
            "declares parameter `card` on slot `on_run` on kind `card` with type `Card`; a slot \
             parameter is afkd.Run, afkd.Outcome, or a handle type it declares, and it \
             declares none"
        );
        assert_eq!(
            problem(&action(
                "move_to",
                &param("card", "type = \"Card\"\nrequired = true")
            )),
            "declares parameter `card` on action `move_to` with type `Card`; a type is int, \
             float, bool, string, duration, enum, list[T] or map[T]"
        );
    }

    #[test]
    fn slots_are_passed_the_run_the_item_and_after_the_run_the_outcome() {
        let handles =
            handle("Card", &[("title", "string")]) + &handle("Pull_Request", &[("number", "int")]);
        let run = ("run", "afkd.Run");
        let card = ("card", "Card");
        let outcome = ("outcome", "afkd.Outcome");
        let on_run = slot("on_run", "", &[run, card]);
        // A claiming kind `card`, its `on_run` passed a `Card`, holding `body`.
        let claiming =
            |body: &str| kind("card", "trigger", &format!("claims = true\n{on_run}{body}"));
        let cases = [
            (
                claiming(&slot("on_claim", "pre", &[card])),
                "declares slot `on_claim` on kind `card` taking (card: kanban.Card); afkd \
                 passes a slot run before the run of a claiming kind (afkd.Run, its item's \
                 handle)",
            ),
            (
                claiming(&slot("on_claim", "pre", &[card, run])),
                "declares slot `on_claim` on kind `card` taking (card: kanban.Card, run: \
                 afkd.Run); afkd passes a slot run before the run of a claiming kind \
                 (afkd.Run, its item's handle)",
            ),
            (
                claiming(&slot("on_claim", "pre", &[run, card, outcome])),
                "declares slot `on_claim` on kind `card` taking (run: afkd.Run, card: \
                 kanban.Card, outcome: afkd.Outcome); afkd passes a slot run before the run of \
                 a claiming kind (afkd.Run, its item's handle)",
            ),
            (
                claiming(&slot("on_done", "post", &[run, card])),
                "declares slot `on_done` on kind `card` taking (run: afkd.Run, card: \
                 kanban.Card); afkd passes a slot run after the run of a claiming kind \
                 (afkd.Run, its item's handle, afkd.Outcome)",
            ),
            (
                kind("check", "trigger", &slot("on_run", "", &[run, card])),
                "declares slot `on_run` on kind `check` taking (run: afkd.Run, card: \
                 kanban.Card); afkd passes `on_run` of a kind that claims nothing (afkd.Run)",
            ),
            (
                kind(
                    "card",
                    "trigger",
                    &format!("claims = true\n{}", slot("on_run", "", &[run])),
                ),
                "declares slot `on_run` on kind `card` taking (run: afkd.Run); afkd passes \
                 `on_run` of a claiming kind (afkd.Run, its item's handle)",
            ),
            (
                kind(
                    "card",
                    "trigger",
                    &format!("claims = true\n{}", slot("on_run", "", &[])),
                ),
                "declares slot `on_run` on kind `card` taking no parameters; afkd passes \
                 `on_run` of a claiming kind (afkd.Run, its item's handle)",
            ),
            (
                claiming(&slot(
                    "on_merged",
                    "post",
                    &[run, ("pr", "Pull_Request"), outcome],
                )),
                "declares slot `on_merged` on kind `card` passed kanban.Pull_Request, and slot \
                 `on_run` passed kanban.Card; every slot of a kind is passed its one item",
            ),
            (
                kind("pr", "trigger", "claims = true\n"),
                "declares trigger kind `pr` with no `on_run` slot; a trigger kind declares the \
                 signature of each run slot, `on_run` included",
            ),
            (
                claiming(&slot("on_claim", "pre", &[run, ("run", "Card")])),
                "declares parameter `run` on slot `on_claim` on kind `card` twice",
            ),
            (
                claiming(&slot("on_claim", "pre", &[("env", "afkd.Run"), card])),
                "declares parameter `env` on slot `on_claim` on kind `card`, which is a \
                 reserved word; a parameter cannot use one",
            ),
        ];
        for (tables, expected) in cases {
            assert_eq!(problem(&format!("{handles}{tables}")), expected, "{tables}");
        }
        // A stale `[[kind.hook]]` table is no slot, so its kind declares no `on_run`.
        assert_eq!(
            problem(&kind(
                "card",
                "trigger",
                "[[kind.hook]]\nname = \"on_done\"\nwhen = \"post\"\n"
            )),
            "declares trigger kind `card` with no `on_run` slot; a trigger kind declares the \
             signature of each run slot, `on_run` included"
        );
    }

    #[test]
    fn a_handle_parameter_is_the_required_first_positional() {
        let card = handle("Card", &[("title", "string")]);
        let first = param("card", "type = \"Card\"\nrequired = true");
        let cases = [
            (
                param("list", "type = \"string\"\nrequired = true") + &first,
                "declares handle parameter `card` on action `move_to` after parameter `list`; \
                 a handle parameter is the action's first, positional and required, with no \
                 `default`: the item it acts on",
            ),
            (
                first.clone() + &param("other", "type = \"Card\"\nrequired = true"),
                "declares handle parameter `other` on action `move_to` after parameter `card`; \
                 a handle parameter is the action's first, positional and required, with no \
                 `default`: the item it acts on",
            ),
            (
                param("card", "type = \"Card\"\nnamed_only = true"),
                "declares handle parameter `card` on action `move_to` with `named_only`; a \
                 handle parameter is the action's first, positional and required, with no \
                 `default`: the item it acts on",
            ),
            (
                param("card", "type = \"Card\"\ndefault = \"42\""),
                "declares handle parameter `card` on action `move_to` with a `default`; a \
                 handle parameter is the action's first, positional and required, with no \
                 `default`: the item it acts on",
            ),
            (
                param("card", "type = \"Card\""),
                "declares handle parameter `card` on action `move_to` without `required`; a \
                 handle parameter is the action's first, positional and required, with no \
                 `default`: the item it acts on",
            ),
        ];
        for (params, expected) in cases {
            assert_eq!(
                problem(&format!("{card}{}", action("move_to", &params))),
                expected,
                "{params}"
            );
        }
        // The same rule holds a withable's.
        assert_eq!(
            problem(&format!(
                "{card}[[withable]]\nname = \"lock\"\n[[withable.param]]\nname = \"ttl\"\n\
                 type = \"duration\"\nrequired = true\n[[withable.param]]\nname = \"card\"\n\
                 type = \"Card\"\nrequired = true\n"
            )),
            "declares handle parameter `card` on withable `lock` after parameter `ttl`; a \
             handle parameter is the withable's first, positional and required, with no \
             `default`: the item it acts on"
        );
    }

    #[test]
    fn a_setting_is_typed_and_its_default_fits() {
        let on_card = |rest: &str| problem(&kind("card", "trigger", &setting("pick_from", rest)));
        let cases = [
            (
                "type = \"text\"",
                "declares setting `pick_from` on kind `card` with type `text`; a type is int, \
                 float, bool, string, duration, enum, list[T] or map[T]",
            ),
            (
                "type = \"map[enum]\"\nvalues = [\"a\"]",
                "declares setting `pick_from` on kind `card` with `values`, but its type \
                 `map[enum]` is not an enum",
            ),
            (
                "type = \"list[list[int]]\"",
                "declares setting `pick_from` on kind `card` with type `list[list[int]]`; a \
                 type is int, float, bool, string, duration, enum, list[T] or map[T]",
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
            "declares value `me` with type `enum`; a type is int, float, bool, string, \
             duration, list[T] or map[T]"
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
