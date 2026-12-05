//! A plugin's values as JSON (reference §13.6): the one spelling each manifest type has on the
//! plugin wire, written for what afkd sends and read back from what a plugin sends, so the
//! plugin host and every stand-in for a plugin type a value the one way.
//!
//! `nil` is `null`, and only a `T?` takes it: a field typed `T` sent as `null` is not of its
//! type. A `time.Time` is an integer of unix milliseconds, read to the whole second. A
//! plugin's enum member is its name, and its struct an object holding every field, a field that
//! holds a struct a nested object, typed at every depth. What is wrong in a value read back is
//! named by its path inside the value, `chat.id`, `[1][0].text` ([`JsonFault`]).

use std::collections::BTreeMap;

use serde_json::Value as Json;

use crate::consts::{Entries, Value, UNIX_SECONDS};
use crate::float::Float;
use crate::schema::ValueType;

/// Why a handle's `fields`, as a plugin sent them, do not fit its declared type.
#[derive(Debug)]
pub enum FieldFault<'a> {
    /// A field the handle type does not declare, by name.
    Undeclared(&'a str),
    /// A field whose value is not of its declared type.
    Mistyped {
        /// The field's name.
        name: &'a str,
        /// What the plugin sent for it.
        json: &'a Json,
        /// Its declared type.
        ty: &'a ValueType,
        /// What is wrong in it, and where inside it.
        fault: JsonFault,
    },
}

/// What is wrong with a JSON value read as a type, and where inside the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonFault {
    /// The path from the value to what is wrong, `chat.id` or `[1][0].text`; empty when the
    /// value itself is wrong.
    pub path: String,
    /// What is wrong there.
    pub kind: JsonFaultKind,
    /// The type the value there was to be, for a [`JsonFaultKind::Mistyped`] one.
    pub expected: Option<Box<ValueType>>,
}

/// What is wrong at the end of a [`JsonFault`]'s path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonFaultKind {
    /// The value is not of the type: another kind of JSON, `null` for a type that is not
    /// optional, a number out of range, a word the enum lacks.
    Mistyped,
    /// A struct's field the object leaves out.
    Missing,
    /// A field the struct does not declare.
    Undeclared,
}

impl JsonFault {
    /// The value itself is not of type `ty`.
    fn mistyped(ty: &ValueType) -> Self {
        Self {
            path: String::new(),
            kind: JsonFaultKind::Mistyped,
            expected: Some(Box::new(ty.clone())),
        }
    }

    /// `name`, a field of the struct being read, is `kind`.
    fn field(name: &str, kind: JsonFaultKind) -> Self {
        Self {
            path: name.to_owned(),
            kind,
            expected: None,
        }
    }

    /// The fault as it is when the value it was found in is of type `ty`: a value that is
    /// itself wrong is wrong as `ty`, not as what `ty` wraps.
    fn of_type(mut self, ty: &ValueType) -> Self {
        if self.path.is_empty() && self.kind == JsonFaultKind::Mistyped {
            self.expected = Some(Box::new(ty.clone()));
        }
        self
    }

    /// The fault, found in the value that is struct field `name` of the one being read.
    fn under_field(mut self, name: &str) -> Self {
        self.path = joined(name, &self.path);
        self
    }

    /// The fault, found in item `index` of the list being read.
    fn under_index(mut self, index: usize) -> Self {
        self.path = joined(&format!("[{index}]"), &self.path);
        self
    }

    /// The fault, found in the value at `key` of the map being read.
    fn under_key(mut self, key: &str) -> Self {
        self.path = joined(&format!("[{key:?}]"), &self.path);
        self
    }

    /// The path from `root`, the name of the value the fault was found in: `message.chat.id`,
    /// or `root` alone when the value itself is wrong.
    #[must_use]
    pub fn rooted(&self, root: &str) -> String {
        joined(root, &self.path)
    }
}

/// The path `rest` inside the value at `head`: a field's name follows a dot, an index or a key
/// follows the value directly.
fn joined(head: &str, rest: &str) -> String {
    if rest.is_empty() || rest.starts_with('[') {
        format!("{head}{rest}")
    } else {
        format!("{head}.{rest}")
    }
}

