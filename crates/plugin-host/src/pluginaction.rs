//! Plugin actions bound against the manifest that declares them: the typing half of the
//! `call` request, the authority on what crosses the wire when the call runs. Positional
//! arguments fill positional parameters in order and named ones by name; an absent one takes
//! its default; a surplus, a duplicate or a missing required one is a fault. `args` is a JSON
//! object keyed by parameter, and a value of the wrong type is a fault here rather than
//! something the plugin must refuse. A handle argument is `{"id":…,"key":…}`, so the call acts
//! on the handle passed, never an implied claim. A run argument, the run the calling slot was
//! passed, is the four facts that name it, `{"machine":…,"service":…,"instance":…,"id":…}`: its
//! `scratch_dir` is a path on this machine and stays here. A withable binds the same way, once,
//! and is sent as an [`ENTER`] before its block and an [`EXIT`] after.
//!
//! The reply is typed here too. An action whose manifest names a handle type as what it
//! `returns` answers ok with the handle it made,
//! `{"ok":true,"handle":{"id":…,"key":…,"fields":{…}}}`, typed against the handle type as a
//! unit a trigger hands over is. One that returns a list of a handle type answers with
//! `handles`, an array of handles each written as `handle` is and each typed the same way;
//! one that returns any other type, a `str`, a `list[str]` or one of the plugin's enums or
//! structs, answers with its `value`. A reply that breaks the manifest, an ok one with no
//! `handle`, `handles` or `value`, or one that is not of its type, is malformed: one bad
//! element makes the whole reply so. A `handle`, `handles` or `value` on a refusal or from an
//! action that returns none is ignored.
//!
//! A plugin's enum member crosses as its name, and its struct as an object holding every
//! field, defaults filled (reference §13.6), a field that holds a struct as a nested object,
//! typed at every depth. A fault about a value whose type holds a struct names the path to
//! what is wrong, `message.chat.id`, from the field or the `value` it was found in, and never
//! quotes the value, so it cannot print a secret.
//!
//! `nil` crosses as `null`, and only where the manifest writes the type `T?`: an argument
//! `nil` is sent as `null`, while a named-only parameter the call leaves out, with no
//! `default`, is no key of `args` at all, so a plugin tells a field to clear from a field to
//! keep. A handle field sent as `null` reads `nil` when its type is optional and is malformed
//! otherwise; one left out is unsent. An action that returns a `T?` answers `nil` with a
//! `null` or absent `handle` or `value`. A `time.Time` crosses as an integer of unix
//! milliseconds ([`afkd_lang::schema::wire`]).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use afkd_engine::action::Made;
use afkd_engine::payload::Item;
use afkd_lang::schema::wire::{
    read_json, to_json, typed_fields, FieldFault, JsonFault, JsonFaultKind,
};
use afkd_lang::schema::{holds_secrets, typed_secrets, CallSchema, ParamSchema, ParamType};
use afkd_lang::types::Type;
use afkd_lang::{PluginSchema, Secrets, Value, ValueType};

use crate::pluginworker::clipped;

/// The longest `key` a plugin hands over, a unit's or a made handle's: a journal key and
/// the claim, neither a path.
pub(crate) const MAX_KEY: usize = 256;

/// The `args` object of a `call` request for `action` of `plugin`, installed as `install`,
/// with the secrets it holds. `Err` is a config fault: an undeclared action, or arguments that
/// do not [`bind`].
pub(crate) fn call_args(
    install: &str,
    plugin: &str,
    schema: Option<&PluginSchema>,
    action: &str,
    args: Vec<(Option<String>, Value)>,
) -> Result<Bound, String> {
    let declared = schema
        .and_then(|schema| schema.actions.get(action))
        .ok_or_else(|| {
            format!("{install}.{action}: plugin `{plugin}` declares no action {action}")
        })?;
    bind(install, action, declared, args)
}

/// The request that asks a plugin to set a withable's scope up.
pub(crate) const ENTER: &str = "enter";
/// The request that asks a plugin to tear a withable's scope down.
pub(crate) const EXIT: &str = "exit";

/// An [`ENTER`] or [`EXIT`] request: the withable and its bound arguments. `proto`,
/// `settings` and `state_dir` ride only on an `enter` that starts a child for the scope.
#[derive(Debug, Serialize)]
pub(crate) struct ScopeRequest<'a> {
    pub(crate) call: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) proto: Option<u32>,
    pub(crate) withable: &'a str,
    pub(crate) args: &'a serde_json::Map<String, serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) settings: Option<&'a serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) state_dir: Option<&'a str>,
}

/// The `args` object of the scope requests for `withable`, bound as [`call_args`] binds an
/// action's.
pub(crate) fn scope_args(
    install: &str,
    plugin: &str,
    schema: Option<&PluginSchema>,
    withable: &str,
    args: Vec<(Option<String>, Value)>,
) -> Result<Bound, String> {
    let declared = schema
        .and_then(|schema| schema.withables.get(withable))
        .ok_or_else(|| {
            format!("{install}.{withable}: plugin `{plugin}` declares no withable {withable}")
        })?;
    bind(install, withable, declared, args)
}

/// The `call` reply, also a scope request's: whether the plugin did it, why not, and the
/// handle, the handles or the value a returning action made. Its `Debug` says whether a
/// value came, never what it holds, which may be a secret.
#[derive(Deserialize)]
pub(crate) struct CallReply {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    handle: Option<WireHandle>,
    #[serde(default)]
    handles: Option<Vec<WireHandle>>,
    #[serde(default)]
    value: Option<serde_json::Value>,
}

impl std::fmt::Debug for CallReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallReply")
            .field("ok", &self.ok)
            .field("error", &self.error)
            .field("handle", &self.handle)
            .field("handles", &self.handles)
            .field("value", &self.value.is_some())
            .finish()
    }
}

/// A call's `args` object, bound against its manifest, and the text of each plugin struct's
/// `secret` field the arguments hold.
pub(crate) type Bound = (serde_json::Map<String, serde_json::Value>, Secrets);

/// A handle a returning action made, as the plugin wrote it: the `id`, `key` and `fields` of
/// a unit a trigger hands over.
#[derive(Debug, Deserialize)]
struct WireHandle {
    id: String,
    /// Defaults to the `id` when absent.
    #[serde(default)]
    key: Option<String>,
    /// Its fields beyond `id` and `key`, by name, before they are typed.
    #[serde(default)]
    fields: serde_json::Map<String, serde_json::Value>,
}

/// What an action names as `returns`, which its reply is typed against.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Returns<'a> {
    /// A handle type, or a list of one: the reply's `handle`, or its `handles`.
    Handle {
        /// The plugin's install name, `@acme/chat`: who a field left out was owed by.
        install: &'a str,
        /// The handle type's name, `Message`.
        name: &'a str,
        /// Its declared fields beyond `id` and `key`.
        fields: &'a BTreeMap<String, ValueType>,
        /// The action returns a list of the handle type, so it answers with `handles`.
        many: bool,
        /// Whether it is `Message?`, so an ok reply with no `handle` is `nil`.
        optional: bool,
    },
    /// Any type but a handle type or a list of one, a scalar, a list, a map or one of the
    /// plugin's enums or structs: the reply's `value`.
    Value {
        /// What the value is.
        ty: &'a ValueType,
    },
}

impl<'a> Returns<'a> {
    /// What `action` of `schema`, installed as `install`, returns: `None` for an action that
    /// names no `returns`, or that `schema` does not declare.
    pub(crate) fn of(install: &'a str, schema: &'a PluginSchema, action: &str) -> Option<Self> {
        let (handle, many, optional) = match schema.actions.get(action)?.returns.as_ref()? {
            ParamType::Value(ty) => return Some(Self::Value { ty }),
            ParamType::Handle(Type::List(item)) => (&**item, true, false),
            ParamType::Handle(Type::Optional(handle)) => (&**handle, false, true),
            ParamType::Handle(handle) => (handle, false, false),
            // `read_returns` never builds one: only a parameter takes the run.
            ParamType::Run(_) => return None,
        };
        let Type::Handle { name, .. } = handle else {
            return None;
        };
        Some(Self::Handle {
            install,
            name,
            fields: &schema.handles.get(name)?.fields,
            many,
            optional,
        })
    }

    /// Adds to `out` the text of each `secret` field `made`, what a call of an action
    /// returning this made, holds: a returned value's, at any depth, and a returned handle's
    /// own fields', where one is a struct.
    pub(crate) fn secrets(&self, made: &Made, out: &mut Secrets) {
        match (self, made) {
            (Self::Value { ty }, Made::Value(Some(value))) => typed_secrets(value, ty, out),
            (Self::Handle { fields, .. }, Made::Handle(Some(item))) => {
                fields_secrets(sent(&item.fields), fields, out);
            }
            (Self::Handle { fields, .. }, Made::Handles(Some(items))) => {
                for item in items {
                    fields_secrets(sent(&item.fields), fields, out);
                }
            }
            _ => {}
        }
    }

