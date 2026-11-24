//! `std:json`'s writing at load (reference §14.10): [`encode_value`] writes a load-time
//! [`Value`] as the text a run's `json.encode` writes, which the engine's encoder makes from
//! the value's type. A load-time value has no type, so the walk follows the value itself and
//! asks a lookup for the declared field order of each struct it meets.
//!
//! - **The text** is RFC 8259 JSON, written by `serde_json`'s compact or two-space pretty
//!   writer, so a string's escapes, a float's shortest form (always with a fraction or an
//!   exponent) and an empty `[]` or `{}` are the engine's.
//! - **A struct** is an object of its fields in declaration order, a nil among them `null`; a
//!   map is an object in its keys' byte-wise order; a member that carries values is an object
//!   of its one key, holding its one value or an object of its values keyed `"0"`, `"1"` and on.
//! - **A value that is not JSON data**, a duration, a time, a proc, a std error, an
//!   instance, or a struct the lookup does not know, gives no text.

use serde::ser::{Error as _, SerializeMap as _};
use serde::{Serialize, Serializer};

use crate::consts::Value;
use crate::reply::ShapeMember;

/// `value` written as JSON text, two spaces per level when `indent`, or `None` when it is
/// not JSON data. `fields` gives the declared field names, in order, of the struct whose
/// qualified identity (§3.6) it is given, or `None` for an identity that names no struct.
#[must_use]
pub fn encode_value(
    value: &Value,
    indent: bool,
    fields: &dyn Fn(&str) -> Option<Vec<String>>,
) -> Option<String> {
    let written = Written { value, fields };
    if indent {
        serde_json::to_string_pretty(&written)
    } else {
        serde_json::to_string(&written)
    }
    .ok()
}

/// A value with the lookup of its structs' fields.
struct Written<'a> {
    value: &'a Value,
    fields: &'a dyn Fn(&str) -> Option<Vec<String>>,
}

impl<'a> Written<'a> {
    /// `value`, a part of this value, with the same lookup.
    const fn part(&self, value: &'a Value) -> Self {
        Self {
            value,
            fields: self.fields,
        }
    }
}

/// The values a member that carries several holds, written as an object keyed by position.
struct Places<'a> {
    of: &'a Written<'a>,
    values: &'a [Value],
}

impl Serialize for Places<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut object = serializer.serialize_map(Some(self.values.len()))?;
        for (place, value) in self.values.iter().enumerate() {
            object.serialize_entry(&ShapeMember::key(place), &self.of.part(value))?;
        }
        object.end()
    }
}

