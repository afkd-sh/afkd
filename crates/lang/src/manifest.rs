//! The proto 2 plugin manifest (lang-v2 §16.2-§16.4, `docs/plugins.md`): its typed
//! tables read into [`PluginSchema`], the checker's schema interface; the header is the
//! app's discovery's. [`read`] also holds the rules that make a manifest usable by a
//! config, so each is an install refusal too: every declared name must be spellable in a
//! config, a trigger kind owns the signatures of its run slots, an action's `returns` names
//! a handle type the manifest declares, and a plugin's kinds, actions, withables and handle
//! types share one namespace. It names no tracker. [`read_agent`] reads the manifest of an
//! agent kind, a plugin's header with an `[agent]` table, into its declaration.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::ast::{AGENT_CALL, AGENT_CALL_SUFFIX};
use crate::consts::Value;
use crate::float::Float;
use crate::lexer::{duration_ms, is_identifier, Keyword};
use crate::naming::Case;
use crate::package::PluginShape;
use crate::parser::{RETIRED_ITEM_TYPES, RETIRED_STR};
use crate::resolve::is_reserved_word;
use crate::schema::{
    self, CallSchema, HandleSchema, Key, KindSchema, MapKeys, ParamSchema, ParamType, PluginSchema,
    Schema, SlotParam, SlotSig, Timing, ValueType, HANDLE_CORE,
};
use crate::types::{article, worker_type, Type, AGENT_TYPES};

pub use agent::read_agent;

mod agent;

/// The v2 tables of a manifest, read from the same text as its header. Unknown fields are
/// tolerated, as in the header's `Manifest`.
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

/// One `[[value]]` table, read only for its `name`, which the refusal names: a plugin exposes
/// no values, so the rest of it, whatever its shape, is not looked at.
#[derive(Debug, Deserialize)]
struct ValueDecl {
    name: String,
}

/// One `[[action]]` or `[[withable]]` table: `returns` is an action's.
#[derive(Debug, Deserialize)]
struct CallDecl {
    name: String,
    #[serde(default)]
    param: Vec<SettingDecl>,
    /// The handle type the action gives back, by its bare name.
    #[serde(default)]
    returns: Option<String>,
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
}

/// The `type` spellings, for the fault naming them.
const TYPES: &str = "int, float, bool, str, duration, enum, List[T] or Map[T]";

/// Reads the v2 tables of the manifest `text` of plugin `install` (`@scope/leaf`), whose
/// header declares `shape`, or returns the one-line problem that refuses it.
///
/// # Errors
///
/// Returns the one-line problem that refuses `text`: TOML that does not parse, or tables that
/// `shape` or the manifest format does not allow.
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
    if manifest.config.is_some() && shape == PluginShape::ConfPack {
        return Err(format!(
            "declares a `[config]` table, but its shape is `{shape}`; only a `companion` or a \
             `provider` has a config file"
        ));
    }

    let leaf = install.rsplit('/').next().unwrap_or(install);
    if leaf == "_" {
        return Err(
            "has the leaf `_`, the discard name; a config names a proto 2 plugin by its leaf"
                .to_owned(),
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
                    .to_owned(),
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
        let written = if decl.main {
            leaf.to_owned()
        } else {
            format!("{leaf}.{}", decl.name)
        };
        let role = if worker {
            schema.workers.insert(decl.name.clone(), kind);
            "agent"
        } else {
            schema.triggers.insert(decl.name.clone(), kind);
            "service"
        };
        listing.push(format!("{role} {written}"));
    }
    // afkd reserves each worker kind's agent and reply type names (§9.3), so no handle type
    // may.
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
                    "declares handle type `{name}`, which afkd reserves for worker kind \
                     `{kind}`'s {what} type; name the handle type otherwise"
                ));
            }
        }
    }
    for decl in &manifest.action {
        declared("action", &decl.name, "")?;
        afkd_call(&schema, "action", &decl.name)?;
        claim(&mut names, &decl.name, "action")?;
        let call = read_call(decl, "action", &handles)?;
        schema.actions.insert(decl.name.clone(), call);
        listing.push(format!("action {leaf}.{}", decl.name));
    }
    for decl in &manifest.withable {
        declared("withable", &decl.name, "")?;
        afkd_call(&schema, "withable", &decl.name)?;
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

    // Last, so a manifest that also breaks a rule above reports that rule.
    if !manifest.value.is_empty() {
        let names: Vec<String> = manifest.value.into_iter().map(|decl| decl.name).collect();
        return Err(values_refusal(&names));
    }

    Ok(Manifest { schema, listing })
}

