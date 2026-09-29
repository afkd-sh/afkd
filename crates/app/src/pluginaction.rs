//! A trigger hook's plugin actions and values against the manifest that declares them
//! (lang-v2 §16.3): the typing half of the trigger wire's `call` request, beside the wire
//! half in [`crate::plugintrigger`].
//!
//! The checker leaves plugin actions open — it checks no action name or argument at load —
//! so this is where a call is bound and typed, the moment it runs:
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
//! - **Values.** A value the `hello` reply supplied is read back by the same table, so
//!   `"me": 42` for a `string` value is a fault naming what was supplied.
//!
//! Every fault names the action or value as `<install>.<name>`, the way the failure text
//! of the `afkd.Result` it would have been names it.

use std::collections::BTreeMap;

use afkd_lang::schema::{CallSchema, ParamSchema};
use afkd_lang::{Value, ValueType};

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
    to_json(value, &param.ty).ok_or_else(|| {
        format!(
            "parameter {} takes {}, and was given {value}",
            param.name,
            spelled(&param.ty)
        )
    })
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
                .collect::<Option<BTreeMap<_, _>>>()?,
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
    use serde_json::json;

    /// The fixture manifest's `move_to`: a required positional `list`, and two named-only
    /// params, `at` an enum defaulted to `top` and `note` optional with no default.
    fn move_to() -> CallSchema {
        let param = |name: &str, ty: ValueType, named_only: bool| ParamSchema {
            name: name.into(),
            ty,
            named_only,
            required: false,
            default: None,
        };
        CallSchema {
            params: vec![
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

    #[test]
    fn arguments_bind_by_position_then_name_with_defaults_filled() {
        let bound = bind(
            "@acme/kanban",
            "move_to",
            &move_to(),
            vec![(None, text("In Progress — 進行中 ✓\n\"quoted\" `$(id)`"))],
        )
        .expect("binds");
        assert_eq!(
            serde_json::Value::Object(bound),
            json!({"list": "In Progress — 進行中 ✓\n\"quoted\" `$(id)`", "at": "top"}),
            "the defaulted `at` is filled, the optional `note` left out"
        );
        let bound = bind(
            "@acme/kanban",
            "move_to",
            &move_to(),
            vec![
                (Some("note".into()), text("")),
                (Some("at".into()), text("bottom")),
                (Some("list".into()), text("Done")),
            ],
        )
        .expect("binds");
        assert_eq!(
            serde_json::Value::Object(bound),
            json!({"list": "Done", "at": "bottom", "note": ""})
        );
    }

    #[test]
    fn what_binds_to_no_parameter_or_the_wrong_type_is_a_fault() {
        let fault = |args: Vec<(Option<String>, Value)>| {
            bind("@acme/kanban", "move_to", &move_to(), args).expect_err("a fault")
        };
        assert_eq!(
            fault(vec![(None, text("a")), (None, text("b"))]),
            "@acme/kanban.move_to: takes 1 positional argument, and was given more"
        );
        assert_eq!(
            fault(vec![
                (None, text("a")),
                (Some("colour".into()), text("red"))
            ]),
            "@acme/kanban.move_to: has no parameter colour"
        );
        assert_eq!(
            fault(vec![(None, text("a")), (Some("list".into()), text("b"))]),
            "@acme/kanban.move_to: parameter list is passed twice"
        );
        assert_eq!(
            fault(vec![(Some("at".into()), text("top"))]),
            "@acme/kanban.move_to: parameter list is required"
        );
        assert_eq!(
            fault(vec![(None, text("a")), (Some("at".into()), text("middle"))]),
            "@acme/kanban.move_to: parameter at takes one of top, bottom, and was given \"middle\""
        );
        assert_eq!(
            fault(vec![(None, Value::Int(3))]),
            "@acme/kanban.move_to: parameter list takes string, and was given 3"
        );
    }

    #[test]
    fn each_type_has_one_json_spelling_that_reads_back() {
        let int = ValueType::Int { min: 0, max: 10 };
        let cases = [
            (ValueType::string(), text("看板 ✓"), json!("看板 ✓")),
            (ValueType::string(), text(""), json!("")),
            (int.clone(), Value::Int(7), json!(7)),
            (ValueType::Bool, Value::Bool(false), json!(false)),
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
                Value::Map(BTreeMap::from([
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
    }
}
