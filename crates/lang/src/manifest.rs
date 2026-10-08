//! The proto 2 plugin manifest (ADR-0083, lang-v2 §16.2-§16.4): what a plugin provides to a
//! v2 config, read into [`PluginSchema`], the checker's schema interface.
//!
//! A proto 2 manifest keeps the proto 1 header (`name`, `version`, `proto`, `shape`,
//! `source`, `exec`, `build`), which the app's plugin discovery reads, and replaces the
//! untyped `[[trigger]]`/`[[worker]]`/`[[command]]` lists with typed tables, read here:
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
//! - `[[action]]` with typed `[[action.param]]`s, each returning the plugin's `<leaf>.Error?`,
//!   `nil` when it worked; `[[withable]]` with params like an action, each returning
//!   `afkd.Scope`.
//! - `[[value]]` is read only to be reported: a plugin exposes no values, so install refuses
//!   one and discovery warns that it is ignored ([`Manifest::ignored_values`]).
//! - `[config]` with `[[config.setting]]`s: a companion's config file schema.
//!
//! A setting is `name`, `type`, and optionally `values` (enum only), `jitter` (duration
//! only), `required` and `default` (never both). A param takes the same keys but `jitter`,
//! plus `named_only`, §8.1's `~`. A `type` is `int`, `float`, `bool`, `string`, `duration`,
//! `enum`, `list[T]` (T a scalar or `enum`) or `map[T]` (T a scalar); a reply field's and a
//! handle field's `type` takes the same grammar without `enum`. A param's
//! `type` may also name a handle type the manifest declares, bare (`Card`). A slot param's
//! `type` is `afkd.Run`, `afkd.Outcome` or a declared handle type. A duration default is
//! written as a v2 duration literal in a string, `"30s"`; a float default is a TOML float,
//! `1.5`, never an integer, as a float and an int never mix in a config.
//!
//! [`read`] also holds the rules that make a manifest one a v2 config can use. The app's
//! discovery runs it, and install validates a staged tree through discovery, so each rule is an
//! install refusal too:
//! - the plugin's leaf is an identifier, not `_` and not a reserved word (§16.2);
//! - every declared name is an identifier, not `_` and not a keyword, which the lexer would
//!   read as the keyword, so no config could spell it; a param name is no reserved word at
//!   all (§2.5);
//! - at most one kind is main (§16.3);
//! - a trigger kind declares no reserved service key (§12.1) as a setting or slot, and
//!   declares `on_run`: the kind owns the signature of each of its run slots (§12.6);
//! - a slot is passed exactly what afkd passes it, in order: the run, except a slot run
//!   before the run, which none exists for yet; then the claimed item's handle when the
//!   kind claims work; then the outcome when it runs after the run (§12.6, §13.8). So a
//!   `"pre"` slot declares `(item)` on a claiming kind and `()` otherwise. Every slot of one
//!   kind is passed the same handle type;
//! - a slot or param names only a handle type the manifest declares, and a handle param
//!   is its action's or withable's first, positional and required, with no `default`: the
//!   item it acts on (§16.3);
//! - a handle type is `Ada_Case`, as every type is (§2.4): `Card`, `Pull_Request`;
//! - a handle type declares neither `id` nor `key`, which every handle has;
//! - no handle type is named `Error`, which afkd provides for every plugin as its actions'
//!   error type, `<leaf>.Error` (§5.4);
//! - no handle type is named as a worker kind's agent or reply type, which afkd provides
//!   for every worker kind (§9.3): `Agent` and `Reply` for the main kind, a config writing
//!   `<leaf>.Agent` and `<leaf>.Reply`, and `Fast_Agent` and `Fast_Reply` for a kind
//!   `fast`, written `<leaf>.Fast_Agent`;
//! - a plugin's kinds, actions, withables and handle types share one namespace
//!   (§16.3): a withable is used as `with leaf.name(…)` and an action as `leaf.name(…)`,
//!   so the two read alike, and a handle type as `leaf.Name`.
//!
//! It names no tracker: a plugin's vocabulary is its manifest's.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::consts::Value;
use crate::float::Float;
use crate::lexer::{is_identifier, lex, Keyword, TokenKind};
use crate::naming::Case;
use crate::package::PluginShape;
use crate::resolve::is_reserved_word;
use crate::schema::{
    self, CallSchema, HandleSchema, Key, KindSchema, MapKeys, ParamSchema, ParamType, PluginSchema,
    Schema, SlotParam, SlotSig, Timing, ValueType, HANDLE_CORE,
};
use crate::types::{worker_type, Type, AGENT_TYPES};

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
    value: Vec<ValueDecl>,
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