    /// `wire`, a handle the reply carried, typed as handle type `name` of `install`: every
    /// declared field `Some` as sent or `None` left out. `subject` names it in a fault, as in
    /// ``it answered `send` with a handle``. `Err` names how it breaks the manifest.
    fn item(
        subject: &str,
        wire: WireHandle,
        install: &str,
        name: &str,
        fields: &BTreeMap<String, ValueType>,
    ) -> Result<Item, String> {
        check_key(subject, "id", &wire.id)?;
        // An absent `key` defaults to the `id`, as a unit's does.
        let key = wire.key.unwrap_or_else(|| wire.id.clone());
        check_key(subject, "key", &key)?;
        let mut sent = typed_fields(&wire.fields, fields).map_err(|fault| match fault {
            FieldFault::Undeclared(field) => format!(
                "{subject} with field `{field}`, which handle type `{name}` does not declare"
            ),
            FieldFault::Mistyped {
                name,
                json,
                ty,
                fault,
            } => {
                if ty.names_struct() {
                    format!("{subject} whose field {}", fault_clause(name, &fault))
                } else {
                    format!(
                        "{subject} whose field `{name}` is {}, and its manifest declares it {}",
                        clipped(json),
                        spelled(ty)
                    )
                }
            }
        })?;
        Ok(Item {
            id: wire.id,
            key,
            fields: fields
                .keys()
                .map(|name| (name.clone(), sent.remove(name)))
                .collect(),
            plugin: install.to_owned(),
            handle: name.to_owned(),
        })
    }
}

/// How a call ended, as its reply tells it: whether the plugin did it, why not, and what
/// it made.
pub(crate) type Ended = (bool, String, Made);

/// What a call of an action returning `returns` made when no reply came, or none that
/// reads: nothing, and no handle, handles or value where the action returns them.
pub(crate) fn unmade(returns: Option<Returns<'_>>) -> Made {
    match returns {
        None => Made::Nothing,
        Some(Returns::Handle { many: false, .. }) => Made::Handle(None),
        Some(Returns::Handle { many: true, .. }) => Made::Handles(None),
        Some(Returns::Value { .. }) => Made::Value(None),
    }
}

impl CallReply {
    /// The call of `action`, which returns `returns`, as it ended: `(ok, error, made)`, the
    /// handle, each of the handles or the value typed when the action returns them and did
    /// it.
    ///
    /// # Errors
    ///
    /// Returns, as the message, how the reply breaks the manifest: an ok reply from a
    /// returning action with no `handle`, `handles` or `value`, or one that is not of its
    /// type.
    pub(crate) fn ended(
        mut self,
        action: &str,
        returns: Option<Returns<'_>>,
    ) -> Result<Ended, String> {
        let handle = self.handle.take();
        let handles = self.handles.take();
        let value = self.value.take();
        let (ok, error) = self.verdict();
        let made = match returns {
            None => Made::Nothing,
            Some(returns) if !ok => unmade(Some(returns)),
            Some(Returns::Handle { optional: true, .. }) if handle.is_none() => {
                Made::Value(Some(Value::Nil))
            }
            Some(Returns::Handle {
                install,
                name,
                fields,
                many,
                ..
            }) => {
                let missing = |field| {
                    format!(
                        "it answered `{action}` with no `{field}`, and its manifest says it \
                         returns a {}",
                        if many {
                            format!("list[{name}]")
                        } else {
                            name.to_owned()
                        }
                    )
                };
                if many {
                    let handles = handles.ok_or_else(|| missing("handles"))?;
                    let items = handles.into_iter().enumerate().map(|(i, handle)| {
                        let subject = format!("it answered `{action}` with `handles[{i}]`");
                        Returns::item(&subject, handle, install, name, fields)
                    });
                    Made::Handles(Some(items.collect::<Result<_, _>>()?))
                } else {
                    let handle = handle.ok_or_else(|| missing("handle"))?;
                    let subject = format!("it answered `{action}` with a handle");
                    Made::Handle(Some(Returns::item(
                        &subject, handle, install, name, fields,
                    )?))
                }
            }
            Some(Returns::Value {
                ty: ValueType::Optional(..),
            }) if value.is_none() => Made::Value(Some(Value::Nil)),
            Some(Returns::Value { ty }) => {
                let json = value.ok_or_else(|| {
                    format!(
                        "it answered `{action}` with no `value`, and its manifest says it \
                         returns {}",
                        with_article(&spelled(ty))
                    )
                })?;
                let value = read_json(&json, ty).map_err(|fault| {
                    if ty.names_struct() {
                        format!(
                            "it answered `{action}` with a `value` whose {}",
                            fault_clause("value", &fault)
                        )
                    } else {
                        format!(
                            "it answered `{action}` with a `value` of {}, and its manifest says \
                             it returns {}",
                            clipped(&json),
                            with_article(&spelled(ty))
                        )
                    }
                })?;
                Made::Value(Some(value))
            }
        };
        Ok((ok, error, made))
    }

    /// The call's `(ok, error)`; a refusal with no text of its own reads as a plain refusal.
    pub(crate) fn verdict(self) -> (bool, String) {
        self.verdict_or("the plugin refused the action")
    }

    /// A scope request's answer: `Err` the plugin's refusal text, or `refused`.
    pub(crate) fn agreed(self, refused: &str) -> Result<(), String> {
        match self.verdict_or(refused) {
            (true, _) => Ok(()),
            (false, error) => Err(error),
        }
    }

    /// [`verdict`](Self::verdict), `refused` the text of a refusal that gave none.
    fn verdict_or(self, refused: &str) -> (bool, String) {
        match self {
            Self { ok: true, .. } => (true, String::new()),
            Self {
                ok: false, error, ..
            } => (
                false,
                error
                    .filter(|error| !error.is_empty())
                    .unwrap_or_else(|| refused.to_owned()),
            ),
        }
    }
}

