//! Plugin actions bound against the manifest that declares them: the typing half of the
//! `call` request, the authority on what crosses the wire when the call runs. Positional
//! arguments fill positional parameters in order and named ones by name; an absent one takes
//! its default; a surplus, a duplicate or a missing required one is a fault. `args` is a JSON
//! object keyed by parameter, and a value of the wrong type is a fault here rather than
//! something the plugin must refuse. A handle argument is `{"id":…,"key":…}`, so the call acts
//! on the handle passed, never an implied claim. A withable binds the same way, once, and is
//! sent as an [`ENTER`] before its block and an [`EXIT`] after.
//!
//! The reply is typed here too. An action whose manifest names what it `returns` answers ok
//! with the handle it made, `{"ok":true,"handle":{"id":…,"key":…,"fields":{…}}}`, typed
//! against the handle type as a unit a trigger hands over is. A reply that breaks the
//! manifest, an ok one with no `handle` or a handle that is not of its type, is malformed. A
//! `handle` on a refusal or from an action that returns none is ignored.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use afkd_engine::action::Made;
use afkd_engine::payload::Item;
use afkd_lang::schema::{CallSchema, ParamSchema, ParamType};
use afkd_lang::types::Type;
use afkd_lang::{Entries, Float, PluginSchema, Value, ValueType};

use crate::pluginworker::clipped;

/// The longest `key` a plugin hands over, a unit's or a made handle's: a journal key and
/// the claim, neither a path.
pub(crate) const MAX_KEY: usize = 256;

/// The `args` object of a `call` request for `action` of `plugin`, installed as `install`.
/// `Err` is a config fault: an undeclared action, or arguments that do not [`bind`].
pub(crate) fn call_args(
    install: &str,
    plugin: &str,
    schema: Option<&PluginSchema>,
    action: &str,
    args: Vec<(Option<String>, Value)>,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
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

/// An [`ENTER`] or [`EXIT`] request: the withable and its bound arguments. `proto` and
/// `settings` ride only on an `enter` that starts a child for the scope.
#[derive(Debug, Serialize)]
pub(crate) struct ScopeRequest<'a> {
    pub(crate) call: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) proto: Option<u32>,
    pub(crate) withable: &'a str,
    pub(crate) args: &'a serde_json::Map<String, serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) settings: Option<&'a serde_json::Value>,
}

/// The `args` object of the scope requests for `withable`, bound as [`call_args`] binds an
/// action's.
pub(crate) fn scope_args(
    install: &str,
    plugin: &str,
    schema: Option<&PluginSchema>,
    withable: &str,
    args: Vec<(Option<String>, Value)>,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let declared = schema
        .and_then(|schema| schema.withables.get(withable))
        .ok_or_else(|| {
            format!("{install}.{withable}: plugin `{plugin}` declares no withable {withable}")
        })?;
    bind(install, withable, declared, args)
}

/// The `call` reply, also a scope request's: whether the plugin did it, why not, and the
/// handle a returning action made.
#[derive(Debug, Deserialize)]
pub(crate) struct CallReply {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    handle: Option<WireHandle>,
}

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

/// The handle type an action names as `returns`, which its reply is typed against.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Returns<'a> {
    /// The plugin's install name, `@acme/chat`: who a field left out was owed by.
    install: &'a str,
    /// The handle type's name, `Message`.
    name: &'a str,
    /// Its declared fields beyond `id` and `key`.
    fields: &'a BTreeMap<String, ValueType>,
}

impl<'a> Returns<'a> {
    /// What `action` of `schema`, installed as `install`, returns: `None` for an action that
    /// names no `returns`, or that `schema` does not declare.
    pub(crate) fn of(install: &'a str, schema: &'a PluginSchema, action: &str) -> Option<Self> {
        let Some(Type::Handle { name, .. }) = &schema.actions.get(action)?.returns else {
            return None;
        };
        Some(Self {
            install,
            name,
            fields: &schema.handles.get(name)?.fields,
        })
    }