impl Serialize for Written<'_> {
    /// The recursion follows the value: one level per list, map, struct or member it holds.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.value {
            Value::Nil => serializer.serialize_unit(),
            Value::Str(text) => serializer.serialize_str(text),
            Value::Int(n) => serializer.serialize_i64(*n),
            Value::Float(x) => serializer.serialize_f64(x.get()),
            Value::Bool(b) => serializer.serialize_bool(*b),
            Value::List(items) => serializer.collect_seq(items.iter().map(|item| self.part(item))),
            Value::Map(entries) => {
                serializer.collect_map(entries.iter().map(|(key, value)| (key, self.part(value))))
            }
            Value::Struct { name, fields } => {
                let declared = (self.fields)(name)
                    .filter(|declared| declared.len() == fields.len())
                    .ok_or_else(|| S::Error::custom(format!("{name} has no declared fields")))?;
                let mut object = serializer.serialize_map(Some(declared.len()))?;
                for field in &declared {
                    let value = fields
                        .get(field)
                        .ok_or_else(|| S::Error::custom(format!("{name}.{field} is missing")))?;
                    object.serialize_entry(field, &self.part(value))?;
                }
                object.end()
            }
            Value::Member { name, values } if !values.is_empty() => {
                let mut object = serializer.serialize_map(Some(1))?;
                match values.as_slice() {
                    [value] => object.serialize_entry(name, &self.part(value))?,
                    values => object.serialize_entry(name, &Places { of: self, values })?,
                }
                object.end()
            }
            other => Err(S::Error::custom(format!("{other:?} is not JSON data"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consts::{Entries, ProcRef};
    use crate::float::Float;
    use crate::parser::{ERR_MEMBER, OK_MEMBER};

    fn s(text: &str) -> Value {
        Value::Str(text.to_owned())
    }

    fn f(x: f64) -> Value {
        Value::Float(Float::new(x).unwrap())
    }

    fn map(pairs: &[(&str, Value)]) -> Value {
        Value::Map(
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.clone()))
                .collect(),
        )
    }

    fn carried(name: &str, values: Vec<Value>) -> Value {
        Value::Member {
            name: name.to_owned(),
            values,
        }
    }

    /// `Row`'s fields, declared in an order that is not byte-wise.
    fn declared(identity: &str) -> Option<Vec<String>> {
        let names: &[&str] = match identity {
            "Row" => &["name", "level", "seats"],
            "shared.Pair" => &["right", "left"],
            _ => return None,
        };
        Some(names.iter().map(|name| (*name).to_owned()).collect())
    }

    fn compact(value: &Value) -> String {
        encode_value(value, false, &declared).unwrap()
    }

    fn row(seats: Value) -> Value {
        let fields: Entries = [
            ("level".to_owned(), s("high")),
            ("name".to_owned(), s("Kia — 日本")),
            ("seats".to_owned(), seats),
        ]
        .into_iter()
        .collect();
        Value::Struct {
            name: "Row".to_owned(),
            fields,
        }
    }

    #[test]
    fn a_string_is_escaped_as_rfc_8259_asks() {
        let text = "q\" b\\ n\n t\t \u{1} \u{1f} \u{8}\u{c}\r / \u{7f} Kia — 日本 ✓ 🚗";
        assert_eq!(
            compact(&s(text)),
            "\"q\\\" b\\\\ n\\n t\\t \\u0001 \\u001f \\b\\f\\r / \u{7f} Kia — 日本 ✓ 🚗\""
        );
        assert_eq!(compact(&s("")), "\"\"");
    }

    #[test]
    fn a_scalar_is_written_as_the_engine_writes_it() {
        for (n, want) in [
            (i64::MIN, "-9223372036854775808"),
            (i64::MAX, "9223372036854775807"),
            (0, "0"),
        ] {
            assert_eq!(compact(&Value::Int(n)), want, "{n}");
        }
        for (x, want) in [
            (690.0, "690.0"),
            (-0.0, "-0.0"),
            (0.1 + 0.2, "0.30000000000000004"),
            (1e21, "1e+21"),
            (1e-7, "1e-7"),
        ] {
            assert_eq!(compact(&f(x)), want, "{x}");
        }
        assert_eq!(compact(&Value::Bool(true)), "true");
        assert_eq!(compact(&Value::Bool(false)), "false");
        assert_eq!(compact(&Value::Nil), "null");
    }

    #[test]
    fn a_list_and_a_map_are_written_in_their_order() {
        assert_eq!(
            compact(&Value::List(vec![Value::Int(690), Value::Int(-1)])),
            "[690,-1]"
        );
        let keys = map(&[
            ("b", Value::Int(1)),
            ("B", Value::Int(2)),
            ("", Value::Int(3)),
            ("日本", Value::Int(4)),
        ]);
        assert_eq!(compact(&keys), r#"{"":3,"B":2,"b":1,"日本":4}"#);
        assert_eq!(compact(&Value::List(Vec::new())), "[]");
        assert_eq!(compact(&map(&[])), "{}");
        assert_eq!(
            encode_value(&Value::List(Vec::new()), true, &declared).as_deref(),
            Some("[]")
        );
        assert_eq!(
            encode_value(&map(&[]), true, &declared).as_deref(),
            Some("{}")
        );
    }

    #[test]
    fn a_struct_is_written_in_declaration_order() {
        assert_eq!(
            compact(&row(Value::Nil)),
            r#"{"name":"Kia — 日本","level":"high","seats":null}"#
        );
        assert_eq!(
            compact(&row(Value::Int(4))),
            r#"{"name":"Kia — 日本","level":"high","seats":4}"#
        );
        let pair = Value::Struct {
            name: "shared.Pair".to_owned(),
            fields: [
                ("left".to_owned(), Value::Int(1)),
                ("right".to_owned(), Value::Int(2)),
            ]
            .into_iter()
            .collect(),
        };
        assert_eq!(compact(&pair), r#"{"right":2,"left":1}"#);
    }

    #[test]
    fn a_member_is_written_as_its_one_key() {
        assert_eq!(
            compact(&carried("running", vec![Value::Int(2)])),
            r#"{"running":2}"#
        );
        let failed = carried("failed", vec![s("red"), Value::Int(101)]);
        assert_eq!(compact(&failed), r#"{"failed":{"0":"red","1":101}}"#);
        assert_eq!(
            encode_value(&failed, true, &declared).as_deref(),
            Some("{\n  \"failed\": {\n    \"0\": \"red\",\n    \"1\": 101\n  }\n}")
        );
    }

    #[test]
    fn a_result_member_is_written_under_its_exact_name() {
        let worked = carried(OK_MEMBER, vec![Value::Int(3)]);
        assert_eq!(compact(&worked), r#"{"Ok":3}"#);
        let failed = carried(ERR_MEMBER, vec![s("no")]);
        assert_eq!(compact(&failed), r#"{"Err":"no"}"#);
    }

    #[test]
    fn indent_writes_two_spaces_per_level() {
        let list = Value::List(vec![row(Value::Nil)]);
        assert_eq!(
            encode_value(&list, true, &declared).as_deref(),
            Some(
                "[\n  {\n    \"name\": \"Kia — 日本\",\n    \"level\": \"high\",\n    \
                 \"seats\": null\n  }\n]"
            )
        );
    }

    #[test]
    fn what_is_not_json_data_gives_none() {
        let unknown = Value::Struct {
            name: "Other".to_owned(),
            fields: Entries::new(),
        };
        let short = Value::Struct {
            name: "Row".to_owned(),
            fields: [("name".to_owned(), s("Kia"))].into_iter().collect(),
        };
        let misnamed = Value::Struct {
            name: "Row".to_owned(),
            fields: [
                ("level".to_owned(), s("high")),
                ("name".to_owned(), s("Kia")),
                ("size".to_owned(), Value::Int(1)),
            ]
            .into_iter()
            .collect(),
        };
        let rows = [
            Value::Duration(1000),
            Value::Proc(ProcRef::Named("lint".to_owned())),
            Value::Time {
                unix: 0,
                text: None,
            },
            Value::Error([("message".to_owned(), s("no"))].into_iter().collect()),
            unknown,
            short,
            misnamed,
            carried("empty", Vec::new()),
            Value::List(vec![Value::Duration(1)]),
        ];
        for value in rows {
            assert_eq!(encode_value(&value, false, &declared), None, "{value:?}");
        }
    }
}