/// The rule a handed-over `key` and `thread` share, and a made handle's `id` and `key`:
/// not empty, bounded by [`MAX_KEY`], no control characters. `subject` opens the fault,
/// `it handed over a unit`.
///
/// # Errors
///
/// Returns, as the message, which part of the rule `value` breaks.
pub(crate) fn check_key(subject: &str, field: &str, value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > MAX_KEY {
        return Err(format!(
            "{subject} whose `{field}` is empty or longer than {MAX_KEY} characters"
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(format!(
            "{subject} whose `{field}` carries a control character: `{}`",
            value.escape_debug()
        ));
    }
    Ok(())
}

/// `args` bound to `schema`'s parameters: the `args` object of `install.action`'s call, with
/// the text of each plugin struct's `secret` field it holds, defaults included.
pub(crate) fn bind(
    install: &str,
    action: &str,
    schema: &CallSchema,
    args: Vec<(Option<String>, Value)>,
) -> Result<Bound, String> {
    let fault = |problem: String| format!("{install}.{action}: {problem}");
    let mut positional = schema.params.iter().filter(|param| !param.named_only);
    let mut bound = serde_json::Map::new();
    let mut secrets = Secrets::default();
    for (name, value) in args {
        let param = match &name {
            None => positional.next().ok_or_else(|| {
                let n = schema.params.iter().filter(|p| !p.named_only).count();
                let noun = if n == 1 { "argument" } else { "arguments" };
                fault(format!("takes {n} positional {noun}, and was given more"))
            })?,
            Some(name) => schema
                .params
                .iter()
                .find(|param| &param.name == name)
                .ok_or_else(|| fault(format!("has no parameter {name}")))?,
        };
        if bound.contains_key(&param.name) {
            return Err(fault(format!("parameter {} is passed twice", param.name)));
        }
        bound.insert(param.name.clone(), arg_json(param, &value).map_err(fault)?);
        param_secrets(param, &value, &mut secrets);
    }
    for param in &schema.params {
        if bound.contains_key(&param.name) {
            continue;
        }
        match &param.default {
            Some(default) => {
                bound.insert(param.name.clone(), arg_json(param, default).map_err(fault)?);
                param_secrets(param, default, &mut secrets);
            }
            None if param.required => {
                return Err(fault(format!("parameter {} is required", param.name)))
            }
            None => {}
        }
    }
    Ok((bound, secrets))
}

/// Adds to `out` the text of each `secret` field `value`, an argument of `param`, holds.
fn param_secrets(param: &ParamSchema, value: &Value, out: &mut Secrets) {
    if let ParamType::Value(ty) = &param.ty {
        typed_secrets(value, ty, out);
    }
}

/// `value` as `param`'s JSON, or why it is not one. A value of a type that may hold a secret
/// is never quoted.
fn arg_json(param: &ParamSchema, value: &Value) -> Result<serde_json::Value, String> {
    let (json, takes) = match (&param.ty, value) {
        (ParamType::Value(ty), value) => (to_json(value, ty), spelled(ty)),
        (
            ParamType::Handle(ty @ Type::Optional(_)) | ParamType::Run(ty @ Type::Optional(_)),
            Value::Nil,
        ) => (Some(serde_json::Value::Null), ty.to_string()),
        (ParamType::Handle(ty), value) => (handle_json(value), ty.to_string()),
        (ParamType::Run(ty), value) => (run_json(value), ty.to_string()),
    };
    json.ok_or_else(|| match &param.ty {
        ParamType::Value(ty) if holds_secrets(ty) => format!(
            "parameter {} takes {}, and was given a value that is not one",
            param.name,
            with_article(&takes)
        ),
        _ => format!(
            "parameter {} takes {takes}, and was given {value}",
            param.name
        ),
    })
}

/// A handle as the wire names it, `{"id":…,"key":…}`, or `None` when `value` is not one.
fn handle_json(value: &Value) -> Option<serde_json::Value> {
    let Value::Map(fields) = value else {
        return None;
    };
    let text = |name: &str| match fields.get(name) {
        Some(Value::Str(text)) => Some(text.clone()),
        _ => None,
    };
    Some(serde_json::json!({"id": text("id")?, "key": text("key")?}))
}

/// A run as the wire names it, `{"machine":…,"service":…,"instance":…,"id":…}`, or `None`
/// when `value` is not one. Its `scratch_dir` is left out.
fn run_json(value: &Value) -> Option<serde_json::Value> {
    let Value::Map(fields) = value else {
        return None;
    };
    let text = |name: &str| match fields.get(name) {
        Some(Value::Str(text)) => Some(text.clone()),
        _ => None,
    };
    Some(serde_json::json!({
        "machine": text("machine")?,
        "service": text("service")?,
        "instance": text("instance")?,
        "id": text("id")?,
    }))
}

/// What is wrong, as `fault` says, in a value `root` names: a field's name, `args.workspace` or
/// `value`, whose type holds one of the plugin's structs. It leads with the full path, so a fault
/// is led by `whose` or `whose field` and names the value without quoting any of it, so it
/// cannot print a secret: ``` `message.chat.id` is not an int ```, ``` `value.api_key` is
/// missing ```, ``` `value.team` is a field its type does not declare ```. A value that is not
/// the container it should be is named by that container, ``` `value` is not a
/// list[tracker.Workspace] ```.
pub(crate) fn fault_clause(root: &str, fault: &JsonFault) -> String {
    let at = fault.rooted(root);
    match (&fault.kind, &fault.expected) {
        (JsonFaultKind::Missing, _) => format!("`{at}` is missing"),
        (JsonFaultKind::Undeclared, _) => format!("`{at}` is a field its type does not declare"),
        (JsonFaultKind::Mistyped, Some(ty)) => {
            format!("`{at}` is not {}", with_article(&spelled(ty)))
        }
        (JsonFaultKind::Mistyped, None) => format!("`{at}` is not of its type"),
    }
}

/// Adds to `out` the text of each `secret` field the handle fields `sent` hold, a value of the
/// type `declared` gives its name, at any depth.
pub(crate) fn fields_secrets<'a>(
    sent: impl IntoIterator<Item = (&'a String, &'a Value)>,
    declared: &BTreeMap<String, ValueType>,
    out: &mut Secrets,
) {
    for (name, value) in sent {
        if let Some(ty) = declared.get(name) {
            typed_secrets(value, ty, out);
        }
    }
}

/// The fields a handle was sent with: those not left out.
fn sent(fields: &BTreeMap<String, Option<Value>>) -> impl Iterator<Item = (&String, &Value)> {
    fields
        .iter()
        .filter_map(|(name, value)| Some((name, value.as_ref()?)))
}

/// `text`, a type as [`spelled`] writes it, with its article: `a str`, `an int`.
pub(crate) fn with_article(text: &str) -> String {
    let vowel = text.starts_with(['a', 'e', 'i', 'o', 'u']);
    format!("{} {text}", if vowel { "an" } else { "a" })
}

/// How a fault names type `ty`: `str`, `list[int]`, `one of Top, Bottom`, `tracker.Priority`,
/// `time.Time?`, `nil or one of Top, Bottom`.
pub(crate) fn spelled(ty: &ValueType) -> String {
    let words = |words: &[String]| format!("one of {}", words.join(", "));
    match ty {
        ValueType::Optional(item, _) => match &**item {
            ValueType::Enum(_) | ValueType::Or(..) => format!("nil or {}", spelled(item)),
            item => format!("{}?", spelled(item)),
        },
        ValueType::Enum(values) => words(values),
        ValueType::Or(base, values) => format!("{} or {}", spelled(base), words(values)),
        ValueType::List(item) => format!("list[{}]", spelled(item)),
        ValueType::Map(item, keys) => format!("map[{}, {}]", keys.key_type(), spelled(item)),
        other => other
            .ty()
            .map_or_else(|| "a value no plugin takes".to_owned(), |ty| ty.to_string()),
    }
}

/// A plugin's settings as JSON: what is `written`, typed by `schema`, defaults filled; a key
/// with neither, or one the schema lacks, is omitted. For a companion's `hello`, a provider's
/// calls and a plugin agent's `run`. A value that does not fit its key is omitted rather than
/// a panic, though the checker makes that unreachable.
#[must_use]
pub fn typed_settings(
    schema: Option<&afkd_lang::schema::Schema>,
    written: &[(String, afkd_lang::ir::SettingValue)],
) -> serde_json::Value {
    let mut settings = serde_json::Map::new();
    for key in schema.map_or_default(|s| s.keys.as_slice()) {
        let value = match written.iter().find(|(name, _)| *name == key.name) {
            Some((_, value)) => setting_value(value),
            None => key.default.clone(),
        };
        if let Some(json) = value.and_then(|v| to_json(&v, &key.ty)) {
            settings.insert(key.name.clone(), json);
        }
    }
    serde_json::Value::Object(settings)
}

/// A settings-file value as [`to_json`] types it; `None` for what a file cannot
/// hold.
fn setting_value(value: &afkd_lang::ir::SettingValue) -> Option<Value> {
    use afkd_lang::ir::SettingValue;
    Some(match value {
        SettingValue::Value(value) => value.clone(),
        SettingValue::Word(word) => Value::Str(word.clone()),
        SettingValue::List(items) => {
            Value::List(items.iter().map(setting_value).collect::<Option<_>>()?)
        }
        SettingValue::Tree(settings) => Value::Map(
            settings
                .entries
                .iter()
                .map(|s| Some((s.key.clone(), setting_value(&s.value)?)))
                .collect::<Option<_>>()?,
        ),
        SettingValue::Jitter(..)
        | SettingValue::Ref(_)
        | SettingValue::Place(..)
        | SettingValue::Instances(_)
        | SettingValue::Code(_) => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_lang::fence::{build_tree, Plugins, StandIn, ENTRY_FILE};
    use afkd_lang::schema::wire::from_json;
    use afkd_lang::schema::{HandleSchema, MapKeys};
    use afkd_lang::{Entries, PluginShape};
    use serde_json::json;

    /// The settings the provider `@local/opt`, installed from `manifest`, is sent when its
    /// settings file holds `file` beside the entry file `daemon`: the file as the IR builder
    /// reads it, typed as a provider's calls type it.
    fn sent_settings(daemon: &str, manifest: &str, file: &str) -> serde_json::Value {
        let config = afkd_lang::manifest::read(manifest, "@local/opt", PluginShape::Provider)
            .expect("the manifest reads")
            .schema
            .config;
        let opt = StandIn {
            install: "@local/opt".into(),
            shape: PluginShape::Provider,
            manifest: manifest.to_owned(),
            skills: Vec::new(),
        };
        let plugins = Plugins::new(&[opt], &[]).expect("the stand-in installs");
        let files = [
            (ENTRY_FILE.to_owned(), daemon.to_owned()),
            ("plugins/@local/opt.afk".to_owned(), file.to_owned()),
        ];
        let (found, program) = build_tree(&files, &plugins, &|_| None, None);
        let program = program.unwrap_or_else(|| panic!("{file}: {found:#?}"));
        let written: Vec<_> = program.provider_configs[0]
            .settings
            .entries
            .iter()
            .map(|setting| (setting.key.clone(), setting.value.clone()))
            .collect();
        typed_settings(config.as_ref(), &written)
    }

    #[test]
    fn a_settings_files_word_reaches_the_plugin_as_its_name_however_it_is_listed() {
        // A provider's settings file (reference §2.4, §13.9): a bare word, in an optional key,
        // an `enum?`, an optional list and a map's entries, is sent as the member's name, and
        // a lone item of the list as a list of one.
        const DAEMON: &str = include_str!(
            "../../lang/tests/conformance/config_files/a_provider_config_file_takes_each_word_bare/daemon.afk"
        );
        const MANIFEST: &str = include_str!(
            "../../lang/tests/conformance/config_files/a_provider_config_file_takes_each_word_bare/plugins/@local/opt/afkd-plugin.toml"
        );
        let sent = |file: &str| sent_settings(DAEMON, MANIFEST, file);
        let both = json!({
            "floor": "High",
            "mode": "Fast",
            "level": ["High", "Low"],
            "weights": { "web": "Urgent", "docs — 日本": "Low" },
        });
        for file in [
            "floor High\nmode Fast\nlevel High, Low\nweights { web: Urgent, \"docs — 日本\": Low }\n",
            "floor High\nmode Fast\nlevel [ High, Low ]\nweights { web: Urgent, \"docs — 日本\": Low }\n",
        ] {
            assert_eq!(sent(file), both, "{file}");
        }
        for file in ["level High\n", "level [ High ]\n"] {
            assert_eq!(sent(file)["level"], json!(["High"]), "{file}");
        }
    }

    #[test]
    fn a_settings_files_nil_reaches_the_plugin_as_null_over_any_default() {
        // A provider's settings file (reference §2.6, §13.9): a key whose type is optional,
        // written `nil`, is sent as `null`, `mode`'s default not filled in, where a key left
        // out takes its default, or is not sent when it has none.
        const DAEMON: &str = include_str!(
            "../../lang/tests/conformance/config_files/a_provider_config_file_takes_nil_for_an_optional_key/daemon.afk"
        );
        const MANIFEST: &str = include_str!(
            "../../lang/tests/conformance/config_files/a_provider_config_file_takes_nil_for_an_optional_key/plugins/@local/opt/afkd-plugin.toml"
        );
        const FILE: &str = include_str!(
            "../../lang/tests/conformance/config_files/a_provider_config_file_takes_nil_for_an_optional_key/plugins/@local/opt.afk"
        );
        assert_eq!(
            sent_settings(DAEMON, MANIFEST, FILE),
            json!({
                "floor": null,
                "mode": null,
                "level": null,
                "ceiling": "Low",
                "retries": 3,
                "weights": {},
            }),
            "a key written nil is sent as null, its default not filled in"
        );
        assert_eq!(
            sent_settings(DAEMON, MANIFEST, "// nothing set\n"),
            json!({ "mode": "Safe", "ceiling": "Low", "retries": 3, "weights": {} }),
            "a key left out takes its default, or is not sent"
        );
    }

    /// The fixture manifest's `move_to`: the `kanban.Card` it acts on and a `list`, both
    /// required positionals, and two named-only params, `at` an enum defaulted to `Top` and
    /// `note` optional with no default.
    fn move_to() -> CallSchema {
        let param = |name: &str, ty: ValueType, named_only: bool| ParamSchema {
            name: name.into(),
            ty: ParamType::Value(ty),
            named_only,
            required: false,
            default: None,
        };
        CallSchema {
            params: vec![
                ParamSchema {
                    name: "card".into(),
                    ty: ParamType::Handle(Type::Handle {
                        install: "@acme/kanban".into(),
                        name: "Card".into(),
                    }),
                    named_only: false,
                    required: true,
                    default: None,
                },
                ParamSchema {
                    required: true,
                    ..param("list", ValueType::string(), false)
                },
                ParamSchema {
                    default: Some(Value::Str("Top".into())),
                    ..param("at", ValueType::words(&["Top", "Bottom"]), true)
                },
                param("note", ValueType::string(), true),
            ],
            returns: None,
        }
    }

    fn text(t: &str) -> Value {
        Value::Str(t.into())
    }

    /// A `kanban.Card` as a slot is passed it: a map of its fields.
    fn card(fields: &[(&str, Value)]) -> Value {
        Value::Map(
            fields
                .iter()
                .map(|(name, value)| (name.to_string(), value.clone()))
                .collect(),
        )
    }

    /// The card `kanban:42`, as the plugin handed it over.
    fn card_42() -> Value {
        card(&[("id", text("42")), ("key", text("kanban:42"))])
    }

    #[test]
    fn arguments_bind_by_position_then_name_with_defaults_filled() {
        let bound = bind(
            "@acme/kanban",
            "move_to",
            &move_to(),
            vec![
                (None, card_42()),
                (None, text("In Progress — 進行中 ✓\n\"quoted\" `$(id)`")),
            ],
        )
        .expect("binds")
        .0;
        assert_eq!(
            serde_json::Value::Object(bound),
            json!({
                "card": {"id": "42", "key": "kanban:42"},
                "list": "In Progress — 進行中 ✓\n\"quoted\" `$(id)`",
                "at": "Top",
            }),
            "the defaulted `at` is filled, the optional `note` left out"
        );
        let bound = bind(
            "@acme/kanban",
            "move_to",
            &move_to(),
            vec![
                (None, card_42()),
                (Some("note".into()), text("")),
                (Some("at".into()), text("Bottom")),
                (Some("list".into()), text("Done")),
            ],
        )
        .expect("binds")
        .0;
        assert_eq!(
            serde_json::Value::Object(bound),
            json!({
                "card": {"id": "42", "key": "kanban:42"},
                "list": "Done",
                "at": "Bottom",
                "note": "",
            })
        );
    }

    #[test]
    fn what_binds_to_no_parameter_the_wrong_type_or_no_handle_is_a_fault() {
        // Every way an argument list fails to bind is a fault naming the action and the
        // parameter: too many positionals, an unknown or doubled name, a missing required
        // one, a value outside an enum or of the wrong type — and, for a handle parameter, a
        // plain string or a map that is not the handle's shape (no `key`, a non-string `id`).
        let given = "@acme/kanban.move_to: parameter card takes kanban.Card, and was given";
        for (args, want) in [
            (
                vec![(None, card_42()), (None, text("a")), (None, text("b"))],
                "@acme/kanban.move_to: takes 2 positional arguments, and was given more".into(),
            ),
            (
                vec![
                    (None, card_42()),
                    (None, text("a")),
                    (Some("colour".into()), text("red")),
                ],
                "@acme/kanban.move_to: has no parameter colour".into(),
            ),
            (
                vec![
                    (None, card_42()),
                    (None, text("a")),
                    (Some("list".into()), text("b")),
                ],
                "@acme/kanban.move_to: parameter list is passed twice".into(),
            ),
            (
                vec![(None, card_42()), (Some("at".into()), text("Top"))],
                "@acme/kanban.move_to: parameter list is required".into(),
            ),
            (
                vec![(Some("list".into()), text("Done"))],
                "@acme/kanban.move_to: parameter card is required".into(),
            ),
            (
                vec![
                    (None, card_42()),
                    (None, text("a")),
                    (Some("at".into()), text("middle")),
                ],
                "@acme/kanban.move_to: parameter at takes one of Top, Bottom, and was given \"middle\""
                    .into(),
            ),
            (
                vec![(None, card_42()), (None, Value::Int(3))],
                "@acme/kanban.move_to: parameter list takes str, and was given 3".into(),
            ),
            (
                vec![(None, text("kanban:42")), (None, text("Review"))],
                format!("{given} \"kanban:42\""),
            ),
            (
                vec![(None, card(&[("id", text("42"))])), (None, text("Review"))],
                format!("{given} {{ id: \"42\" }}"),
            ),
            (
                vec![
                    (None, card(&[("id", Value::Int(42)), ("key", text("kanban:42"))])),
                    (None, text("Review")),
                ],
                format!("{given} {{ id: 42, key: \"kanban:42\" }}"),
            ),
        ] {
            assert_eq!(
                bind("@acme/kanban", "move_to", &move_to(), args).expect_err("a fault"),
                want
            );
        }
    }

    #[test]
    fn a_handle_argument_is_sent_as_the_item() {
        // Its `id` and `key` as the plugin handed the item over, and nothing else: a
        // declared field afkd delivered stays on afkd's side of the wire.
        let rich = card(&[
            ("id", text("42 ✓ — 看板")),
            ("key", text("kanban:42")),
            ("title", text("Fix the \"login\" page\nsecond line `$(id)`")),
            ("number", Value::Int(7)),
        ]);
        let bound = bind(
            "@acme/kanban",
            "move_to",
            &move_to(),
            vec![(None, rich), (None, text("Review"))],
        )
        .expect("binds")
        .0;
        assert_eq!(
            bound["card"],
            json!({"id": "42 ✓ — 看板", "key": "kanban:42"})
        );
        // An empty id is still the plugin's to judge.
        let bare = card(&[("id", text("")), ("key", text("kanban:"))]);
        assert_eq!(
            handle_json(&bare),
            Some(json!({"id": "", "key": "kanban:"}))
        );
    }

    /// `@acme/kanban`'s `link(note: str, card: Card, ~to: Card)`: a handle after a value, and
    /// an optional one by name.
    fn link() -> CallSchema {
        let handle = |name: &str, named_only, required| ParamSchema {
            name: name.into(),
            ty: ParamType::Handle(Type::Handle {
                install: "@acme/kanban".into(),
                name: "Card".into(),
            }),
            named_only,
            required,
            default: None,
        };
        CallSchema {
            params: vec![
                ParamSchema {
                    name: "note".into(),
                    ty: ParamType::Value(ValueType::string()),
                    named_only: false,
                    required: true,
                    default: None,
                },
                handle("card", false, true),
                handle("to", true, false),
            ],
            returns: None,
        }
    }

    #[test]
    fn a_handle_binds_in_any_parameter() {
        let other = card(&[
            ("id", text("43 — 二番")),
            ("key", text("kanban:43")),
            ("title", text("Second\nline")),
        ]);
        let note = "blocks — ブロック ✓";
        let bound = bind(
            "@acme/kanban",
            "link",
            &link(),
            vec![
                (None, text(note)),
                (None, card_42()),
                (Some("to".into()), other),
            ],
        )
        .expect("binds")
        .0;
        assert_eq!(
            serde_json::Value::Object(bound),
            json!({
                "note": note,
                "card": {"id": "42", "key": "kanban:42"},
                "to": {"id": "43 — 二番", "key": "kanban:43"},
            })
        );
        let bound = bind(
            "@acme/kanban",
            "link",
            &link(),
            vec![(None, text(note)), (None, card_42())],
        )
        .expect("binds")
        .0;
        assert_eq!(
            serde_json::Value::Object(bound),
            json!({"note": note, "card": {"id": "42", "key": "kanban:42"}}),
            "an absent optional handle is left out"
        );
        assert_eq!(
            bind(
                "@acme/kanban",
                "link",
                &link(),
                vec![
                    (None, text(note)),
                    (None, card_42()),
                    (Some("to".into()), text("kanban:43")),
                ],
            )
            .expect_err("a fault"),
            "@acme/kanban.link: parameter to takes kanban.Card, and was given \"kanban:43\""
        );
    }

    /// `@acme/kanban`'s `note(text: str, ~run: afkd.Run?)` and `stamp(run: afkd.Run, text:
    /// str)`: an optional run by name, and a required one by place.
    fn noting(action: &str) -> CallSchema {
        let run = |ty: Type, named_only, required| ParamSchema {
            name: "run".into(),
            ty: ParamType::Run(ty),
            named_only,
            required,
            default: None,
        };
        let text = ParamSchema {
            name: "text".into(),
            ty: ParamType::Value(ValueType::string()),
            named_only: false,
            required: true,
            default: None,
        };
        let params = match action {
            "note" => vec![text, run(Type::optional(Type::Run), true, false)],
            _ => vec![run(Type::Run, false, true), text],
        };
        CallSchema {
            params,
            returns: None,
        }
    }

    /// A run as its slot is passed it, `run.instance` "2" of service `deploy`.
    fn deploy_run() -> Value {
        card(&[
            ("id", text("261118-094027")),
            (
                "scratch_dir",
                text("/home/you/.local/state/afkd/runs/deploy/261118-094027"),
            ),
            ("machine", text("build-01")),
            ("service", text("deploy")),
            ("instance", text("2")),
        ])
    }

    #[test]
    fn a_run_argument_is_sent_as_the_four_facts_that_name_it() {
        let bound = |action: &str, args: Vec<(Option<String>, Value)>| {
            let (bound, _) = bind("@acme/kanban", action, &noting(action), args)
                .unwrap_or_else(|fault| panic!("{action} binds: {fault}"));
            serde_json::Value::Object(bound)
        };
        let words = "deployed build 412 — デプロイ ✓\n`$(id)`";
        let sent = json!({"machine": "build-01", "service": "deploy", "instance": "2",
            "id": "261118-094027"});
        // Its `scratch_dir` is a path on this machine, so it stays here.
        assert_eq!(
            bound(
                "note",
                vec![(None, text(words)), (Some("run".into()), deploy_run())]
            ),
            json!({"text": words, "run": sent})
        );
        assert_eq!(
            bound(
                "note",
                vec![(None, text(words)), (Some("run".into()), Value::Nil)]
            ),
            json!({"text": words, "run": null}),
            "nil to an optional run is null"
        );
        assert_eq!(
            bound("note", vec![(None, text(words))]),
            json!({"text": words}),
            "a run left out is no key"
        );
        assert_eq!(
            bound("stamp", vec![(None, deploy_run()), (None, text(words))]),
            json!({"run": sent, "text": words}),
            "a required run binds by place"
        );
        // What is not a run is a fault naming the type it takes: a string, `nil` where the
        // run is required, and a map whose `instance` is no str.
        let odd = card(&[
            ("id", text("261118-094027")),
            ("machine", text("build-01")),
            ("service", text("deploy")),
            ("instance", Value::Int(2)),
        ]);
        for (action, args, want) in [
            (
                "note",
                vec![(None, text(words)), (Some("run".into()), text("nightly"))],
                "@acme/kanban.note: parameter run takes afkd.Run?, and was given \"nightly\"",
            ),
            (
                "stamp",
                vec![(None, Value::Nil), (None, text(words))],
                "@acme/kanban.stamp: parameter run takes afkd.Run, and was given nil",
            ),
            (
                "stamp",
                vec![(None, odd), (None, text(words))],
                "@acme/kanban.stamp: parameter run takes afkd.Run, and was given { id: \
                 \"261118-094027\", instance: 2, machine: \"build-01\", service: \"deploy\" }",
            ),
        ] {
            assert_eq!(
                bind("@acme/kanban", action, &noting(action), args).expect_err("a fault"),
                want
            );
        }
    }

    /// `@acme/chat`: `send` returns a `Message`, with fields `chat` and `body`, `history` a
    /// list of them; `edit` returns none.
    fn chat() -> PluginSchema {
        let message = Type::Handle {
            install: "@acme/chat".into(),
            name: "Message".into(),
        };
        PluginSchema {
            actions: BTreeMap::from([
                (
                    "send".into(),
                    CallSchema {
                        params: Vec::new(),
                        returns: Some(ParamType::Handle(message.clone())),
                    },
                ),
                (
                    "history".into(),
                    CallSchema {
                        params: Vec::new(),
                        returns: Some(ParamType::Handle(Type::List(Box::new(message)))),
                    },
                ),
                ("edit".into(), CallSchema::default()),
            ]),
            handles: BTreeMap::from([(
                "Message".into(),
                HandleSchema {
                    fields: BTreeMap::from([
                        ("chat".into(), ValueType::string()),
                        ("body".into(), ValueType::string()),
                    ]),
                },
            )]),
            ..PluginSchema::default()
        }
    }

    /// The `Message` `@acme/chat` made, `id` and `key` as given, `chat` and `body` as sent.
    fn message(id: &str, key: &str, chat: Option<&str>, body: Option<&str>) -> Made {
        Made::Handle(Some(message_item(id, key, chat, body)))
    }

    /// The item of [`message`].
    fn message_item(id: &str, key: &str, chat: Option<&str>, body: Option<&str>) -> Item {
        Item {
            id: id.into(),
            key: key.into(),
            fields: BTreeMap::from([
                ("body".to_owned(), body.map(text)),
                ("chat".to_owned(), chat.map(text)),
            ]),
            plugin: "@acme/chat".into(),
            handle: "Message".into(),
        }
    }

    #[test]
    fn a_returning_actions_reply_is_typed_against_its_handle() {
        let schema = chat();
        let body = "klart — 完了 ✓\nrad två \"citat\" `$(id)`";
        let send = "it answered `send` with a handle";
        let second = "it answered `history` with `handles[1]`";
        let first = json!({"id": "4711", "key": "chat:-100/4711",
            "fields": {"chat": "-100", "body": body}});
        let cases: Vec<(&str, serde_json::Value, Result<Ended, String>)> = vec![
            (
                "send",
                json!({"ok": true, "handle": {"id": "4711", "key": "chat:-100/4711",
                    "fields": {"chat": "-100", "body": body}}}),
                Ok((
                    true,
                    String::new(),
                    message("4711", "chat:-100/4711", Some("-100"), Some(body)),
                )),
            ),
            // An absent `key` is the `id`; a field left out is unsent.
            (
                "send",
                json!({"ok": true, "handle": {"id": "4711", "fields": {"body": body}}}),
                Ok((
                    true,
                    String::new(),
                    message("4711", "4711", None, Some(body)),
                )),
            ),
            // `null` is `nil` only to a field typed `T?`, and `chat` is a `str`.
            (
                "send",
                json!({"ok": true, "handle": {"id": "4711", "fields": {"chat": null}}}),
                Err(format!(
                    "{send} whose field `chat` is null, and its manifest declares it str"
                )),
            ),
            (
                "send",
                json!({"ok": true, "handle": {"id": "4711", "fields": {"text": "hej"}}}),
                Err(format!(
                    "{send} with field `text`, which handle type `Message` does not declare"
                )),
            ),
            (
                "send",
                json!({"ok": true, "handle": {"id": "4711", "fields": {"body": 42}}}),
                Err(format!(
                    "{send} whose field `body` is 42, and its manifest declares it str"
                )),
            ),
            (
                "send",
                json!({"ok": true}),
                Err(
                    "it answered `send` with no `handle`, and its manifest says it returns a \
                     Message"
                        .to_owned(),
                ),
            ),
            (
                "send",
                json!({"ok": true, "handle": {"id": ""}}),
                Err(format!(
                    "{send} whose `id` is empty or longer than {MAX_KEY} characters"
                )),
            ),
            (
                "send",
                json!({"ok": true, "handle": {"id": "x".repeat(MAX_KEY + 1)}}),
                Err(format!(
                    "{send} whose `id` is empty or longer than {MAX_KEY} characters"
                )),
            ),
            (
                "send",
                json!({"ok": true, "handle": {"id": "4711", "key": "chat:\n4711"}}),
                Err(format!(
                    "{send} whose `key` carries a control character: `chat:\\n4711`"
                )),
            ),
            // A refusal gives no handle, whatever it carries.
            (
                "send",
                json!({"ok": false, "error": "chat not found — 見つからない",
                    "handle": {"id": "4711"}}),
                Ok((
                    false,
                    "chat not found — 見つからない".to_owned(),
                    Made::Handle(None),
                )),
            ),
            (
                "send",
                json!({"ok": false}),
                Ok((
                    false,
                    "the plugin refused the action".to_owned(),
                    Made::Handle(None),
                )),
            ),
            // An action that returns none ignores a handle, as any unknown field.
            (
                "edit",
                json!({"ok": true, "handle": {"id": "", "fields": {"text": 1}}}),
                Ok((true, String::new(), Made::Nothing)),
            ),
            // A listing action answers with `handles`, each typed as one `handle` is, in the
            // plugin's order.
            (
                "history",
                json!({"ok": true, "handles": [first, {"id": "4712",
                    "fields": {"chat": "-100", "body": "二行目\n— 終わり"}}]}),
                Ok((
                    true,
                    String::new(),
                    Made::Handles(Some(vec![
                        message_item("4711", "chat:-100/4711", Some("-100"), Some(body)),
                        message_item("4712", "4712", Some("-100"), Some("二行目\n— 終わり")),
                    ])),
                )),
            ),
            (
                "history",
                json!({"ok": true, "handles": []}),
                Ok((true, String::new(), Made::Handles(Some(Vec::new())))),
            ),
            (
                "history",
                json!({"ok": true, "handle": first}),
                Err(
                    "it answered `history` with no `handles`, and its manifest says it returns \
                     a list[Message]"
                        .to_owned(),
                ),
            ),
            // One element that breaks the manifest makes the whole reply malformed.
            (
                "history",
                json!({"ok": true, "handles": [first, {"id": "4712", "fields": {"text": "hej"}}]}),
                Err(format!(
                    "{second} with field `text`, which handle type `Message` does not declare"
                )),
            ),
            (
                "history",
                json!({"ok": true, "handles": [first, {"id": "4712", "fields": {"body": 42}}]}),
                Err(format!(
                    "{second} whose field `body` is 42, and its manifest declares it str"
                )),
            ),
            (
                "history",
                json!({"ok": true, "handles": [first, {"id": ""}]}),
                Err(format!(
                    "{second} whose `id` is empty or longer than {MAX_KEY} characters"
                )),
            ),
            (
                "history",
                json!({"ok": false, "error": "rate limited — 制限", "handles": [{"id": ""}]}),
                Ok((false, "rate limited — 制限".to_owned(), Made::Handles(None))),
            ),
            // A single handle's action ignores `handles`.
            (
                "send",
                json!({"ok": true, "handle": first, "handles": [{"id": ""}]}),
                Ok((
                    true,
                    String::new(),
                    message("4711", "chat:-100/4711", Some("-100"), Some(body)),
                )),
            ),
        ];
        for (action, reply, want) in cases {
            let returns = Returns::of("@acme/chat", &schema, action);
            let decoded: CallReply = serde_json::from_value(reply.clone()).expect("a reply");
            assert_eq!(decoded.ended(action, returns), want, "{reply}");
        }
    }

    #[test]
    fn a_call_with_no_reply_makes_nothing_it_returns() {
        let schema = chat();
        let unmade_by = |action| unmade(Returns::of("@acme/chat", &schema, action));
        assert_eq!(unmade_by("send"), Made::Handle(None));
        assert_eq!(unmade_by("history"), Made::Handles(None));
        assert_eq!(unmade_by("edit"), Made::Nothing);
        assert_eq!(unmade_by("delete"), Made::Nothing, "not declared");
    }

    /// `@test/tracker`, the conformance cases' tracker: its enums `Priority` and
    /// `State_Type`, its struct `Workspace` with a secret `api_key`, and actions that take and
    /// return them.
    fn tracker() -> PluginSchema {
        afkd_lang::manifest::read(
            include_str!("../../lang/tests/conformance_plugins/@test/tracker/afkd-plugin.toml"),
            "@test/tracker",
            PluginShape::Provider,
        )
        .expect("the @test/tracker stand-in reads")
        .schema
    }

    /// A key no fault may print: what a secret field holds.
    const KEY: &str = "lin_api_秘密0123456789";

    /// The type `tracker.Workspace` of `schema`.
    fn workspace_type(schema: &PluginSchema) -> ValueType {
        ValueType::PluginStruct(
            schema
                .structs
                .struct_type("Workspace")
                .expect("the tracker declares Workspace"),
        )
    }

    /// A `tracker.Workspace` as code holds it at run time: a map of every field, `team` `nil`.
    fn workspace(key: &str) -> Value {
        Value::Map(Entries::from([
            ("api_key".to_owned(), text(key)),
            ("base_url".to_owned(), text("https://tracker.example.com")),
            ("team".to_owned(), Value::Nil),
            ("watch".to_owned(), Value::List(vec![text("Urgent")])),
        ]))
    }

    #[test]
    fn a_plugins_enum_and_struct_cross_as_a_name_and_an_object_of_every_field() {
        let schema = tracker();
        let create = &schema.actions["create"];
        // A struct read at load holds its written fields; the call sends every field, a
        // default filled, and an enum member as its name.
        let at_load = Value::Struct {
            name: "@test/tracker.Workspace".into(),
            fields: Entries::from([("api_key".to_owned(), text(KEY))]),
        };
        let (bound, secrets) = bind(
            "@test/tracker",
            "create",
            create,
            vec![
                (None, at_load),
                (None, text("Fix the login — ログイン\n`$(id)`")),
                (Some("priority".into()), text("High")),
            ],
        )
        .expect("binds");
        assert_eq!(
            serde_json::Value::Object(bound),
            json!({
                "workspace": {
                    "api_key": KEY,
                    "base_url": "https://tracker.example.com",
                    "team": null,
                    "watch": ["Urgent"],
                },
                "title": "Fix the login — ログイン\n`$(id)`",
                "priority": "High",
            })
        );
        assert_eq!(secrets.iter().collect::<Vec<_>>(), [KEY]);
        // A defaulted member is sent too, and the struct built in code reads back as itself.
        let (bound, _) = bind(
            "@test/tracker",
            "create",
            create,
            vec![(None, workspace(KEY)), (None, text("x"))],
        )
        .expect("binds");
        assert_eq!(bound["priority"], json!("Normal"));
        let ParamType::Value(ws) = &create.params[0].ty else {
            panic!("workspace is a value");
        };
        assert_eq!(from_json(&bound["workspace"], ws), Some(workspace(KEY)));
        // A member it lacks, or a struct holding a field it does not declare, binds to nothing,
        // and the fault never quotes the struct.
        let fault = bind(
            "@test/tracker",
            "create",
            create,
            vec![
                (None, workspace(KEY)),
                (None, text("x")),
                (Some("priority".into()), text("critical")),
            ],
        )
        .expect_err("not a member");
        assert_eq!(
            fault,
            "@test/tracker.create: parameter priority takes tracker.Priority, and was given \
             \"critical\""
        );
        let Value::Map(mut fields) = workspace(KEY) else {
            unreachable!("a workspace is a map");
        };
        fields.insert("token".into(), text(KEY));
        let fault = bind(
            "@test/tracker",
            "me",
            &schema.actions["me"],
            vec![(None, Value::Map(fields))],
        )
        .expect_err("an undeclared field");
        assert_eq!(
            fault,
            "@test/tracker.me: parameter workspace takes a tracker.Workspace, and was given a \
             value that is not one"
        );
    }

    #[test]
    fn a_container_of_structs_answered_with_the_wrong_json_names_the_container() {
        // A list or map that holds a struct, answered with another JSON container, is faulted
        // by the container it should have been, never by quoting the JSON: the struct inside it
        // may hold a secret afkd has not met yet (reference §13.3).
        let schema = tracker();
        let workspace = ValueType::PluginStruct(
            schema
                .structs
                .struct_type("Workspace")
                .expect("the tracker declares Workspace"),
        );
        let one = json!({"api_key": KEY, "base_url": "https://eu.tracker.example.com",
            "watch": ["Urgent"]});
        let list = ValueType::list(workspace.clone());
        let map = ValueType::Map(Box::new(workspace), MapKeys::Any);
        let cases = [
            (&one, &list, "`value` is not a list[tracker.Workspace]"),
            (
                &json!([one.clone()]),
                &map,
                "`value` is not a map[str, tracker.Workspace]",
            ),
            (
                &json!(KEY),
                &list,
                "`value` is not a list[tracker.Workspace]",
            ),
        ];
        for (json, ty, fault) in cases {
            let shown = clause("value", json, ty).expect("a fault");
            assert_eq!(shown, fault, "{json}");
            assert!(!shown.contains("lin_api"), "{shown}");
        }
        // A container of scalars holds no struct, so a fault shows it as it was written.
        assert!(!ValueType::list(ValueType::Int { min: 0, max: 10 }).names_struct());
    }

    /// The clause of the fault `json` is, as a value `root` of type `ty`.
    fn clause(root: &str, json: &serde_json::Value, ty: &ValueType) -> Option<String> {
        let fault = read_json(json, ty).err()?;
        Some(fault_clause(root, &fault))
    }

    #[test]
    fn a_reply_that_breaks_the_plugins_own_types_is_malformed_and_quotes_no_secret() {
        // The reply of an action that returns one of the plugin's types is typed against it
        // (reference §13.5): a member it lacks, a struct short of a field, holding one it does not
        // declare or one of another type, and an ok reply with no `value`. A fault about a
        // struct names the field, never the value, so the key never shows.
        let schema = tracker();
        let me = "it answered `me` with a `value` whose";
        let good = json!({"api_key": KEY, "base_url": "https://eu.tracker.example.com",
            "team": "ENG — エンジ", "watch": ["Urgent", "High"]});
        let cases: Vec<(&str, serde_json::Value, Result<Ended, String>)> = vec![
            (
                "me",
                json!({"ok": true, "value": good}),
                Ok((
                    true,
                    String::new(),
                    Made::Value(Some(Value::Map(Entries::from([
                        ("api_key".to_owned(), text(KEY)),
                        (
                            "base_url".to_owned(),
                            text("https://eu.tracker.example.com"),
                        ),
                        ("team".to_owned(), text("ENG — エンジ")),
                        (
                            "watch".to_owned(),
                            Value::List(vec![text("Urgent"), text("High")]),
                        ),
                    ])))),
                )),
            ),
            (
                "me",
                json!({"ok": true, "value": {"base_url": "https://x", "watch": [], "nope": KEY}}),
                Err(format!("{me} `value.api_key` is missing")),
            ),
            (
                "me",
                json!({"ok": true, "value": {"api_key": KEY, "base_url": "https://x",
                    "watch": [], "team": null, "token": KEY}}),
                Err(format!(
                    "{me} `value.token` is a field its type does not declare"
                )),
            ),
            (
                "me",
                json!({"ok": true, "value": {"api_key": KEY, "base_url": 3, "watch": []}}),
                Err(format!("{me} `value.base_url` is not a str")),
            ),
            (
                "me",
                json!({"ok": true, "value": {"api_key": KEY, "base_url": "https://x",
                    "watch": ["soon"]}}),
                Err(format!("{me} `value.watch[0]` is not a tracker.Priority")),
            ),
            // `null` is no `str`, and an optional field is no `int`.
            (
                "me",
                json!({"ok": true, "value": {"api_key": null, "base_url": "https://x",
                    "watch": [], "team": null}}),
                Err(format!("{me} `value.api_key` is not a str")),
            ),
            (
                "me",
                json!({"ok": true, "value": {"api_key": KEY, "base_url": "https://x",
                    "watch": [], "team": 3}}),
                Err(format!("{me} `value.team` is not a str?")),
            ),
            (
                "me",
                json!({"ok": true, "value": KEY}),
                Err(format!("{me} `value` is not a tracker.Workspace")),
            ),
            (
                "me",
                json!({"ok": true}),
                Err(
                    "it answered `me` with no `value`, and its manifest says it returns a \
                     tracker.Workspace"
                        .to_owned(),
                ),
            ),
            (
                "ranks",
                json!({"ok": true, "value": ["Urgent", "Later"]}),
                Err(
                    "it answered `ranks` with a `value` of [\"Urgent\",\"Later\"], and its \
                     manifest says it returns a list[tracker.Priority]"
                        .to_owned(),
                ),
            ),
            (
                "ranks",
                json!({"ok": true, "value": ["Low", "Urgent"]}),
                Ok((
                    true,
                    String::new(),
                    Made::Value(Some(Value::List(vec![text("Low"), text("Urgent")]))),
                )),
            ),
            // A refusal makes nothing, whatever it carries.
            (
                "me",
                json!({"ok": false, "error": "workspace archived — 保管", "value": good}),
                Ok((
                    false,
                    "workspace archived — 保管".to_owned(),
                    Made::Value(None),
                )),
            ),
            (
                "create",
                json!({"ok": true, "handle": {"id": "ENG-421", "fields": {"priority": "Urgnt"}}}),
                Err(
                    "it answered `create` with a handle whose field `priority` is \"Urgnt\", and \
                     its manifest declares it tracker.Priority"
                        .to_owned(),
                ),
            ),
        ];
        for (action, reply, want) in cases {
            let returns = Returns::of("@test/tracker", &schema, action);
            let decoded: CallReply = serde_json::from_value(reply.clone()).expect("a reply");
            let got = decoded.ended(action, returns);
            if let Err(fault) = &got {
                assert!(!fault.contains(KEY), "a fault printed the key: {fault}");
            }
            assert_eq!(got, want, "{reply}");
        }
        // What a returned struct holds is a secret from then on; a list of members holds none.
        let mut secrets = Secrets::default();
        let made = Made::Value(Some(workspace(KEY)));
        Returns::of("@test/tracker", &schema, "me")
            .expect("me returns a value")
            .secrets(&made, &mut secrets);
        assert_eq!(secrets.iter().collect::<Vec<_>>(), [KEY]);
        assert_eq!(
            unmade(Returns::of("@test/tracker", &schema, "ranks")),
            Made::Value(None)
        );
    }

    #[test]
    fn a_scalar_or_list_result_is_typed_as_its_manifest_says() {
        // An action may return any type a manifest writes (reference §13.5): the reply's `value`
        // is typed against it, `null` or none reads `nil` for a `T?`, and a time crosses as
        // unix milliseconds read to the whole second.
        let schema = afkd_lang::manifest::read(
            include_str!(
                "../../lang/tests/conformance/calls/an_action_returns_any_type_a_manifest_writes/\
                 plugins/@test/meter/afkd-plugin.toml"
            ),
            "@test/meter",
            PluginShape::Provider,
        )
        .expect("the @test/meter stand-in reads")
        .schema;
        let made = |value: Value| Ok((true, String::new(), Made::Value(Some(value))));
        let cases: Vec<(&str, serde_json::Value, Result<Ended, String>)> =
            vec![
            (
                "links",
                json!({"ok": true, "value": ["https://uploads.example.com/a b.png",
                    "ログ — 決済.txt"]}),
                made(Value::List(vec![
                    text("https://uploads.example.com/a b.png"),
                    text("ログ — 決済.txt"),
                ])),
            ),
            ("links", json!({"ok": true, "value": []}), made(Value::List(vec![]))),
            (
                "links",
                json!({"ok": true, "value": ["x", 3]}),
                Err("it answered `links` with a `value` of [\"x\",3], and its manifest says it \
                     returns a list[str]"
                    .to_owned()),
            ),
            ("estimate", json!({"ok": true, "value": null}), made(Value::Nil)),
            ("estimate", json!({"ok": true}), made(Value::Nil)),
            ("estimate", json!({"ok": true, "value": 3}), made(Value::Int(3))),
            (
                "estimate",
                json!({"ok": true, "value": "3"}),
                Err("it answered `estimate` with a `value` of \"3\", and its manifest says it \
                     returns an int?"
                    .to_owned()),
            ),
            (
                "opened",
                json!({"ok": true, "value": 1_767_268_800_123_i64}),
                made(Value::Time {
                    unix: 1_767_268_800,
                    text: None,
                }),
            ),
            (
                "size",
                json!({"ok": true, "value": null}),
                Err("it answered `size` with no `value`, and its manifest says it returns an int"
                    .to_owned()),
            ),
            (
                "tally",
                json!({"ok": true, "value": {"open": 3, "done — 済": 12}}),
                made(Value::Map(Entries::from([
                    ("open".to_owned(), Value::Int(3)),
                    ("done — 済".to_owned(), Value::Int(12)),
                ]))),
            ),
            (
                "label",
                json!({"ok": true}),
                Err("it answered `label` with no `value`, and its manifest says it returns a str"
                    .to_owned()),
            ),
            // A refusal makes nothing, whatever it carries.
            (
                "label",
                json!({"ok": false, "error": "no such issue — 見つからない", "value": "x"}),
                Ok((
                    false,
                    "no such issue — 見つからない".to_owned(),
                    Made::Value(None),
                )),
            ),
        ];
        for (action, reply, want) in cases {
            let returns = Returns::of("@test/meter", &schema, action);
            let decoded: CallReply = serde_json::from_value(reply.clone()).expect("a reply");
            assert_eq!(decoded.ended(action, returns), want, "{reply}");
        }
        assert_eq!(
            unmade(Returns::of("@test/meter", &schema, "links")),
            Made::Value(None)
        );
    }

    /// `issue`, a `tracker.Issue` as a slot is passed it.
    fn issue(id: &str) -> Value {
        card(&[("id", text(id)), ("key", text(&format!("tracker:{id}")))])
    }

    #[test]
    fn a_named_only_optional_parameter_left_out_sends_no_key_and_nil_sends_null() {
        let schema = tracker();
        let bound = |action: &str, args: Vec<(Option<String>, Value)>| {
            let (bound, _) = bind("@test/tracker", action, &schema.actions[action], args)
                .unwrap_or_else(|fault| panic!("{action} binds: {fault}"));
            serde_json::Value::Object(bound)
        };
        let named = |name: &str, value: Value| (Some(name.to_owned()), value);
        // Left out, `parent` is no key: the plugin keeps the parent the issue has.
        assert_eq!(
            bound("relate", vec![(None, issue("ENG-1"))]),
            json!({"issue": {"id": "ENG-1", "key": "tracker:ENG-1"}})
        );
        // `nil` is `null`, to clear it; a handle is the item, to set it.
        assert_eq!(
            bound(
                "relate",
                vec![(None, issue("ENG-1")), named("parent", Value::Nil)]
            ),
            json!({"issue": {"id": "ENG-1", "key": "tracker:ENG-1"}, "parent": null})
        );
        assert_eq!(
            bound(
                "relate",
                vec![(None, issue("ENG-1")), named("parent", issue("ENG-2 — 親"))]
            ),
            json!({"issue": {"id": "ENG-1", "key": "tracker:ENG-1"},
                "parent": {"id": "ENG-2 — 親", "key": "tracker:ENG-2 — 親"}})
        );
        // An optional value parameter the same way: left out, `nil`, or a value, `0` and a
        // time in unix milliseconds among them.
        let key = |id: &str| vec![(None, text(id)), (None, text(&format!("tracker:{id}")))];
        assert_eq!(
            bound("lookup", key("ENG-3")),
            json!({"id": "ENG-3", "key": "tracker:ENG-3"})
        );
        let mut args = key("ENG-3");
        args.extend([
            named("title", Value::Nil),
            named("estimate", Value::Nil),
            named("due", Value::Nil),
        ]);
        assert_eq!(
            bound("lookup", args),
            json!({"id": "ENG-3", "key": "tracker:ENG-3", "title": null, "estimate": null,
                "due": null})
        );
        let mut args = key("ENG-3");
        args.extend([
            named("estimate", Value::Int(0)),
            named(
                "due",
                Value::Time {
                    unix: 1_767_268_800,
                    text: None,
                },
            ),
        ]);
        assert_eq!(
            bound("lookup", args),
            json!({"id": "ENG-3", "key": "tracker:ENG-3", "estimate": 0,
                "due": 1_767_268_800_000_i64})
        );
        // `nil` to a handle parameter without `?` is still no handle.
        assert_eq!(
            bind(
                "@test/tracker",
                "relate",
                &schema.actions["relate"],
                vec![(None, Value::Nil)]
            )
            .expect_err("no handle"),
            "@test/tracker.relate: parameter issue takes tracker.Issue, and was given nil"
        );
    }

    #[test]
    fn an_optional_struct_arguments_secret_is_masked() {
        let schema = tracker();
        let ws = workspace_type(&schema);
        let checked = Type::optional(ws.checked());
        let call = CallSchema {
            params: vec![ParamSchema {
                name: "workspace".into(),
                ty: ParamType::Value(ValueType::Optional(Box::new(ws), checked)),
                named_only: true,
                required: false,
                default: None,
            }],
            returns: None,
        };
        let (bound, secrets) = bind(
            "@test/tracker",
            "sync",
            &call,
            vec![(Some("workspace".into()), workspace(KEY))],
        )
        .expect("binds");
        assert_eq!(bound["workspace"]["api_key"], json!(KEY));
        assert_eq!(secrets.iter().collect::<Vec<_>>(), [KEY]);
        let (bound, secrets) = bind(
            "@test/tracker",
            "sync",
            &call,
            vec![(Some("workspace".into()), Value::Nil)],
        )
        .expect("binds");
        assert_eq!(bound["workspace"], json!(null));
        assert_eq!(secrets.iter().count(), 0);
    }

    /// `@test/bot`, whose structs nest: a `Message` holds its `Chat`, the `Message` it replies
    /// to and an `Account?` whose `token` is secret.
    fn bot() -> PluginSchema {
        afkd_lang::manifest::read(
            crate::testutil::manifest_v2::NESTED,
            "@test/bot",
            PluginShape::Provider,
        )
        .expect("the @test/bot fixture reads")
        .schema
    }

    /// A `bot.Message` as JSON on the wire: its `chat`, its `reply_to_message` and its `owner`'s
    /// token, `null` for none.
    fn message_json(
        chat: &serde_json::Value,
        reply: &serde_json::Value,
        token: Option<&str>,
    ) -> serde_json::Value {
        json!({"text": null, "chat": chat, "reply_to_message": reply,
            "owner": token.map(|token| json!({"token": token}))})
    }

    /// A `bot.Message` as code holds it: chat `7`, `reply` the message it answers, and `token` its
    /// owner's.
    fn bot_message(token: Option<&str>, reply: Option<Value>) -> Value {
        Value::Map(Entries::from([
            ("text".to_owned(), Value::Nil),
            (
                "chat".to_owned(),
                Value::Map(Entries::from([("id".to_owned(), Value::Int(7))])),
            ),
            ("reply_to_message".to_owned(), reply.unwrap_or(Value::Nil)),
            (
                "owner".to_owned(),
                token.map_or(Value::Nil, |token| {
                    Value::Map(Entries::from([("token".to_owned(), text(token))]))
                }),
            ),
        ]))
    }

    /// What `reply` of `action` of `schema` makes, as its `ended` reads it.
    fn made(schema: &PluginSchema, action: &str, reply: &serde_json::Value) -> Made {
        let returns = Returns::of("@test/bot", schema, action);
        let decoded: CallReply = serde_json::from_value(reply.clone()).expect("a reply");
        decoded
            .ended(action, returns)
            .unwrap_or_else(|fault| panic!("{reply} is a fault: {fault}"))
            .2
    }

    /// The secrets `action` of `schema` registers for `made`, sorted.
    fn registered(schema: &PluginSchema, action: &str, made: &Made) -> Vec<String> {
        let mut secrets = Secrets::default();
        Returns::of("@test/bot", schema, action)
            .expect("the action returns")
            .secrets(made, &mut secrets);
        let mut found: Vec<String> = secrets.iter().map(str::to_owned).collect();
        found.sort_unstable();
        found
    }

    const TOKEN: &str = "bot_token_秘密_0123";

    #[test]
    fn a_nested_value_or_handle_of_the_wrong_type_ends_naming_its_path_and_quoting_no_secret() {
        // A value or a handle's field that holds structs is typed at every depth, and a fault
        // names the path to what is wrong, from `value` or the field (reference §13.5),
        // never the value, which may hold a secret three structs down.
        let schema = bot();
        let chat = |id: serde_json::Value| json!({ "id": id });
        let bad = chat(json!("7"));
        let ok = chat(json!(7));
        let none = serde_json::Value::Null;
        let case = |action: &str, reply: serde_json::Value, fault: &str| {
            let returns = Returns::of("@test/bot", &schema, action);
            let decoded: CallReply = serde_json::from_value(reply.clone()).expect("a reply");
            let got = decoded
                .ended(action, returns)
                .expect_err(&format!("{reply}"));
            assert_eq!(got, fault, "{reply}");
            assert!(!got.contains(TOKEN), "a fault printed the token: {got}");
        };
        case(
            "echo",
            json!({"ok": true, "value": message_json(&bad, &none, Some(TOKEN))}),
            "it answered `echo` with a `value` whose `value.chat.id` is not an int",
        );
        let reply = message_json(&bad, &none, Some(TOKEN));
        case(
            "echo",
            json!({"ok": true, "value": message_json(&ok, &reply, Some(TOKEN))}),
            "it answered `echo` with a `value` whose `value.reply_to_message.chat.id` is not an int",
        );
        let update =
            |message: serde_json::Value| json!({"id": "u1", "fields": {"message": message}});
        case(
            "make",
            json!({"ok": true, "handle": update(message_json(&bad, &none, Some(TOKEN)))}),
            "it answered `make` with a handle whose field `message.chat.id` is not an int",
        );
        case(
            "makes",
            json!({"ok": true, "handles": [
                update(message_json(&ok, &none, Some(TOKEN))),
                update(message_json(&bad, &none, Some(TOKEN))),
            ]}),
            "it answered `makes` with `handles[1]` whose field `message.chat.id` is not an int",
        );
        case(
            "keys",
            json!({"ok": true, "value": [[{"text": "a"}], [{"text": "b"}, {"text": 3}]]}),
            "it answered `keys` with a `value` whose `value[1][1].text` is not a str",
        );
        // A handle's field short of one the struct declares, or holding one it does not,
        // names it the same way.
        case(
            "make",
            json!({"ok": true, "handle": update(json!({"text": null, "reply_to_message": null,
                "owner": null}))}),
            "it answered `make` with a handle whose field `message.chat` is missing",
        );
        case(
            "echo",
            json!({"ok": true, "value": {"text": null, "chat": {"id": 7, "nope": TOKEN},
                "reply_to_message": null, "owner": null}}),
            "it answered `echo` with a `value` whose `value.chat.nope` is a field its type does \
             not declare",
        );
    }

    #[test]
    fn a_secret_nested_in_an_argument_a_returned_value_or_a_returned_handle_is_registered() {
        let schema = bot();
        let nested = |token: &str, inner: &str| {
            bot_message(Some(token), Some(bot_message(Some(inner), None)))
        };
        // An argument's, at every depth.
        let (bound, secrets) = bind(
            "@test/bot",
            "echo",
            &schema.actions["echo"],
            vec![(None, nested("outer_tok_1", "inner_tok_2"))],
        )
        .expect("binds");
        assert_eq!(bound["value"]["owner"]["token"], json!("outer_tok_1"));
        let mut found: Vec<&str> = secrets.iter().collect();
        found.sort_unstable();
        assert_eq!(found, ["inner_tok_2", "outer_tok_1"]);
        // A list of lists of structs without a secret registers none.
        let keys = Value::List(vec![Value::List(vec![Value::Map(Entries::from([(
            "text".to_owned(),
            text("a"),
        )]))])]);
        let (_, secrets) = bind(
            "@test/bot",
            "keys",
            &schema.actions["keys"],
            vec![(None, keys)],
        )
        .expect("binds");
        assert_eq!(secrets.iter().count(), 0);
        // A returned value's, as the reply typed it.
        let chat = json!({"id": 7});
        let none = serde_json::Value::Null;
        let value = made(
            &schema,
            "echo",
            &json!({"ok": true, "value": message_json(
                &chat,
                &message_json(&chat, &none, Some("inner_tok_2")),
                Some("outer_tok_1"),
            )}),
        );
        assert_eq!(
            registered(&schema, "echo", &value),
            ["inner_tok_2", "outer_tok_1"]
        );
        // A returned handle's, in the struct its field holds, and each of a list of them.
        let update = |token: &str| json!({"id": "u1", "fields": {"message": message_json(&chat, &none, Some(token))}});
        let one = made(
            &schema,
            "make",
            &json!({"ok": true, "handle": update("handle_tok_3")}),
        );
        assert_eq!(registered(&schema, "make", &one), ["handle_tok_3"]);
        let many = made(
            &schema,
            "makes",
            &json!({"ok": true, "handles": [update("handle_tok_4"), update("handle_tok_5")]}),
        );
        assert_eq!(
            registered(&schema, "makes", &many),
            ["handle_tok_4", "handle_tok_5"]
        );
        // What a refusal made holds nothing.
        assert_eq!(
            registered(&schema, "make", &Made::Handle(None)),
            Vec::<String>::new()
        );
    }

    #[test]
    fn an_optional_result_reads_nil_from_null_or_nothing() {
        let schema = tracker();
        let ended = |returns: Option<Returns<'_>>, reply: serde_json::Value| {
            let decoded: CallReply = serde_json::from_value(reply).expect("a reply");
            decoded.ended("find", returns)
        };
        let find = || Returns::of("@test/tracker", &schema, "find");
        let nil = Ok((true, String::new(), Made::Value(Some(Value::Nil))));
        assert_eq!(ended(find(), json!({"ok": true})), nil);
        assert_eq!(ended(find(), json!({"ok": true, "handle": null})), nil);
        // A handle found is typed as any made one: an optional field sent `null` is `nil`,
        // a time read to the second, a field left out unsent.
        let Ok((true, _, Made::Handle(Some(found)))) = ended(
            find(),
            json!({"ok": true, "handle": {"id": "ENG-1", "key": "tracker:ENG-1",
                "fields": {"title": "Fix the login — ログイン", "estimate": null,
                    "due": 1_767_268_800_123_i64}}}),
        ) else {
            panic!("an ok reply with a handle makes it");
        };
        assert_eq!(found.fields["estimate"], Some(Value::Nil));
        assert_eq!(
            found.fields["due"],
            Some(Value::Time {
                unix: 1_767_268_800,
                text: None
            })
        );
        assert_eq!(found.fields["priority"], None);
        // A refusal is no `nil`: the call gives its error.
        assert_eq!(
            ended(find(), json!({"ok": false, "error": "no such issue"})),
            Ok((false, "no such issue".to_owned(), Made::Handle(None)))
        );
        // A struct result the same way; one that is not optional answered `null` has none.
        let ws = workspace_type(&schema);
        let maybe = ValueType::Optional(Box::new(ws.clone()), Type::optional(ws.checked()));
        let optional = Some(Returns::Value { ty: &maybe });
        assert_eq!(ended(optional, json!({"ok": true})), nil);
        assert_eq!(ended(optional, json!({"ok": true, "value": null})), nil);
        assert_eq!(
            ended(
                Some(Returns::Value { ty: &ws }),
                json!({"ok": true, "value": null})
            ),
            Err(
                "it answered `find` with no `value`, and its manifest says it returns a \
                 tracker.Workspace"
                    .to_owned()
            )
        );
    }
}