/// Refuses `name` for a manifest's `what` (an action or a withable) when afkd gives the
/// plugin a call of that name: `<leaf>.session(…)` makes a session (§9.5), and
/// `<leaf>.agent(…)` and `<leaf>.<kind>_agent(…)` make agents of `schema`'s worker kinds (§9.1).
fn afkd_call(schema: &PluginSchema, what: &str, name: &str) -> Result<(), String> {
    let makes = if name == crate::stdlib::SESSION {
        "a session".to_owned()
    } else if name == AGENT_CALL {
        "an agent".to_owned()
    } else if let Some(kind) = name
        .strip_suffix(AGENT_CALL_SUFFIX)
        .filter(|kind| schema.workers.contains_key(*kind))
    {
        format!("an agent of worker kind `{kind}`")
    } else {
        return Ok(());
    };
    Err(format!(
        "declares {what} `{name}`, which afkd provides as the call that makes {makes}; name \
         the {what} otherwise"
    ))
}

/// Why a manifest that declares the `[[value]]`s `names` is refused: a plugin exposes no
/// values (§16.3), so "myself" is a parameter's default or an action of its own.
fn values_refusal(names: &[String]) -> String {
    let names: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
    format!(
        "declares `[[value]]` {}, but plugins expose no values; give \"myself\" as an \
         action parameter's `default`, or as an action that takes no argument",
        names.join(", ")
    )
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
        None => "start it with a letter".to_owned(),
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
    match names.insert(name.to_owned(), what) {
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
            install: self.install.to_owned(),
            name: name.to_owned(),
        })
    }

    /// `; its handle types are Card, Pull_Request`, or `; it declares no handle types`: the
    /// tail of a fault naming a handle type the manifest does not declare.
    fn declared_tail(&self) -> String {
        if self.declared.is_empty() {
            "; it declares no handle types".to_owned()
        } else {
            let names: Vec<&str> = self.declared.keys().map(String::as_str).collect();
            format!("; its handle types are {}", names.join(", "))
        }
    }

    /// ` or a handle type it declares (Card, Pull_Request)`, or nothing when it declares
    /// none: the tail of a fault listing what a `type` may be.
    fn listed(&self) -> String {
        if self.declared.is_empty() {
            String::new()
        } else {
            let names: Vec<&str> = self.declared.keys().map(String::as_str).collect();
            format!(" or a handle type it declares ({})", names.join(", "))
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
fn read_kind(decl: &KindDecl, handles: &Handles<'_>) -> Result<(KindSchema, bool), String> {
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
        if !worker && reserved.key(key).is_some() {
            Err(format!(
                "declares `{key}`{owner}, a key every service has (lang-v2 §12.1); a trigger \
             kind cannot redeclare it"
            ))
        } else {
            Ok(())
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
        let reserved = match field.name.as_str() {
            "value" => Some(
                "which every reply has: the plugin's answer; a worker kind declares only the \
                 fields beyond it",
            ),
            "duration" => Some("which afkd reads off the agent: what its sends took this run"),
            "error" | "ok" => Some("which no reply has: a failed call is the call's .err"),
            "text" => Some("which no reply has: a reply's answer is its value"),
            _ => None,
        };
        if let Some(reason) = reserved {
            return Err(format!(
                "declares reply field `{}`{owner}, {reason}",
                field.name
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
    handles: &Handles<'_>,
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
                None => "no `when`".to_owned(),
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
                            ", or a handle type it declares, and it declares none".to_owned()
                        }
                        listed => listed,
                    }
                )
            })?,
        };
        params.push(SlotParam::new(&param.name, ty));
    }

    // What afkd passes, by position (lang-v2 §12.6), the item, when the kind claims one,
    // standing in as `Unknown` for whatever its handle type is.
    let want = schema::hook_params(timing, claims.then_some(Type::Unknown));
    let fits = |ty: &Type, want: &Type| match want {
        Type::Unknown => matches!(ty, Type::Handle { .. }),
        want => ty == want,
    };
    let shaped =
        params.len() == want.len() && params.iter().zip(&want).all(|(p, w)| fits(&p.ty, &w.ty));
    if !shaped {
        let wanted: Vec<String> = want
            .iter()
            .map(|param| match &param.ty {
                Type::Unknown => "its item's handle".to_owned(),
                ty => ty.to_string(),
            })
            .collect();
        let when = match timing {
            Timing::Run => "`on_run`",
            Timing::PostRun => "a slot run after the run",
            _ => "a slot run before the run",
        };
        let kind = if claims {
            "a claiming kind"
        } else {
            "a kind that claims nothing"
        };
        let taking = if params.is_empty() {
            "no parameters".to_owned()
        } else {
            SlotSig::new(timing, params).shown()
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
    Ok((timing, params))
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
/// of them all: the item the call acts on (§16.3). An action's `returns` names a handle type
/// the manifest declares; a withable returns an `afkd.Scope`, so it names none.
fn read_call(decl: &CallDecl, what: &str, handles: &Handles<'_>) -> Result<CallSchema, String> {
    let returns = match &decl.returns {
        None => None,
        Some(_) if what == "withable" => {
            return Err(format!(
                "declares withable `{}` with `returns`; only an action returns a handle",
                decl.name
            ))
        }
        Some(name) => Some(handles.get(name).ok_or_else(|| {
            format!(
                "declares {what} `{}` returning `{name}`, a type plugin {} does not declare{}",
                decl.name,
                handles.install,
                handles.declared_tail()
            )
        })?),
    };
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
    Ok(CallSchema { params, returns })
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
        Some("with `named_only`".to_owned())
    } else if param.default.is_some() {
        Some("with a `default`".to_owned())
    } else if param.values.is_some() {
        Some("with `values`".to_owned())
    } else if !param.required {
        Some("without `required`".to_owned())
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
/// `enums` is, as a type or a `List[…]`'s item. `handles` ends the list of what a type may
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
    // Report a retired word as its rename, ahead of what else is wrong: the text type's, or
    // an item type's before one word in brackets. The fix writes every retired word anew.
    let item = |word: &str| {
        RETIRED_ITEM_TYPES
            .iter()
            .find(|(old, _)| *old == word)
            .map(|(_, new)| *new)
    };
    let text = |word| if word == RETIRED_STR { "str" } else { word };
    let renamed = match inner {
        _ if outer == RETIRED_STR => Some((RETIRED_STR, "str", "str".to_owned())),
        Some(inner) if !inner.contains('[') => {
            let fixed = format!("{}[{}]", item(outer).unwrap_or(outer), text(inner));
            match item(outer) {
                Some(new) => Some((outer, new, fixed)),
                None if inner == RETIRED_STR => Some((RETIRED_STR, "str", fixed)),
                None => None,
            }
        }
        _ => None,
    };
    if let Some((old, new, fixed)) = renamed {
        return Err(format!(
            "type `{ty}`; `{old}` is `{new}` now: write `{fixed}`"
        ));
    }
    let scalar = |word: &str| -> Option<ValueType> {
        Some(match word {
            "int" => ValueType::Int {
                min: i64::MIN,
                max: i64::MAX,
            },
            "float" => ValueType::Float,
            "bool" => ValueType::Bool,
            "str" => ValueType::string(),
            "duration" => ValueType::Duration,
            _ => return None,
        })
    };
    let unknown = || {
        let mut takes = if enums {
            TYPES.to_owned()
        } else {
            TYPES.replace(", enum", "")
        };
        if !handles.is_empty() {
            takes = takes.replace(" or Map[T]", ", Map[T]") + handles;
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
    let is_enum = outer == "enum" || (outer == "List" && inner == Some("enum"));
    if values.is_some() && !(enums && is_enum) {
        return Err(format!("`values`, but its type `{ty}` is not an enum"));
    }
    match (outer, inner) {
        ("enum", None) if enums => enum_of(values),
        ("List", Some("enum")) if enums => Ok(ValueType::list(enum_of(values)?)),
        ("List", Some(item)) => scalar(item).map(ValueType::list).ok_or_else(unknown),
        ("Map", Some(item)) => scalar(item)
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