    /// `wire`, the handle `action` answered with, typed as this handle type: every declared
    /// field `Some` as sent or `None` left out. `Err` names how it breaks the manifest.
    fn item(&self, action: &str, wire: WireHandle) -> Result<Item, String> {
        let subject = format!("it answered `{action}` with a handle");
        check_key(&subject, "id", &wire.id)?;
        // An absent `key` defaults to the `id`, as a unit's does.
        let key = wire.key.unwrap_or_else(|| wire.id.clone());
        check_key(&subject, "key", &key)?;
        let mut sent = typed_fields(&wire.fields, self.fields).map_err(|fault| match fault {
            FieldFault::Undeclared(name) => format!(
                "{subject} with field `{name}`, which handle type `{}` does not declare",
                self.name
            ),
            FieldFault::Mistyped { name, json, ty } => format!(
                "{subject} whose field `{name}` is {}, and its manifest declares it {}",
                clipped(json),
                spelled(ty)
            ),
        })?;
        Ok(Item {
            id: wire.id,
            key,
            fields: self
                .fields
                .keys()
                .map(|name| (name.clone(), sent.remove(name)))
                .collect(),
            plugin: self.install.to_owned(),
            handle: self.name.to_owned(),
        })
    }
}

/// How a call ended, as its reply tells it: whether the plugin did it, why not, and what
/// it made.
pub(crate) type Ended = (bool, String, Made);

/// What a call of an action returning `returns` made when no reply came, or none that
/// reads: nothing, and no handle where the action returns one.
pub(crate) fn unmade(returns: Option<Returns<'_>>) -> Made {
    returns.map_or(Made::Nothing, |_| Made::Handle(None))
}