/// `sent`, a handle's `fields` as a plugin wrote them, typed against `declared`: each field
/// it sent, by name, a `null` one `nil` where its type is optional.
///
/// # Errors
///
/// Returns the first field, in `sent`'s order, that `declared` does not take: one it does
/// not declare, or one not of its type, a `null` for a type that is not optional among them.
pub fn typed_fields<'a>(
    sent: &'a serde_json::Map<String, Json>,
    declared: &'a BTreeMap<String, ValueType>,
) -> Result<BTreeMap<String, Value>, FieldFault<'a>> {
    let mut fields = BTreeMap::new();
    for (name, json) in sent {
        let ty = declared.get(name).ok_or(FieldFault::Undeclared(name))?;
        let value = read_json(json, ty).map_err(|fault| FieldFault::Mistyped {
            name,
            json,
            ty,
            fault,
        })?;
        fields.insert(name.clone(), value);
    }
    Ok(fields)
}

/// `value` as JSON of type `ty`, or `None` when it is not a value of `ty`.
#[must_use]
pub fn to_json(value: &Value, ty: &ValueType) -> Option<Json> {
    Some(match (ty, value) {
        (ValueType::Optional(..), Value::Nil) => Json::Null,
        (ValueType::Optional(item, _), value) => to_json(value, item)?,
        (ValueType::Str(_), Value::Str(text)) => Json::String(text.clone()),
        (ValueType::Enum(words), Value::Str(word)) if words.contains(word) => {
            Json::String(word.clone())
        }
        (ValueType::Or(_, words), Value::Str(word)) if words.contains(word) => {
            Json::String(word.clone())
        }
        (ValueType::DeclaredEnum(members), Value::Str(word)) if members.has(word) => {
            Json::String(word.clone())
        }
        // Every field, a field the value lacks its default: a struct built in code holds
        // them all, and one read at load may hold only the written ones.
        (ValueType::PluginStruct(of), Value::Struct { fields, .. } | Value::Map(fields)) => {
            if fields.keys().any(|name| of.field(name).is_none()) {
                return None;
            }
            Json::Object(
                of.fields()
                    .map(|(field, ty)| {
                        let value = fields.get(&field.name).or(field.default.as_ref())?;
                        Some((field.name.clone(), to_json(value, &ty)?))
                    })
                    .collect::<Option<_>>()?,
            )
        }
        (ValueType::Or(base, _), value) => to_json(value, base)?,
        (ValueType::Int { min, max }, Value::Int(n)) if (min..=max).contains(&n) => Json::from(*n),
        (ValueType::Float, Value::Float(f)) => Json::Number(serde_json::Number::from_f64(f.get())?),
        (ValueType::Bool, Value::Bool(b)) => Json::Bool(*b),
        (ValueType::Duration, Value::Duration(ms)) => Json::from(*ms),
        (ValueType::Time, Value::Time { unix, .. }) if UNIX_SECONDS.contains(unix) => {
            Json::from(unix * 1000)
        }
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
#[must_use]
pub fn from_json(json: &Json, ty: &ValueType) -> Option<Value> {
    read_json(json, ty).ok()
}

/// `json` read back as a value of type `ty`, [`to_json`]'s inverse, typed at every depth.
///
/// # Errors
///
/// Returns where inside `json` it is not a value of `ty`, and how: the wrong type, a struct's
/// field it leaves out, or one the struct does not declare.
pub fn read_json(json: &Json, ty: &ValueType) -> Result<Value, JsonFault> {
    Ok(match (ty, json) {
        (ValueType::Optional(..), Json::Null) => Value::Nil,
        (ValueType::Optional(item, _), json) => {
            read_json(json, item).map_err(|fault| fault.of_type(ty))?
        }
        (ValueType::Str(_), Json::String(text)) => Value::Str(text.clone()),
        (ValueType::Enum(words), Json::String(word)) if words.contains(word) => {
            Value::Str(word.clone())
        }
        (ValueType::Or(_, words), Json::String(word)) if words.contains(word) => {
            Value::Str(word.clone())
        }
        (ValueType::DeclaredEnum(members), Json::String(word)) if members.has(word) => {
            Value::Str(word.clone())
        }
        // Every field it declares and no other, each of its type, an optional one as `null`
        // when it holds none: a default fills only a literal in code, never what a plugin
        // left out.
        (ValueType::PluginStruct(of), Json::Object(entries)) => {
            let mut fields = Entries::new();
            for (field, ty) in of.fields() {
                let Some(json) = entries.get(&field.name) else {
                    return Err(JsonFault::field(&field.name, JsonFaultKind::Missing));
                };
                let value = read_json(json, &ty).map_err(|fault| fault.under_field(&field.name))?;
                fields.insert(field.name.clone(), value);
            }
            if let Some(name) = entries.keys().find(|name| of.field(name).is_none()) {
                return Err(JsonFault::field(name, JsonFaultKind::Undeclared));
            }
            Value::Map(fields)
        }
        (ValueType::Or(base, _), json) => {
            read_json(json, base).map_err(|fault| fault.of_type(ty))?
        }
        (ValueType::Int { min, max }, Json::Number(n)) => Value::Int(
            n.as_i64()
                .filter(|n| (min..=max).contains(&n))
                .ok_or_else(|| JsonFault::mistyped(ty))?,
        ),
        // JSON has one number type, so a whole number reads as a float too: `4` is `4.0`.
        (ValueType::Float, Json::Number(n)) => Value::Float(
            n.as_f64()
                .and_then(Float::new)
                .ok_or_else(|| JsonFault::mistyped(ty))?,
        ),
        (ValueType::Bool, Json::Bool(b)) => Value::Bool(*b),
        (ValueType::Duration, Json::Number(n)) => Value::Duration(
            n.as_i64()
                .filter(|ms| *ms >= 0)
                .ok_or_else(|| JsonFault::mistyped(ty))?,
        ),
        // A time holds whole seconds, so the milliseconds past the second are dropped, before
        // the epoch as after it.
        (ValueType::Time, Json::Number(n)) => Value::Time {
            unix: n
                .as_i64()
                .map(|ms| ms.div_euclid(1000))
                .filter(|seconds| UNIX_SECONDS.contains(seconds))
                .ok_or_else(|| JsonFault::mistyped(ty))?,
            text: None,
        },
        (ValueType::List(item), Json::Array(items)) => Value::List(
            items
                .iter()
                .enumerate()
                .map(|(at, json)| read_json(json, item).map_err(|fault| fault.under_index(at)))
                .collect::<Result<_, _>>()?,
        ),
        (ValueType::Map(item, _), Json::Object(entries)) => Value::Map(
            entries
                .iter()
                .map(|(key, json)| {
                    let value = read_json(json, item).map_err(|fault| fault.under_key(key))?;
                    Ok((key.clone(), value))
                })
                .collect::<Result<Entries, JsonFault>>()?,
        ),
        _ => return Err(JsonFault::mistyped(ty)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::MapKeys;
    use crate::types::Type;
    use serde_json::json;

    fn text(t: &str) -> Value {
        Value::Str(t.into())
    }

    /// A time a plugin sent: whole seconds, no text.
    fn time(unix: i64) -> Value {
        Value::Time { unix, text: None }
    }

    /// `ty?`, as a manifest's type reads.
    fn optional(ty: ValueType) -> ValueType {
        let checked = Type::optional(ty.checked());
        ValueType::Optional(Box::new(ty), checked)
    }

    /// `@test/tracker`'s struct `Workspace`: a secret `api_key`, a defaulted `base_url` and
    /// `watch`, and an optional `team`.
    fn workspace() -> ValueType {
        let read = crate::manifest::read(
            include_str!("../../tests/conformance_plugins/@test/tracker/afkd-plugin.toml"),
            "@test/tracker",
            crate::PluginShape::Provider,
        )
        .expect("the @test/tracker stand-in reads");
        ValueType::PluginStruct(
            read.schema
                .structs
                .struct_type("Workspace")
                .expect("the stand-in declares Workspace"),
        )
    }

    #[test]
    fn each_type_has_one_json_spelling_that_reads_back() {
        let int = ValueType::Int { min: 0, max: 10 };
        let float = |value| Value::Float(Float::new(value).unwrap());
        let workspace_of = |team: Value| {
            Value::Map(Entries::from([
                ("api_key".to_owned(), text("lin_api_秘密")),
                ("base_url".to_owned(), text("https://tracker.example.com")),
                ("team".to_owned(), team),
                ("watch".to_owned(), Value::List(vec![text("Urgent")])),
            ]))
        };
        let workspace_json = |team: Json| {
            json!({"api_key": "lin_api_秘密", "base_url": "https://tracker.example.com",
                "team": team, "watch": ["Urgent"]})
        };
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
                ValueType::list(ValueType::words(&["Bug", "Chore"])),
                Value::List(vec![text("Chore"), text("Bug")]),
                json!(["Chore", "Bug"]),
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
            // A time is unix milliseconds, before the epoch as after it.
            (
                ValueType::Time,
                time(1_767_268_800),
                json!(1_767_268_800_000_i64),
            ),
            (ValueType::Time, time(-86_400), json!(-86_400_000)),
            (
                ValueType::list(ValueType::Time),
                Value::List(vec![time(0), time(1_767_268_800)]),
                json!([0, 1_767_268_800_000_i64]),
            ),
            // `nil` is `null`, and a value of an optional type is the value itself.
            (optional(int.clone()), Value::Nil, json!(null)),
            (optional(int.clone()), Value::Int(0), json!(0)),
            (optional(ValueType::Time), Value::Nil, json!(null)),
            (
                optional(ValueType::Time),
                time(1_767_268_800),
                json!(1_767_268_800_000_i64),
            ),
            (
                optional(ValueType::list(ValueType::string())),
                Value::List(vec![text("ENG-1"), text("見出し ✓")]),
                json!(["ENG-1", "見出し ✓"]),
            ),
            (
                optional(ValueType::list(ValueType::string())),
                Value::Nil,
                json!(null),
            ),
            // A struct's optional field is on the wire whether it holds a value or `nil`.
            (
                workspace(),
                workspace_of(text("ENG — エンジ")),
                workspace_json(json!("ENG — エンジ")),
            ),
            (
                optional(workspace()),
                workspace_of(Value::Nil),
                workspace_json(json!(null)),
            ),
            (optional(workspace()), Value::Nil, json!(null)),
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
        // Only an optional type takes `nil`, either way.
        assert_eq!(from_json(&json!(null), &ValueType::string()), None);
        assert_eq!(from_json(&json!(null), &int), None);
        assert_eq!(to_json(&Value::Nil, &ValueType::string()), None);
        assert_eq!(
            from_json(&json!([null]), &optional(ValueType::list(int.clone()))),
            None,
            "an optional list's items are not optional"
        );
        // A struct on the wire holds every field, an optional one too.
        assert_eq!(
            from_json(
                &json!({"api_key": "k", "base_url": "https://x", "watch": []}),
                &workspace()
            ),
            None
        );
        // A struct built in code without its optional field sends it as `null`.
        assert_eq!(
            to_json(
                &Value::Struct {
                    name: "@test/tracker.Workspace".into(),
                    fields: Entries::from([("api_key".to_owned(), text("k"))]),
                },
                &workspace()
            ),
            Some(
                json!({"api_key": "k", "base_url": "https://tracker.example.com",
                "team": null, "watch": ["Urgent"]})
            )
        );
    }

    /// `@test/bot`'s `Message`, which holds a `Chat` and its own reply, and the keyboard of
    /// `list[list[Button]]` its `send` takes.
    fn bot() -> crate::schema::PluginSchema {
        let manifest = "name = \"@test/bot\"\nversion = \"0.1.0\"\nproto = 2\n\
            shape = \"provider\"\nexec = \"afkd-test-bot\"\n\n\
            [[struct]]\nname = \"Message\"\n\
            [[struct.field]]\nname = \"text\"\ntype = \"str\"\n\
            [[struct.field]]\nname = \"chat\"\ntype = \"Chat\"\n\
            [[struct.field]]\nname = \"reply_to_message\"\ntype = \"Message?\"\n\n\
            [[struct]]\nname = \"Chat\"\n\
            [[struct.field]]\nname = \"id\"\ntype = \"int\"\n\n\
            [[struct]]\nname = \"Button\"\n\
            [[struct.field]]\nname = \"text\"\ntype = \"str\"\n\n\
            [[action]]\nname = \"send\"\n\
            [[action.param]]\nname = \"keyboard\"\ntype = \"list[list[Button]]\"\n\
            required = true\n";
        crate::manifest::read(manifest, "@test/bot", crate::PluginShape::Provider)
            .expect("the bot manifest reads")
            .schema
    }

    fn struct_of(schema: &crate::schema::PluginSchema, name: &str) -> ValueType {
        ValueType::PluginStruct(schema.structs.struct_type(name).expect("declared"))
    }

    #[test]
    fn a_recursive_message_and_a_list_of_lists_round_trip_as_nested_json() {
        let schema = bot();
        let message = struct_of(&schema, "Message");
        let chat = |id: i64| Value::Map(Entries::from([("id".to_owned(), Value::Int(id))]));
        let value = Value::Map(Entries::from([
            ("text".to_owned(), text("こんにちは")),
            ("chat".to_owned(), chat(-1001)),
            (
                "reply_to_message".to_owned(),
                Value::Map(Entries::from([
                    ("text".to_owned(), text("元")),
                    ("chat".to_owned(), chat(-1001)),
                    ("reply_to_message".to_owned(), Value::Nil),
                ])),
            ),
        ]));
        let want = json!({"text": "こんにちは", "chat": {"id": -1001},
            "reply_to_message": {"text": "元", "chat": {"id": -1001}, "reply_to_message": null}});
        assert_eq!(to_json(&value, &message), Some(want.clone()));
        assert_eq!(from_json(&want, &message), Some(value));

        let keyboard = param_type(&schema, "send");
        let rows = Value::List(vec![
            Value::List(vec![button("はい"), button("いいえ")]),
            Value::List(vec![]),
            Value::List(vec![button("⏎")]),
        ]);
        let json = json!([[{"text": "はい"}, {"text": "いいえ"}], [], [{"text": "⏎"}]]);
        assert_eq!(to_json(&rows, &keyboard), Some(json.clone()));
        assert_eq!(from_json(&json, &keyboard), Some(rows));
    }

    /// A `Button` as a nested struct reads back.
    fn button(label: &str) -> Value {
        Value::Map(Entries::from([("text".to_owned(), text(label))]))
    }

    /// The type of the first parameter of an action.
    fn param_type(schema: &crate::schema::PluginSchema, action: &str) -> ValueType {
        match &schema.actions[action].params[0].ty {
            crate::schema::ParamType::Value(ty) => ty.clone(),
            other => panic!("a value parameter, not {other:?}"),
        }
    }

    #[test]
    fn a_fault_names_its_path_inside_the_value() {
        let schema = bot();
        let message = struct_of(&schema, "Message");
        let keyboard = param_type(&schema, "send");
        let fault = |json: Json, ty: &ValueType| {
            let fault = read_json(&json, ty).expect_err("a fault");
            (fault.path, fault.kind)
        };
        let at = |path: &str, kind| (path.to_owned(), kind);

        // A nested id of another type, however deep the message sits in its replies.
        let sent = json!({"text": "t", "chat": {"id": "7"}, "reply_to_message": null});
        assert_eq!(
            fault(sent, &message),
            at("chat.id", JsonFaultKind::Mistyped)
        );
        let sent = json!({"text": "t", "chat": {"id": 7},
            "reply_to_message": {"text": "u", "chat": {"id": 1.5}, "reply_to_message": null}});
        assert_eq!(
            fault(sent, &message),
            at("reply_to_message.chat.id", JsonFaultKind::Mistyped)
        );
        // A field a nested object leaves out, and one it adds.
        let sent = json!({"text": "t", "chat": {}, "reply_to_message": null});
        assert_eq!(fault(sent, &message), at("chat.id", JsonFaultKind::Missing));
        let sent = json!({"text": "t", "chat": {"id": 7, "title": "x"}, "reply_to_message": null});
        assert_eq!(
            fault(sent, &message),
            at("chat.title", JsonFaultKind::Undeclared)
        );
        // Where in a list of lists, and the value itself.
        let sent = json!([[{"text": "a"}], [{"text": "b"}, {"text": 9}]]);
        assert_eq!(
            fault(sent, &keyboard),
            at("[1][1].text", JsonFaultKind::Mistyped)
        );
        assert_eq!(
            fault(json!([{"text": "a"}]), &keyboard),
            at("[0]", JsonFaultKind::Mistyped)
        );
        assert_eq!(
            fault(json!("a"), &keyboard),
            at("", JsonFaultKind::Mistyped)
        );

        // What the value there was to be, an optional one as it is written.
        let sent = json!({"text": "t", "chat": {"id": 7}, "reply_to_message": 3});
        let wrong = read_json(&sent, &message).expect_err("a fault");
        assert_eq!(
            wrong.expected.map(|ty| ty.checked().to_string()).as_deref(),
            Some("bot.Message?")
        );
        // The fault read from the field a plugin sent it as.
        let wrong = |path: &str| JsonFault {
            path: path.to_owned(),
            kind: JsonFaultKind::Mistyped,
            expected: None,
        };
        assert_eq!(wrong("chat.id").rooted("message"), "message.chat.id");
        assert_eq!(wrong("[1][0].text").rooted("value"), "value[1][0].text");
        assert_eq!(wrong("").rooted("value"), "value");
        let declared = BTreeMap::from([("message".to_owned(), message)]);
        let sent = json!({"message": {"text": "t", "chat": {"id": "7"}, "reply_to_message": null}});
        let Json::Object(sent) = sent else {
            unreachable!("an object")
        };
        let Err(FieldFault::Mistyped { name, fault, .. }) = typed_fields(&sent, &declared) else {
            panic!("a mistyped field");
        };
        assert_eq!(fault.rooted(name), "message.chat.id");
    }

    #[test]
    fn a_time_reads_to_the_whole_second_within_the_calendar() {
        // The milliseconds past the second are dropped, toward the past before the epoch.
        assert_eq!(
            from_json(&json!(1_767_268_800_123_i64), &ValueType::Time),
            Some(time(1_767_268_800))
        );
        assert_eq!(from_json(&json!(-1), &ValueType::Time), Some(time(-1)));
        let (first, last) = (*UNIX_SECONDS.start(), *UNIX_SECONDS.end());
        assert_eq!(
            from_json(&json!(last * 1000 + 999), &ValueType::Time),
            Some(time(last))
        );
        assert_eq!(
            from_json(&json!(first * 1000), &ValueType::Time),
            Some(time(first))
        );
        // Past the calendar, not a whole number, or not a number at all is no time.
        for json in [
            json!((last + 1) * 1000),
            json!(first * 1000 - 1),
            json!(i64::MAX),
            json!(u64::MAX),
            json!(1_767_268_800_000.5),
            json!("2026-01-01T12:00:00Z"),
        ] {
            assert_eq!(from_json(&json, &ValueType::Time), None, "{json}");
        }
        assert_eq!(to_json(&time(last + 1), &ValueType::Time), None);
        // The text a load-time time carries is no part of what a plugin is sent.
        let read = Value::Time {
            unix: 0,
            text: Some("1970-01-01T00:00:00+00:00".into()),
        };
        assert_eq!(to_json(&read, &ValueType::Time), Some(json!(0)));
        assert_eq!(to_json(&Value::Int(0), &ValueType::Time), None);
    }

    #[test]
    fn a_handles_fields_are_typed_and_null_is_nil_only_where_optional() {
        let declared = BTreeMap::from([
            ("title".to_owned(), ValueType::string()),
            (
                "estimate".to_owned(),
                optional(ValueType::Int {
                    min: i64::MIN,
                    max: i64::MAX,
                }),
            ),
            ("due".to_owned(), optional(ValueType::Time)),
        ]);
        let sent = |json: Json| match json {
            Json::Object(fields) => fields,
            _ => unreachable!("fields are an object"),
        };
        // A field sent `null` is `nil`; one left out is not among them.
        let fields = sent(
            json!({"title": "Fix the login — ログイン", "estimate": null,
            "due": 1_767_268_800_999_i64}),
        );
        assert_eq!(
            typed_fields(&fields, &declared).expect("typed"),
            BTreeMap::from([
                ("title".to_owned(), text("Fix the login — ログイン")),
                ("estimate".to_owned(), Value::Nil),
                ("due".to_owned(), time(1_767_268_800)),
            ])
        );
        let fields = sent(json!({"estimate": 0}));
        assert_eq!(
            typed_fields(&fields, &declared).expect("typed"),
            BTreeMap::from([("estimate".to_owned(), Value::Int(0))])
        );
        // `null` for a type that is not optional is not of it.
        let fields = sent(json!({"title": null}));
        assert!(matches!(
            typed_fields(&fields, &declared),
            Err(FieldFault::Mistyped {
                name: "title",
                json: Json::Null,
                ..
            })
        ));
        let fields = sent(json!({"assignee": null}));
        assert!(matches!(
            typed_fields(&fields, &declared),
            Err(FieldFault::Undeclared("assignee"))
        ));
    }
}
