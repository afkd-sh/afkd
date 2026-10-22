//! Plugin actions against the manifest that declares them (lang-v2 §16.3): the
//! typing half of the `call` request, beside its two wire halves — the trigger child in
//! [`crate::plugintrigger`] and the child for one call in [`crate::plugincall`].
//!
//! The checker binds a call of an action the manifest declares at load, and leaves an
//! undeclared one open; this stays the authority on what crosses the wire, the moment the
//! call runs:
//!
//! - **Binding.** Positional arguments fill the positional parameters in declaration
//!   order, a named one fills its parameter by name, and an absent parameter takes its
//!   manifest default, or is left out when it is optional with none. An argument with no
//!   parameter, a parameter passed twice and a missing required one are each a fault.
//! - **JSON.** `args` is an object keyed by parameter name: a string or enum word a JSON
//!   string, an `int` a number, a `bool` a bool, a `duration` whole milliseconds, a `list`
//!   an array and a `map` an object. A value of the wrong type — an enum word outside its
//!   `values`, an int outside its range — is a fault rather than something the plugin
//!   would have to refuse.
//! - **Handles.** A handle argument is the item it names, as the plugin identified it in
//!   `poll`: `{"id":"42","key":"kanban:42"}`, its `id` and afkd's claim `key`. The call
//!   names no other unit, so it acts on the handle passed, never on an implied claim.
//!
//! Every fault names the action as `<install>.<name>`, the way the failure text
//! of the `<leaf>.Error` it would have been names it.
//!
//! A withable (lang-v2 §15.2) is typed the same way, against the manifest's
//! `[[withable]]` tables: its scope is an [`ENTER`] request before the block and an
//! [`EXIT`] request after it, each carrying the withable's name and its arguments, bound
//! once and sent twice, and each answered as a `call` is.

use serde::{Deserialize, Serialize};

use afkd_lang::schema::{CallSchema, ParamSchema, ParamType};
use afkd_lang::{Entries, Float, PluginSchema, Value, ValueType};

/// The `args` object of a `call` request for action `action` of plugin `plugin`, installed
/// as `install`: `args` bound against the action `schema` declares.
///
/// `Err` is a fault of the config: an action the manifest does not declare (or a plugin
/// with no schema at all), or arguments that do not [`bind`].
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

/// An [`ENTER`] or [`EXIT`] request: the withable by its manifest name and its bound
/// arguments, the same on both. `proto` and `settings` are carried only where no `hello`
/// was: by the `enter` that starts a child for the scope, `settings` being the provider's
/// own settings file (lang-v2 §16.4).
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

/// The `args` object of the scope requests for withable `withable` of plugin `plugin`,
/// installed as `install`: `args` bound against the withable `schema` declares, as
/// [`call_args`] binds an action's.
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

/// The `call` reply, on either wire: whether the plugin did the action, and why not. A
/// scope request is answered the same way.
#[derive(Debug, Deserialize)]
pub(crate) struct CallReply {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
}

impl CallReply {
    /// The call's `(ok, error)`: a refusal's error is the plugin's own text, or a plain
    /// refusal when it gave none.
    pub(crate) fn verdict(self) -> (bool, String) {
        self.verdict_or("the plugin refused the action")
    }

    /// A scope request's answer: `Err` a refusal's error, the plugin's own text, or
    /// `refused` when it gave none.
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
            Self { ok: false, error } => (
                false,
                error
                    .filter(|error| !error.is_empty())
                    .unwrap_or_else(|| refused.to_string()),
            ),
        }
    }
}

/// `args`, as a call wrote them, bound to `schema`'s parameters: the `args` object of
/// action `install.action`'s `call` request.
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

/// A handle as the wire names its item: `{"id":…,"key":…}`, both strings, or `None` when
/// `value` is not a handle. Its other fields stay on afkd's side.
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

/// `json` read back as a value of type `ty`, [`to_json`]'s inverse; `None` when it is not
/// one.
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

/// How a fault names type `ty`: `string`, `list[int]`, `one of top, bottom`.
pub(crate) fn spelled(ty: &ValueType) -> String {
    let words = |words: &[String]| format!("one of {}", words.join(", "));
    match ty {
        ValueType::Enum(values) => words(values),
        ValueType::Or(base, values) => format!("{} or {}", spelled(base), words(values)),
        ValueType::List(item) => format!("list[{}]", spelled(item)),
        ValueType::Map(item, _) => format!("map[{}]", spelled(item)),
        other => other.ty().map_or_else(
            || "a value no plugin takes".to_string(),
            |ty| ty.to_string(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_lang::schema::MapKeys;
    use afkd_lang::types::Type;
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
                "@acme/kanban.move_to: parameter list takes string, and was given 3".into(),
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
                json!([0.30000000000000004, 1e21]),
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