impl CallReply {
    /// The call of `action`, which returns `returns`, as it ended: `(ok, error, made)`, the
    /// handle typed when the action returns one and did it.
    ///
    /// # Errors
    ///
    /// Returns, as the message, how the reply breaks the manifest: an ok reply from a
    /// returning action with no `handle`, or a handle that is not of its type.
    pub(crate) fn ended(
        mut self,
        action: &str,
        returns: Option<Returns<'_>>,
    ) -> Result<Ended, String> {
        let handle = self.handle.take();
        let (ok, error) = self.verdict();
        let made = match returns {
            None => Made::Nothing,
            Some(_) if !ok => Made::Handle(None),
            Some(returns) => {
                let handle = handle.ok_or_else(|| {
                    format!(
                        "it answered `{action}` with no `handle`, and its manifest says it \
                         returns a {}",
                        returns.name
                    )
                })?;
                Made::Handle(Some(returns.item(action, handle)?))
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

/// Why a handle's `fields`, as a plugin sent them, do not fit its declared type.
#[derive(Debug)]
pub(crate) enum FieldFault<'a> {
    /// A field the handle type does not declare, by name.
    Undeclared(&'a str),
    /// A field whose value is not of its declared type.
    Mistyped {
        name: &'a str,
        json: &'a serde_json::Value,
        ty: &'a ValueType,
    },
}

/// `sent`, a handle's `fields` as a plugin wrote them, typed against `declared`: each field
/// it sent, by name, a `null` one left out as unsent.
///
/// # Errors
///
/// Returns the first field, in `sent`'s order, that `declared` does not take.
pub(crate) fn typed_fields<'a>(
    sent: &'a serde_json::Map<String, serde_json::Value>,
    declared: &'a BTreeMap<String, ValueType>,
) -> Result<BTreeMap<String, Value>, FieldFault<'a>> {
    let mut fields = BTreeMap::new();
    for (name, json) in sent {
        if json.is_null() {
            continue;
        }
        let ty = declared.get(name).ok_or(FieldFault::Undeclared(name))?;
        let value = from_json(json, ty).ok_or(FieldFault::Mistyped { name, json, ty })?;
        fields.insert(name.clone(), value);
    }
    Ok(fields)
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

/// `args` bound to `schema`'s parameters: the `args` object of `install.action`'s call.
pub(crate) fn bind(
    install: &str,
    action: &str,
    schema: &CallSchema,
    args: Vec<(Option<String>, Value)>,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let fault = |problem: String| format!("{install}.{action}: {problem}");
    let mut positional = schema.params.iter().filter(|param| !param.named_only);
    let mut bound = serde_json::Map::new();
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
    }
    for param in &schema.params {
        if bound.contains_key(&param.name) {
            continue;
        }
        match &param.default {
            Some(default) => {
                bound.insert(param.name.clone(), arg_json(param, default).map_err(fault)?);
            }
            None if param.required => {
                return Err(fault(format!("parameter {} is required", param.name)))
            }
            None => {}
        }
    }
    Ok(bound)
}

/// `value` as `param`'s JSON, or why it is not one.
fn arg_json(param: &ParamSchema, value: &Value) -> Result<serde_json::Value, String> {
    let (json, takes) = match &param.ty {
        ParamType::Value(ty) => (to_json(value, ty), spelled(ty)),
        ParamType::Handle(ty) => (handle_json(value), ty.to_string()),
    };
    json.ok_or_else(|| {
        format!(
            "parameter {} takes {takes}, and was given {value}",
            param.name
        )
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

/// `value` as JSON of type `ty`, or `None` when it is not a value of `ty`.
pub(crate) fn to_json(value: &Value, ty: &ValueType) -> Option<serde_json::Value> {
    use serde_json::Value as Json;
    Some(match (ty, value) {
        (ValueType::Str(_), Value::Str(text)) => Json::String(text.clone()),
        (ValueType::Enum(words), Value::Str(word)) if words.contains(word) => {
            Json::String(word.clone())
        }
        (ValueType::Or(_, words), Value::Str(word)) if words.contains(word) => {
            Json::String(word.clone())
        }
        (ValueType::Or(base, _), value) => to_json(value, base)?,
        (ValueType::Int { min, max }, Value::Int(n)) if (min..=max).contains(&n) => Json::from(*n),
        (ValueType::Float, Value::Float(f)) => Json::Number(serde_json::Number::from_f64(f.get())?),
        (ValueType::Bool, Value::Bool(b)) => Json::Bool(*b),
        (ValueType::Duration, Value::Duration(ms)) => Json::from(*ms),
        (ValueType::List(item), Value::List(items)) => Json::Array(
            items
                .iter()
                .map(|value| to_json(value, item))
                .collect::<Option<_>>()?,
        ),
        (ValueType::Map(item, _), Value::Map(entries)) => Json::Object(
            entries
                .iter()
                .map(|(key, value)| Some((key.clone(), to_json(value, item)?)))
                .collect::<Option<_>>()?,
        ),
        _ => return None,
    })
}

/// `json` read back as a value of type `ty`, [`to_json`]'s inverse.
pub(crate) fn from_json(json: &serde_json::Value, ty: &ValueType) -> Option<Value> {
    use serde_json::Value as Json;
    Some(match (ty, json) {
        (ValueType::Str(_), Json::String(text)) => Value::Str(text.clone()),
        (ValueType::Enum(words), Json::String(word)) if words.contains(word) => {
            Value::Str(word.clone())
        }
        (ValueType::Or(_, words), Json::String(word)) if words.contains(word) => {
            Value::Str(word.clone())
        }
        (ValueType::Or(base, _), json) => from_json(json, base)?,
        (ValueType::Int { min, max }, Json::Number(n)) => {
            Value::Int(n.as_i64().filter(|n| (min..=max).contains(&n))?)
        }
        // JSON has one number type, so a whole number reads as a float too: `4` is `4.0`.
        (ValueType::Float, Json::Number(n)) => Value::Float(Float::new(n.as_f64()?)?),
        (ValueType::Bool, Json::Bool(b)) => Value::Bool(*b),
        (ValueType::Duration, Json::Number(n)) => {
            Value::Duration(n.as_i64().filter(|ms| *ms >= 0)?)
        }
        (ValueType::List(item), Json::Array(items)) => Value::List(
            items
                .iter()
                .map(|json| from_json(json, item))
                .collect::<Option<_>>()?,
        ),
        (ValueType::Map(item, _), Json::Object(entries)) => Value::Map(
            entries
                .iter()
                .map(|(key, json)| Some((key.clone(), from_json(json, item)?)))
                .collect::<Option<Entries>>()?,
        ),
        _ => return None,
    })
}

/// How a fault names type `ty`: `str`, `List[int]`, `one of top, bottom`.
pub(crate) fn spelled(ty: &ValueType) -> String {
    let words = |words: &[String]| format!("one of {}", words.join(", "));
    match ty {
        ValueType::Enum(values) => words(values),
        ValueType::Or(base, values) => format!("{} or {}", spelled(base), words(values)),
        ValueType::List(item) => format!("List[{}]", spelled(item)),
        ValueType::Map(item, _) => format!("Map[{}]", spelled(item)),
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
    for key in schema.map(|s| s.keys.as_slice()).unwrap_or_default() {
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
        SettingValue::Jitter(..) | SettingValue::Ref(_) | SettingValue::Code(_) => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_lang::schema::{HandleSchema, MapKeys};
    use serde_json::json;

    /// The fixture manifest's `move_to`: the `kanban.Card` it acts on and a `list`, both
    /// required positionals, and two named-only params, `at` an enum defaulted to `top` and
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
                    default: Some(Value::Str("top".into())),
                    ..param("at", ValueType::words(&["top", "bottom"]), true)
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
        .expect("binds");
        assert_eq!(
            serde_json::Value::Object(bound),
            json!({
                "card": {"id": "42", "key": "kanban:42"},
                "list": "In Progress — 進行中 ✓\n\"quoted\" `$(id)`",
                "at": "top",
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
                (Some("at".into()), text("bottom")),
                (Some("list".into()), text("Done")),
            ],
        )
        .expect("binds");
        assert_eq!(
            serde_json::Value::Object(bound),
            json!({
                "card": {"id": "42", "key": "kanban:42"},
                "list": "Done",
                "at": "bottom",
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
                vec![(None, card_42()), (Some("at".into()), text("top"))],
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
                "@acme/kanban.move_to: parameter at takes one of top, bottom, and was given \"middle\""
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
        .expect("binds");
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

    /// `@acme/chat`: `send` returns a `Message`, with fields `chat` and `body`; `edit`
    /// returns none.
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
                        returns: Some(message),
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
        Made::Handle(Some(Item {
            id: id.into(),
            key: key.into(),
            fields: BTreeMap::from([
                ("body".to_owned(), body.map(text)),
                ("chat".to_owned(), chat.map(text)),
            ]),
            plugin: "@acme/chat".into(),
            handle: "Message".into(),
        }))
    }

    #[test]
    fn a_returning_actions_reply_is_typed_against_its_handle() {
        let schema = chat();
        let body = "klart — 完了 ✓\nrad två \"citat\" `$(id)`";
        let send = "it answered `send` with a handle";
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
            // An absent `key` is the `id`; a field left out or sent `null` is unsent.
            (
                "send",
                json!({"ok": true, "handle": {"id": "4711", "fields": {"chat": null}}}),
                Ok((true, String::new(), message("4711", "4711", None, None))),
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
        assert_eq!(unmade_by("edit"), Made::Nothing);
        assert_eq!(unmade_by("delete"), Made::Nothing, "not declared");
    }

    #[test]
    fn each_type_has_one_json_spelling_that_reads_back() {
        let int = ValueType::Int { min: 0, max: 10 };
        let float = |value| Value::Float(Float::new(value).unwrap());
        let cases = [
            (ValueType::string(), text("看板 ✓"), json!("看板 ✓")),
            (ValueType::string(), text(""), json!("")),
            (int.clone(), Value::Int(7), json!(7)),
            (ValueType::Bool, Value::Bool(false), json!(false)),
            (ValueType::Float, float(0.92), json!(0.92)),
            (ValueType::Float, float(-1250.5), json!(-1250.5)),
            (
                ValueType::list(ValueType::Float),
                Value::List(vec![float(0.1 + 0.2), float(1e21)]),
                json!([0.300_000_000_000_000_04, 1e21]),
            ),
            // Whole milliseconds, never a spelled duration.
            (
                ValueType::Duration,
                Value::Duration(90 * 60_000),
                json!(5_400_000),
            ),
            (
                ValueType::list(ValueType::words(&["bug", "chore"])),
                Value::List(vec![text("chore"), text("bug")]),
                json!(["chore", "bug"]),
            ),
            (
                ValueType::list(int.clone()),
                Value::List(Vec::new()),
                json!([]),
            ),
            (
                ValueType::Map(Box::new(int.clone()), MapKeys::Any),
                Value::Map(Entries::from([
                    ("in review".into(), Value::Int(1)),
                    ("open".into(), Value::Int(3)),
                ])),
                json!({"in review": 1, "open": 3}),
            ),
        ];
        for (ty, value, want) in cases {
            assert_eq!(to_json(&value, &ty), Some(want.clone()), "{value}");
            assert_eq!(from_json(&want, &ty), Some(value), "{want}");
        }
        assert_eq!(to_json(&Value::Int(11), &int), None, "out of range");
        assert_eq!(from_json(&json!(42), &ValueType::string()), None);
        assert_eq!(from_json(&json!(-1), &ValueType::Duration), None);
        assert_eq!(from_json(&json!(1.5), &int), None);
        // JSON has one number type: a whole number reads as a float, a string does not.
        assert_eq!(from_json(&json!(4), &ValueType::Float), Some(float(4.0)));
        assert_eq!(from_json(&json!("0.92"), &ValueType::Float), None);
        assert_eq!(to_json(&Value::Int(4), &ValueType::Float), None);
    }
}