/// One `[[kind.reply]]`, `[[handle.field]]` or `[[kind.slot.param]]` table: a name and its
/// type.
#[derive(Debug, Deserialize)]
struct TypedDecl {
    name: String,
    #[serde(rename = "type")]
    ty: String,
}

/// One `[[value]]` table, read only for its `name`: a plugin exposes no values, so the rest
/// of it, whatever its shape, is not looked at.
#[derive(Debug, Deserialize)]
struct ValueDecl {
    name: String,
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
pub struct Manifest {
    /// What a v2 config's checker reads.
    pub schema: PluginSchema,
    /// What `afkd plugins` lists, each worded as a config writes it: `service kanban`,
    /// `agent kanban.fast`, `action kanban.move_to`.
    pub listing: Vec<String>,
    /// The names of the `[[value]]` tables it still declares. A plugin exposes no values, so
    /// these are not read: install refuses a manifest that has any, and discovery warns
    /// that they are ignored.
    pub ignored_values: Vec<String>,
}

/// A worker reply's core fields, which every kind has (§9.3).
const CORE_REPLY: [&str; 4] = ["ok", "text", "duration", "error"];

/// The `type` spellings, for the fault naming them.
const TYPES: &str = "int, float, bool, string, duration, enum, list[T] or map[T]";

/// Read the v2 tables of the manifest `text` of plugin `install` (`@scope/leaf`), whose
/// header declares `shape`, or return the one-line problem that refuses it.
pub fn read(text: &str, install: &str, shape: PluginShape) -> Result<Manifest, String> {
    let manifest: ManifestV2 = toml::from_str(text).map_err(|err| one_line(&err.to_string()))?;

    let provides = !manifest.kind.is_empty()
        || !manifest.action.is_empty()
        || !manifest.withable.is_empty()
        || !manifest.handle.is_empty();
    if provides && shape != PluginShape::Provider {
        return Err(format!(
            "declares kinds, actions, withables or handle types, but its shape is `{shape}`; \
             only a `provider` provides them"
        ));
    }
    if manifest.config.is_some() && shape != PluginShape::Companion {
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
    if !is_identifier(leaf) {
        return Err(format!(
            "has the leaf `{leaf}`, which is not an identifier; a config names a proto 2 \
             plugin by its leaf, so it matches [A-Za-z_][A-Za-z0-9_]*"
        ));
    }
    if is_reserved_word(leaf) {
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
        if decl.name == "Error" {
            return Err(
                "declares handle type `Error`, which afkd provides for every plugin as \
                 its actions' error type; name the handle type otherwise"
                    .to_string(),
            );
        }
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
    // afkd names each worker kind's agent and reply types (§9.3), so no handle type may.
    for (kind, main) in schema
        .workers
        .keys()
        .map(|kind| (kind, schema.main.as_deref() == Some(kind.as_str())))
    {
        for suffix in AGENT_TYPES {
            let name = worker_type(kind, main, suffix);
            if declared_handles.contains_key(&name) {
                let what = if suffix == "Agent" { "agent" } else { "reply" };
                return Err(format!(
                    "declares handle type `{name}`, which afkd provides for worker kind \
                     `{kind}` as its {what} type; name the handle type otherwise"
                ));
            }
        }
    }
    for decl in &manifest.action {
        declared("action", &decl.name, "")?;
        claim(&mut names, &decl.name, "action")?;
        let call = read_call(decl, "action", &handles)?;
        schema.actions.insert(decl.name.clone(), call);
        listing.push(format!("action {leaf}.{}", decl.name));
    }
    for decl in &manifest.withable {
        declared("withable", &decl.name, "")?;
        claim(&mut names, &decl.name, "withable")?;
        let call = read_call(decl, "withable", &handles)?;
        schema.withables.insert(decl.name.clone(), call);
        listing.push(format!("withable {leaf}.{}", decl.name));
    }

    schema.handles = declared_handles;

    if let Some(config) = &manifest.config {
        let mut keys = Vec::with_capacity(config.setting.len());
        for decl in &config.setting {
            let key = read_setting(decl, "config setting", "")?;
            if keys.iter().any(|k: &Key| k.name == key.name) {
                return Err(format!("declares config setting `{}` twice", key.name));
            }
            keys.push(key);
        }
        schema.config = Some(Schema::new(keys));
    }

    let ignored_values = manifest.value.into_iter().map(|decl| decl.name).collect();

    Ok(Manifest {
        schema,
        listing,
        ignored_values,
    })
}

/// Folds a multi-line complaint onto one line: `toml`'s parse errors are three lines (the
/// message, the offending span, and a caret rule); the span rule is dropped and the rest
/// joined.
fn one_line(problem: &str) -> String {
    problem
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty() && !line.starts_with('|') && !line.chars().all(|c| c == '^')
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Holds `name` against the rules every declared name follows: an identifier, not `_`, and
/// not a keyword the lexer would read as one. `owner` is `" on kind `card`"` or empty.
fn declared(what: &str, name: &str, owner: &str) -> Result<(), String> {
    if name == "_" {
        return Err(format!(
            "declares {what} `_`{owner}, the discard name; it cannot name a plugin's {what}"
        ));
    }
    if !is_identifier(name) {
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
            "declares `{name}` as both {} and {}; a plugin's kinds, actions, withables and \
             handle types share one namespace",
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

    // Staged: the tracker plugin releases installed today still declare a slot run before
    // the run as `(afkd.Run, item)`. Read the leading run as never written until new
    // releases ship, then refuse it like any other shape.
    let staged_run = timing == Timing::PreRun && params.first().is_some_and(|p| p.ty == Type::Run);
    let passed = &params[usize::from(staged_run)..];

    // What afkd passes, by position (lang-v2 §12.6): the run, except to a slot run before
    // the run, which none exists for yet; the item when the kind claims one, whatever its
    // handle type; and the outcome after the run.
    let mut want = Vec::new();
    if timing != Timing::PreRun {
        want.push(Some(Type::Run));
    }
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
        passed.len() == want.len() && passed.iter().zip(&want).all(|(p, w)| fits(&p.ty, w));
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
        let passes = match (timing, claims) {
            (Timing::PreRun, true) => format!(
                "afkd passes {when} of {kind} ({}), and no run: none exists yet",
                wanted.join(", ")
            ),
            (Timing::PreRun, false) => {
                format!("afkd passes no parameters to {when} of {kind}: no run exists yet")
            }
            _ => format!("afkd passes {when} of {kind} ({})", wanted.join(", ")),
        };
        return Err(format!(
            "declares slot `{name}`{owner} taking {taking}; {passes}"
        ));
    }
    Ok((timing, passed.to_vec()))
}

/// Holds parameter `name` to the rules a declared name follows, and to no reserved word at
/// all (§2.5): a config writes it as a local. `owner` names where it is declared.
fn param_name(name: &str, owner: &str) -> Result<(), String> {
    declared("parameter", name, owner)?;
    if is_reserved_word(name) {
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
            if !is_identifier(word) {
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
    let lexed = lex(text);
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
