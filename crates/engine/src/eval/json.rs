//! `std:json`'s reading and writing (reference §14.10). [`decode`] reads the whole of a text as
//! a type, as `json.decode[T](text)` does; [`reply`] reads a typed agent's reply (§7.4) the
//! same way, the value under [`REPLY_KEY`] of the object the reply is; and [`arguments`] reads
//! a tool call's arguments (§7.6) as the parameters of its tool. [`encode`] writes the text
//! `json.encode` makes, in the same shape, so `decode` reads it back as the value it was.
//!
//! - **The text** is RFC 8259 JSON, refused past [`MAX_TEXT`] bytes before it is read,
//!   and past [`MAX_DEPTH`] levels of nesting by an iterative scan before `serde_json`,
//!   which recurses, reads it. A duplicated object key keeps its last value.
//! - **A value that does not fit** is an error naming where it stands and both what it is
//!   and what its type needs: `items[0].id is a number, not a string`.
//! - **A key a struct has no field for** is skipped by `decode`, at every depth, and a
//!   misfit in a typed reply and in a tool call's arguments, whose schema names every key.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use afkd_lang::{Float, ReplyEnum, ReplyShape, Shape, ShapeField, ShapeMember, REPLY_KEY};
use serde::ser::{Error as _, SerializeMap as _};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{error::Category, Map, Number, Value};

use super::value::{MemberVal, Val};
use super::MAX_TEXT;

/// The deepest nesting a text may hold: arrays and objects open at once.
const MAX_DEPTH: usize = 128;

/// One step of the place a misfit names.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// An object's key, written as it is, after a `.` unless it comes first, or as `["key"]`
    /// when it is empty or holds `.`, `[`, `]`, `"` or `\`.
    Key(String),
    /// An array's item, from 0, written `[n]`.
    Index(usize),
    /// A map's key, always written `["key"]`: `["日本"]`.
    Entry(String),
}

/// A JSON number written as an integer that fits in 64 bits. `serde_json` keeps every other
/// number as a double, `-0` too, which cannot be told from `-0.0` and reads as `0`.
fn int(n: &Number) -> Option<i64> {
    let negative_zero = n.as_f64().is_some_and(|x| x == 0.0 && x.is_sign_negative());
    n.as_i64().or_else(|| negative_zero.then_some(0))
}

/// A JSON number as the nearest float. `serde_json` refuses a number too large for a
/// double, so every one it read has one.
fn float(n: &Number) -> Option<Float> {
    n.as_f64().and_then(Float::new)
}

/// The JSON type of `value` as a message names it.
fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a bool",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// `<where> is <is>, not <needs>`, where `at` says where.
fn is_not(at: &[Step], is: &str, needs: &str) -> String {
    format!("{} is {is}, not {needs}", shown(at))
}

/// The place `at` reaches: `items[0].id`, `["a.b"]`, or `the document` for none.
fn shown(at: &[Step]) -> String {
    if at.is_empty() {
        return "the document".to_owned();
    }
    let mut out = String::new();
    for step in at {
        match step {
            Step::Key(key) | Step::Entry(key)
                if matches!(step, Step::Entry(_))
                    || key.is_empty()
                    || key.contains(['.', '[', ']', '"', '\\']) =>
            {
                let escaped = key.replace('\\', "\\\\").replace('"', "\\\"");
                let _ = write!(out, "[\"{escaped}\"]");
            }
            Step::Key(key) | Step::Entry(key) => {
                if !out.is_empty() {
                    out.push('.');
                }
                out.push_str(key);
            }
            Step::Index(index) => {
                let _ = write!(out, "[{index}]");
            }
        }
    }
    out
}

/// A typed agent's reply `text` (§9.3) read as `shape`: the value under [`REPLY_KEY`]
/// of the object the reply is, or the message of where it falls short. All or nothing:
/// the first misfit is the error, and no part of the value is kept. An extra key on a
/// struct is still a misfit, as the schema sent to the model names every key; a missing or
/// `null` optional is `nil`, a struct is a map that holds each of its fields, and an enum's
/// member that carries values is an object of its one key.
pub(super) fn reply(text: &str, shape: &ReplyShape) -> Result<Val, String> {
    if text.len() > MAX_TEXT {
        return Err(format!(
            "the reply is {} bytes, over the 16 MiB limit",
            text.len()
        ));
    }
    let document = document(text).map_err(|e| format!("the reply is {e}"))?;
    let misfit = |why: String| format!("the reply does not fit {}: {why}", shape.shown);
    let Value::Object(members) = &document else {
        return Err(misfit(is_not(&[], kind(&document), "an object")));
    };
    let mut at = vec![Step::Key(REPLY_KEY.to_owned())];
    Typed {
        shape,
        unknown: UnknownKey::Refuse,
    }
    .decode(members.get(REPLY_KEY), &shape.root, &mut at)
    .map_err(misfit)
}

/// Where and why a text does not decode into a type (§14.10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Misfit {
    /// Where the value falls short, as [`shown`] writes a place: `[1].reason`, or `""` for
    /// the root and for the text itself.
    pub(super) path: String,
    /// Why: `[1].reason is missing, not a string`.
    pub(super) message: String,
}

/// `json.decode[T](text)` (§14.10): the whole of `text` read as `shape`, as a typed reply's
/// value is, with no object around it: all or nothing, an extra key on a struct skipped at
/// every depth, and a missing or `null` optional `nil`, at the root too. Within [`MAX_TEXT`]
/// and [`MAX_DEPTH`].
pub(super) fn decode(text: &str, shape: &ReplyShape) -> Result<Val, Misfit> {
    let document = document(text).map_err(|message| Misfit {
        path: String::new(),
        message,
    })?;
    let mut at = Vec::new();
    Typed {
        shape,
        unknown: UnknownKey::Skip,
    }
    .decode(Some(&document), &shape.root, &mut at)
    .map_err(|message| Misfit {
        path: if at.is_empty() {
            String::new()
        } else {
            shown(&at)
        },
        message,
    })
}

/// A tool call's `arguments` (§9.8), the object an agent sent, read as the parameters of
/// `input`, the struct of those the tool takes: each key a parameter, its value read as the
/// parameter's type as `json.decode` reads a struct's field, all or nothing; an extra key, at
/// any depth, is a misfit, as in a typed reply. A parameter `required` marks must be there,
/// unless it is a `T?`; one it does not is left out, for the call to give its default. No
/// arguments at all, or `null`, are an empty object.
pub(super) fn arguments(
    arguments: &Value,
    input: &ReplyShape,
    required: &[bool],
) -> Result<BTreeMap<String, Val>, String> {
    let Shape::Struct(root) = input.root else {
        return Err(format!("{} takes no arguments", input.shown));
    };
    let declared = &input.structs[root];
    let empty = Map::new();
    let members = match arguments {
        Value::Object(members) => members,
        Value::Null => &empty,
        other => return Err(format!("the arguments are {}, not an object", kind(other))),
    };
    let mut at = Vec::new();
    if let Some(extra) = members
        .keys()
        .find(|key| !declared.fields.iter().any(|field| field.name == **key))
    {
        at.push(Step::Key(extra.clone()));
        return Err(format!(
            "{} is not a parameter of {}",
            shown(&at),
            declared.name
        ));
    }
    let typed = Typed {
        shape: input,
        unknown: UnknownKey::Refuse,
    };
    let mut values = BTreeMap::new();
    for (field, required) in declared.fields.iter().zip(required) {
        let value = members.get(&field.name);
        if value.is_none() && !required {
            continue;
        }
        at.push(Step::Key(field.name.clone()));
        values.insert(
            field.name.clone(),
            typed.decode(value, &field.shape, &mut at)?,
        );
        at.pop();
    }
    Ok(values)
}

/// What a walk does with a key an object holds that its struct has no field for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnknownKey {
    /// It is a misfit: a typed reply and a tool call's arguments are read against a schema
    /// that names every key, so an extra one means the model got it wrong.
    Refuse,
    /// It is left unread, at every depth: `json.decode` takes the fields a struct names.
    Skip,
}

/// A walk of a reply's value against its shape.
struct Typed<'s> {
    shape: &'s ReplyShape,
    /// What a key a struct has no field for is.
    unknown: UnknownKey,
}

impl Typed<'_> {
    /// `value`, found at `at`, as a value of `shape`; `None` for a member that is missing.
    /// The recursion follows the document, which [`document`] bounds. On a misfit `at` is
    /// left at the step where the value falls short.
    fn decode(
        &self,
        value: Option<&Value>,
        shape: &Shape,
        at: &mut Vec<Step>,
    ) -> Result<Val, String> {
        // A position written as a described alias decodes as the type it names.
        let shape = shape.plain();
        let needs_here = |shape| needs(shape, self.shape);
        let value = match (value, shape) {
            (None | Some(Value::Null), Shape::Optional(_)) => return Ok(Val::Nil),
            (Some(value), Shape::Optional(inner)) => return self.decode(Some(value), inner, at),
            (None, _) => return Err(is_not(at, "missing", &needs_here(shape))),
            (Some(value), _) => value,
        };
        let wrong = |at: &[Step]| is_not(at, kind(value), &needs_here(shape));
        Ok(match (shape, value) {
            (Shape::String, Value::String(text)) => Val::Str(text.clone()),
            (Shape::Bool, Value::Bool(b)) => Val::Bool(*b),
            (Shape::Int, Value::Number(n)) => match int(n) {
                Some(n) => Val::Int(n),
                None => return Err(is_not(at, &n.to_string(), "an int")),
            },
            (Shape::Float, Value::Number(n)) => match float(n) {
                Some(x) => Val::Float(x),
                None => return Err(is_not(at, &n.to_string(), "a float")),
            },
            (Shape::Enum { members, .. }, Value::String(word)) => {
                if !members.contains(word) {
                    return Err(is_not(at, &quoted(word), &needs_here(shape)));
                }
                Val::Str(word.clone())
            }
            (Shape::List(item), Value::Array(items)) => {
                let mut list = Vec::with_capacity(items.len());
                for (index, value) in items.iter().enumerate() {
                    at.push(Step::Index(index));
                    list.push(self.decode(Some(value), item, at)?);
                    at.pop();
                }
                Val::List(list)
            }
            (Shape::Map(keyed, item), Value::Object(members)) => {
                let mut map = BTreeMap::new();
                for (key, value) in members {
                    at.push(Step::Entry(key.clone()));
                    // A key of an enum is one of its members, as that enum's value is.
                    if **keyed != Shape::String {
                        self.decode(Some(&Value::String(key.clone())), keyed, at)?;
                    }
                    map.insert(key.clone(), self.decode(Some(value), item, at)?);
                    at.pop();
                }
                Val::Map(map)
            }
            (Shape::Struct(i), Value::Object(members)) => self.fields(*i, members, at)?,
            (Shape::Tagged(i), Value::String(word)) => {
                let declared = &self.shape.enums[*i];
                let plain = declared
                    .members
                    .iter()
                    .any(|member| member.name == *word && member.values.is_empty());
                if !plain {
                    return Err(is_not(at, &quoted(word), &needs_here(shape)));
                }
                Val::Str(word.clone())
            }
            (Shape::Tagged(i), Value::Object(members)) => self.member(*i, members, at)?,
            _ => return Err(wrong(at)),
        })
    }

    /// The object `members`, found at `at`, as a member of enum `i` of the shape that
    /// carries values: its one key names the member, and holds its one value, or an object
    /// of its values keyed by position.
    fn member(
        &self,
        i: usize,
        members: &Map<String, Value>,
        at: &mut Vec<Step>,
    ) -> Result<Val, String> {
        let declared = &self.shape.enums[i];
        let mut keys = members.iter();
        let (Some((name, held)), None) = (keys.next(), keys.next()) else {
            return Err(format!(
                "{} holds {} keys, not one member of {}",
                shown(at),
                members.len(),
                declared.name
            ));
        };
        at.push(Step::Key(name.clone()));
        let Some(member) = declared.carrying(name) else {
            let names: Vec<String> = carrying(declared).map(quoted).collect();
            let those = match names.as_slice() {
                [one] => format!("that is {one}"),
                names => format!("those are {}", joined(names, "and")),
            };
            return Err(format!(
                "{} is not a member of {} that carries values; {those}",
                shown(at),
                declared.name
            ));
        };
        let values = match member.values.as_slice() {
            [one] => vec![self.decode(Some(held), one, at)?],
            shapes => {
                let Value::Object(places) = held else {
                    return Err(is_not(at, kind(held), "an object"));
                };
                let keys: Vec<String> = (0..shapes.len()).map(ShapeMember::key).collect();
                if let Some(extra) = places.keys().find(|key| !keys.contains(key)) {
                    at.push(Step::Key(extra.clone()));
                    return Err(format!(
                        "{} is not a value of {}.{}",
                        shown(at),
                        declared.name,
                        member.name
                    ));
                }
                let mut values = Vec::with_capacity(shapes.len());
                for (key, shape) in keys.into_iter().zip(shapes) {
                    let value = places.get(&key);
                    at.push(Step::Key(key));
                    values.push(self.decode(value, shape, at)?);
                    at.pop();
                }
                values
            }
        };
        at.pop();
        Ok(Val::Member(Box::new(MemberVal {
            name: member.name.clone(),
            values,
        })))
    }

    /// The object `members`, found at `at`, as struct `i` of the shape: each field, and
    /// under `Refuse` no other key.
    fn fields(
        &self,
        i: usize,
        members: &Map<String, Value>,
        at: &mut Vec<Step>,
    ) -> Result<Val, String> {
        let declared = &self.shape.structs[i];
        if self.unknown == UnknownKey::Refuse {
            if let Some(extra) = members
                .keys()
                .find(|key| !declared.fields.iter().any(|field| field.name == **key))
            {
                at.push(Step::Key(extra.clone()));
                return Err(format!("{} is not a field of {}", shown(at), declared.name));
            }
        }
        let mut fields = BTreeMap::new();
        for field in &declared.fields {
            at.push(Step::Key(field.name.clone()));
            let value = self.decode(members.get(&field.name), &field.shape, at)?;
            fields.insert(field.name.clone(), value);
            at.pop();
        }
        Ok(Val::Map(fields))
    }
}

/// `json.encode(value, ~indent)` (§14.10): `value` written as JSON text in `shape`, its
/// type's. A struct is an object of its fields in declaration order, a nil optional among
/// them `null`; a map is an object in its keys' byte-wise order; an enum is its member's name,
/// or for a member that carries values an object of its one key, holding its one value or an
/// object of its values keyed `"0"`, `"1"` and on;
/// a float is written shortest, always with a fraction or an exponent; a string is escaped
/// as RFC 8259 asks, and nothing more. `indent` writes two spaces per level, one member or
/// item per line, and an empty list or object as `[]` or `{}`; without it the text holds no
/// whitespace. The error is the message of a value that does not fit its shape, which the
/// checker rules out.
pub(super) fn encode(value: &Val, shape: &ReplyShape, indent: bool) -> Result<String, String> {
    let encoded = Encoded {
        value,
        shape: &shape.root,
        reply: shape,
    };
    let text = if indent {
        serde_json::to_string_pretty(&encoded)
    } else {
        serde_json::to_string(&encoded)
    };
    text.map_err(|e| e.to_string())
}

/// A value with the shape it is written in, a part of `reply`'s.
struct Encoded<'a> {
    value: &'a Val,
    shape: &'a Shape,
    reply: &'a ReplyShape,
}

impl<'a> Encoded<'a> {
    /// `value`, a part of this value, with `shape`, its part of this shape.
    fn part(&self, value: &'a Val, shape: &'a Shape) -> Self {
        Self {
            value,
            shape,
            reply: self.reply,
        }
    }
}

/// The values a member that carries several holds, written as an object keyed by
/// position, each with its shape.
struct Places<'a> {
    of: &'a Encoded<'a>,
    values: &'a [Val],
    shapes: &'a [Shape],
}

impl Serialize for Places<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut object = serializer.serialize_map(Some(self.shapes.len()))?;
        for (place, (value, shape)) in self.values.iter().zip(self.shapes).enumerate() {
            object.serialize_entry(&ShapeMember::key(place), &self.of.part(value, shape))?;
        }
        object.end()
    }
}

impl Serialize for Encoded<'_> {
    /// The recursion follows the value: one level per list, map or struct it holds.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match (self.shape.plain(), self.value) {
            (Shape::Optional(_), Val::Nil) => serializer.serialize_unit(),
            (Shape::Optional(inner), value) => self.part(value, inner).serialize(serializer),
            (Shape::String | Shape::Enum { .. } | Shape::Tagged(_), Val::Str(text)) => {
                serializer.serialize_str(text)
            }
            (Shape::Int, Val::Int(n)) => serializer.serialize_i64(*n),
            (Shape::Float, Val::Float(x)) => serializer.serialize_f64(x.get()),
            (Shape::Bool, Val::Bool(b)) => serializer.serialize_bool(*b),
            (Shape::List(item), Val::List(items)) => {
                serializer.collect_seq(items.iter().map(|value| self.part(value, item)))
            }
            (Shape::Map(_, item), Val::Map(entries)) => serializer.collect_map(
                entries
                    .iter()
                    .map(|(key, value)| (key, self.part(value, item))),
            ),
            (Shape::Tagged(i), Val::Member(member)) => {
                let declared = &self.reply.enums[*i];
                let shapes = declared
                    .carrying(&member.name)
                    .map(|declared| declared.values.as_slice())
                    .filter(|shapes| shapes.len() == member.values.len())
                    .ok_or_else(|| {
                        S::Error::custom(format!(
                            "{} does not fit {}",
                            self.value.describe(),
                            needs(self.shape, self.reply)
                        ))
                    })?;
                let mut object = serializer.serialize_map(Some(1))?;
                match (shapes, member.values.as_slice()) {
                    ([shape], [value]) => {
                        object.serialize_entry(&member.name, &self.part(value, shape))?;
                    }
                    (shapes, values) => {
                        let places = Places {
                            of: self,
                            values,
                            shapes,
                        };
                        object.serialize_entry(&member.name, &places)?;
                    }
                }
                object.end()
            }
            (Shape::Struct(i), Val::Map(fields)) => {
                let declared = &self.reply.structs[*i];
                let mut object = serializer.serialize_map(Some(declared.fields.len()))?;
                for ShapeField { name, shape, .. } in &declared.fields {
                    match fields.get(name) {
                        Some(value) => object.serialize_entry(name, &self.part(value, shape))?,
                        // A field left out of the value is nil, if its type allows it.
                        None if matches!(shape.plain(), Shape::Optional(_)) => {
                            object.serialize_entry(name, &())?;
                        }
                        None => {
                            return Err(S::Error::custom(format!(
                                "{}.{name} is missing, not {}",
                                declared.name,
                                needs(shape, self.reply)
                            )))
                        }
                    }
                }
                object.end()
            }
            (shape, value) => Err(S::Error::custom(format!(
                "{} does not fit {}",
                value.describe(),
                needs(shape, self.reply)
            ))),
        }
    }
}

/// What a value of `shape`, a part of `reply`'s, must be, as a message names it: `a
/// string`, `an array`, `one of "low", "high"`, or `"approve", or an object keyed by
/// "change" or "reject"`.
fn needs(shape: &Shape, reply: &ReplyShape) -> String {
    match shape {
        Shape::String => "a string".to_owned(),
        Shape::Int => "an int".to_owned(),
        Shape::Float => "a float".to_owned(),
        Shape::Bool => "a bool".to_owned(),
        Shape::Enum { members, .. } => {
            let words: Vec<String> = members.iter().map(|m| quoted(m)).collect();
            format!("one of {}", words.join(", "))
        }
        Shape::List(_) => "an array".to_owned(),
        Shape::Map(..) | Shape::Struct(_) => "an object".to_owned(),
        Shape::Optional(inner) | Shape::Described { shape: inner, .. } => needs(inner, reply),
        Shape::Tagged(i) => {
            let declared = &reply.enums[*i];
            let plain: Vec<String> = declared
                .members
                .iter()
                .filter(|member| member.values.is_empty())
                .map(|member| quoted(&member.name))
                .collect();
            let keys: Vec<String> = carrying(declared).map(quoted).collect();
            let keyed = format!("an object keyed by {}", joined(&keys, "or"));
            match plain.as_slice() {
                [] => keyed,
                [one] => format!("{one}, or {keyed}"),
                words => format!("one of {}, or {keyed}", words.join(", ")),
            }
        }
    }
}

/// The names of the members of `declared` that carry values, in declaration order.
fn carrying(declared: &ReplyEnum) -> impl Iterator<Item = &str> {
    declared
        .members
        .iter()
        .filter(|member| !member.values.is_empty())
        .map(|member| member.name.as_str())
}

/// `words` as a list in prose, its last two joined by `last`: `"a", "b" or "c"`.
fn joined(words: &[String], last: &str) -> String {
    match words {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., end] => format!("{} {last} {end}", rest.join(", ")),
    }
}

/// `text` in double quotes, as JSON writes a string.
pub(super) fn quoted(text: &str) -> String {
    Value::String(text.to_owned()).to_string()
}

/// `text` parsed as one JSON document, or the message of why it is not one within the
/// limits: its size, then its nesting, then `serde_json`'s reading of it, which names the
/// line and column.
fn document(text: &str) -> Result<Value, String> {
    if text.len() > MAX_TEXT {
        return Err(format!(
            "the text is {} bytes, over the 16 MiB limit",
            text.len()
        ));
    }
    let Some(opener) = too_deep(text) else {
        return parse(text).map_err(|e| format!("invalid JSON: {e}"));
    };
    // The text up to the opener too many is within the limit. Where serde_json finds a
    // fault in it other than its end, that fault comes first.
    match parse(&text[..opener]) {
        Err(e) if e.classify() != Category::Eof => Err(format!("invalid JSON: {e}")),
        _ => {
            let line_start = text[..opener].rfind('\n').map_or(0, |at| at + 1);
            let line = text[..opener].matches('\n').count() + 1;
            let column = opener - line_start + 1;
            Err(format!(
                "invalid JSON: nested deeper than {MAX_DEPTH} levels at line {line} column \
                 {column}"
            ))
        }
    }
}

/// `text` as one JSON value and nothing after it but whitespace. The caller has bounded
/// its nesting, so `serde_json`'s own limit is lifted.
fn parse(text: &str) -> Result<Value, serde_json::Error> {
    let mut de = serde_json::Deserializer::from_str(text);
    de.disable_recursion_limit();
    let value = Value::deserialize(&mut de)?;
    de.end()?;
    Ok(value)
}

/// The byte offset of the first `[` or `{` that opens a level past [`MAX_DEPTH`],
/// outside strings: one pass, no recursion. Up to the first byte `serde_json` refuses it
/// reads the text as `serde_json` does, so `serde_json` never nests deeper than it counted.
fn too_deep(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (at, byte) in text.bytes().enumerate() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'[' | b'{' if depth == MAX_DEPTH => return Some(at),
            b'[' | b'{' => depth += 1,
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use afkd_lang::ReplyStruct;

    use super::*;

    fn f(x: f64) -> Val {
        Val::Float(Float::new(x).unwrap())
    }

    #[test]
    fn decode_quotes_a_key_a_path_cannot_write_bare() {
        let maps = decoding(Shape::Map(
            Box::new(Shape::String),
            Box::new(Shape::Map(Box::new(Shape::String), Box::new(Shape::Int))),
        ));
        assert_eq!(
            decode(r#"{"a.b":{"":"x"}}"#, &maps),
            Err(misfit(
                r#"["a.b"][""]"#,
                r#"["a.b"][""] is a string, not an int"#
            ))
        );
        let report = decoding(Shape::Struct(0));
        let with = |key: &str| format!(r#"{{"level":"low","files":[],"counts":{{}},{key}:1}}"#);
        // `decode` skips a key the struct has no field for, however it is written.
        let fields = map(&[
            ("level", s("low")),
            ("files", Val::List(vec![])),
            ("tree", Val::Nil),
            ("counts", map(&[])),
        ]);
        for key in [r#""say \"hi\"\\""#, r#""""#] {
            assert_eq!(decode(&with(key), &report), Ok(fields.clone()), "{key}");
        }
        // A reply refuses it, and its path quotes the key.
        let in_reply = |key: &str| format!(r#"{{"value":{}}}"#, with(key));
        let misfit = |why: &str| format!("the reply does not fit Report: {why}");
        assert_eq!(
            reply(&in_reply(r#""say \"hi\"\\""#), &self::report()),
            Err(misfit(r#"value["say \"hi\"\\"] is not a field of Report"#))
        );
        assert_eq!(
            reply(&in_reply(r#""""#), &self::report()),
            Err(misfit(r#"value[""] is not a field of Report"#))
        );
    }

    #[test]
    fn decode_takes_only_an_integer_that_fits_as_an_int() {
        let int = decoding(Shape::Int);
        for (text, shown) in [
            ("1.5", "1.5"),
            ("1e300", "1e+300"),
            ("1.0", "1.0"),
            ("1e2", "100.0"),
            ("9223372036854775808", "9223372036854775808"),
            ("-9223372036854775809", "-9.223372036854776e+18"),
            ("0.0", "0.0"),
        ] {
            assert_eq!(
                decode(text, &int),
                Err(misfit("", &format!("the document is {shown}, not an int"))),
                "{text}"
            );
        }
        // serde_json reads `-0` as `-0.0`, which no int is, so both read as 0.
        assert_eq!(decode("-0", &int), Ok(Val::Int(0)));
        assert_eq!(decode("-0.0", &int), Ok(Val::Int(0)));
        assert_eq!(decode("9223372036854775807", &int), Ok(Val::Int(i64::MAX)));
        assert_eq!(
            decode("9223372036854775808", &decoding(Shape::Float)),
            Ok(f(9.223_372_036_854_776e18))
        );
        assert_eq!(
            decode("[1, 2.5]", &decoding(Shape::List(Box::new(Shape::Int)))),
            Err(misfit("[1]", "[1] is 2.5, not an int"))
        );
    }

    #[test]
    fn invalid_json_gives_line_and_column() {
        let err = |text: &str| document(text).unwrap_err();
        assert_eq!(
            err("{\n  \"a\": 1,\n  \n}"),
            "invalid JSON: trailing comma at line 4 column 1"
        );
        assert_eq!(
            err("{\n  \"a\": 1,\n  \"b\": }"),
            "invalid JSON: expected value at line 3 column 8"
        );
        assert_eq!(
            err("[1, 2,]"),
            "invalid JSON: trailing comma at line 1 column 7"
        );
        assert_eq!(
            err("1 x"),
            "invalid JSON: trailing characters at line 1 column 3"
        );
        assert_eq!(
            err(""),
            "invalid JSON: EOF while parsing a value at line 1 column 0"
        );
        assert_eq!(
            err("  \n "),
            "invalid JSON: EOF while parsing a value at line 2 column 1"
        );
        assert_eq!(
            err("\u{feff}{}"),
            "invalid JSON: expected value at line 1 column 1"
        );
        assert_eq!(
            err("\"日本"),
            "invalid JSON: EOF while parsing a string at line 1 column 7"
        );
        assert_eq!(
            err(r#""\ud800""#),
            "invalid JSON: unexpected end of hex escape at line 1 column 8"
        );
        assert_eq!(
            err("1e400"),
            "invalid JSON: number out of range at line 1 column 5"
        );
        assert_eq!(
            err("{'a': 1}"),
            "invalid JSON: key must be a string at line 1 column 2"
        );
        // A duplicated key keeps its last value.
        assert_eq!(
            decode(
                r#"{"a":1,"a":2}"#,
                &decoding(Shape::Map(Box::new(Shape::String), Box::new(Shape::Int)))
            ),
            Ok(map(&[("a", Val::Int(2))]))
        );
    }

    /// Hostile texts in the adversarial corpus's style: each parses or ends in its error,
    /// never a panic or a blown stack.
    #[test]
    fn hostile_texts_end_in_an_error_never_a_panic() {
        let arrays = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        let objects = |depth: usize| format!("{}1{}", r#"{"a":"#.repeat(depth), "}".repeat(depth));
        let too_deep = |line: usize, column: usize| {
            Err(format!(
                "invalid JSON: nested deeper than 128 levels at line {line} column {column}"
            ))
        };
        let corpus: [(&str, String, Result<(), String>); 11] = [
            (
                "16 MiB and a byte",
                format!("{}1", " ".repeat(MAX_TEXT)),
                Err("the text is 16777217 bytes, over the 16 MiB limit".into()),
            ),
            (
                "exactly 16 MiB",
                format!("{}1", " ".repeat(MAX_TEXT - 1)),
                Ok(()),
            ),
            ("arrays 128 deep", arrays(128), Ok(())),
            ("objects 128 deep", objects(128), Ok(())),
            ("arrays 129 deep", arrays(129), too_deep(1, 129)),
            ("arrays 200 deep", arrays(200), too_deep(1, 129)),
            (
                "arrays 200 deep on line 2",
                format!(" \n {}", arrays(200)),
                too_deep(2, 130),
            ),
            ("objects 200 deep", objects(200), too_deep(1, 641)),
            (
                "a million unclosed",
                "[".repeat(1_000_000),
                too_deep(1, 129),
            ),
            (
                "an earlier fault comes first",
                format!("[1 2{}", arrays(200)),
                Err("invalid JSON: expected `,` or `]` at line 1 column 4".into()),
            ),
            (
                "brackets in a string are not nesting",
                format!("[\"{}\\\"{}\"]", "[".repeat(200), "{".repeat(200)),
                Ok(()),
            ),
        ];
        for (name, text, expected) in corpus {
            assert_eq!(document(&text).map(|_| ()), expected, "{name}");
        }
    }

    /// `Level :: enum { low, high }`.
    fn levels() -> Shape {
        Shape::Enum {
            members: vec!["low".into(), "high".into()],
            description: None,
        }
    }

    /// `Report :: struct { level: Level, files: list[Bad_File], tree: Tree?, counts:
    /// map[str, int] }`, with `Bad_File :: struct { path: str, score: float, ok: bool, lines:
    /// map[str, int] }` and the recursive `Tree :: struct { name: str, kids: list[Tree] }`.
    fn report() -> ReplyShape {
        let field = |name: &str, shape| ShapeField {
            name: name.to_owned(),
            shape,
            description: None,
        };
        let strukt = |name: &str, fields| ReplyStruct {
            name: name.into(),
            def: name.into(),
            fields,
            description: None,
        };
        let map_of_ints = || Shape::Map(Box::new(Shape::String), Box::new(Shape::Int));
        ReplyShape {
            shown: "Report".into(),
            root: Shape::Struct(0),
            structs: vec![
                strukt(
                    "Report",
                    vec![
                        field("level", levels()),
                        field("files", Shape::List(Box::new(Shape::Struct(1)))),
                        field("tree", Shape::Optional(Box::new(Shape::Struct(2)))),
                        field("counts", map_of_ints()),
                    ],
                ),
                strukt(
                    "Bad_File",
                    vec![
                        field("path", Shape::String),
                        field("score", Shape::Float),
                        field("ok", Shape::Bool),
                        field("lines", map_of_ints()),
                    ],
                ),
                strukt(
                    "Tree",
                    vec![
                        field("name", Shape::String),
                        field("kids", Shape::List(Box::new(Shape::Struct(2)))),
                    ],
                ),
            ],
            enums: Vec::new(),
        }
    }

    fn map(entries: &[(&str, Val)]) -> Val {
        Val::Map(
            entries
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.clone()))
                .collect(),
        )
    }

    fn s(text: &str) -> Val {
        Val::Str(text.to_owned())
    }

    #[test]
    fn a_reply_that_fits_decodes_whole() {
        let text = r#"{"value": {
          "level": "high",
          "files": [
            {"path": "src/ünï.rs", "score": 1, "ok": false, "lines": {"日本": 7, "": -1}},
            {"path": "docs/a \"b\".md\nnext", "score": 0.25, "ok": true, "lines": {}}
          ],
          "tree": {"name": "root", "kids": [{"name": "日本", "kids": []}]},
          "counts": {"ünï": 9223372036854775807}
        }}"#;
        let tree = map(&[
            ("name", s("root")),
            (
                "kids",
                Val::List(vec![map(&[
                    ("name", s("日本")),
                    ("kids", Val::List(vec![])),
                ])]),
            ),
        ]);
        let want = map(&[
            ("level", s("high")),
            (
                "files",
                Val::List(vec![
                    map(&[
                        ("path", s("src/ünï.rs")),
                        ("score", f(1.0)),
                        ("ok", Val::Bool(false)),
                        ("lines", map(&[("日本", Val::Int(7)), ("", Val::Int(-1))])),
                    ]),
                    map(&[
                        ("path", s("docs/a \"b\".md\nnext")),
                        ("score", f(0.25)),
                        ("ok", Val::Bool(true)),
                        ("lines", map(&[])),
                    ]),
                ]),
            ),
            ("tree", tree),
            ("counts", map(&[("ünï", Val::Int(i64::MAX))])),
        ]);
        assert_eq!(reply(text, &report()), Ok(want));
        // An optional left out, or `null`, is nil, and the struct still holds the field.
        for tree in ["", r#","tree":null"#] {
            let text = format!(r#"{{"value":{{"level":"low","files":[],"counts":{{}}{tree}}}}}"#);
            let want = map(&[
                ("level", s("low")),
                ("files", Val::List(vec![])),
                ("tree", Val::Nil),
                ("counts", map(&[])),
            ]);
            assert_eq!(reply(&text, &report()), Ok(want), "{text}");
        }
        // An optional reply that is `null` is a nil value.
        let maybe = ReplyShape {
            shown: "str?".into(),
            root: Shape::Optional(Box::new(Shape::String)),
            structs: Vec::new(),
            enums: Vec::new(),
        };
        assert_eq!(reply(r#"{"value":null}"#, &maybe), Ok(Val::Nil));
        assert_eq!(reply("{}", &maybe), Ok(Val::Nil));
        assert_eq!(reply(r#"{"value":"日本"}"#, &maybe), Ok(s("日本")));
    }

    #[test]
    fn a_reply_that_does_not_fit_says_where_and_keeps_nothing() {
        let file = r#"{"path":"a","score":1,"ok":true,"lines":{}}"#;
        let with = |files: &str, rest: &str| {
            format!(r#"{{"value":{{"level":"low","files":[{files}],"counts":{{}}{rest}}}}}"#)
        };
        let misfit = |why: &str| format!("the reply does not fit Report: {why}");
        let rows: Vec<(String, String)> = vec![
            (
                "Found two files: src/ünï.rs".into(),
                "the reply is invalid JSON: expected value at line 1 column 1".into(),
            ),
            (
                r#"{"value": {"level": "low",}"#.into(),
                "the reply is invalid JSON: trailing comma at line 1 column 27".into(),
            ),
            (
                "[1, 2]".into(),
                misfit("the document is an array, not an object"),
            ),
            ("{}".into(), misfit("value is missing, not an object")),
            (
                r#"{"value":"Report"}"#.into(),
                misfit("value is a string, not an object"),
            ),
            (
                with(
                    &format!(r#"{file},{{"path":"b","score":1,"ok":true,"lines":{{"日本":"x"}}}}"#),
                    "",
                ),
                misfit(r#"value.files[1].lines["日本"] is a string, not an int"#),
            ),
            (
                with(r#"{"score":1,"ok":true,"lines":{}}"#, ""),
                misfit("value.files[0].path is missing, not a string"),
            ),
            (
                with(r#"{"path":null,"score":1,"ok":true,"lines":{}}"#, ""),
                misfit("value.files[0].path is null, not a string"),
            ),
            (
                with(
                    r#"{"path":"a","score":1,"ok":true,"lines":{},"size":3}"#,
                    "",
                ),
                misfit("value.files[0].size is not a field of Bad_File"),
            ),
            (
                with(r#"{"path":"a","score":"high","ok":true,"lines":{}}"#, ""),
                misfit("value.files[0].score is a string, not a float"),
            ),
            (
                with(r#"{"path":"a","score":1,"ok":"yes","lines":{}}"#, ""),
                misfit("value.files[0].ok is a string, not a bool"),
            ),
            (
                r#"{"value":{"level":"huge","files":[],"counts":{}}}"#.into(),
                misfit(r#"value.level is "huge", not one of "low", "high""#),
            ),
            (
                r#"{"value":{"level":3,"files":[],"counts":{}}}"#.into(),
                misfit(r#"value.level is a number, not one of "low", "high""#),
            ),
            (
                with("", r#","counts":{"a.b":1.5}"#),
                misfit(r#"value.counts["a.b"] is 1.5, not an int"#),
            ),
            (
                with("", r#","counts":{"n":9223372036854775808}"#),
                misfit(r#"value.counts["n"] is 9223372036854775808, not an int"#),
            ),
            (
                with(
                    "",
                    r#","tree":{"name":"r","kids":[{"name":"k","kids":[{"name":7,"kids":[]}]}]}"#,
                ),
                misfit("value.tree.kids[0].kids[0].name is a number, not a string"),
            ),
            (
                with(file, r#","files":{}"#),
                misfit("value.files is an object, not an array"),
            ),
        ];
        for (text, message) in rows {
            assert_eq!(reply(&text, &report()), Err(message), "{text}");
        }
    }

    /// `shape`'s structs with `root` as the value: what `json.decode[T](text)` reads.
    fn decoding(root: Shape) -> ReplyShape {
        ReplyShape {
            shown: String::new(),
            root,
            ..report()
        }
    }

    fn misfit(path: &str, message: &str) -> Misfit {
        Misfit {
            path: path.to_owned(),
            message: message.to_owned(),
        }
    }

    #[test]
    fn decode_reads_a_whole_text_into_its_shape() {
        let file = |path: &str, ok: bool| {
            map(&[
                ("path", s(path)),
                ("score", f(0.25)),
                ("ok", Val::Bool(ok)),
                ("lines", map(&[("日本", Val::Int(7))])),
            ])
        };
        let files = r#"[
          {"path": "src/ünï.rs", "score": 0.25, "ok": false, "lines": {"日本": 7}},
          {"path": "docs/a \"b\".md\nnext", "score": 0.25, "ok": true, "lines": {"日本": 7}}
        ]"#;
        // A struct, a list of structs, a map with unicode keys and an enum.
        let list = decoding(Shape::List(Box::new(Shape::Struct(1))));
        assert_eq!(
            decode(files, &list),
            Ok(Val::List(vec![
                file("src/ünï.rs", false),
                file("docs/a \"b\".md\nnext", true)
            ]))
        );
        let one = decoding(Shape::Struct(1));
        assert_eq!(
            decode(
                r#"{"path":"src/ünï.rs","score":0.25,"ok":false,"lines":{"日本":7}}"#,
                &one
            ),
            Ok(file("src/ünï.rs", false))
        );
        let ints = decoding(Shape::Map(Box::new(Shape::String), Box::new(Shape::Int)));
        assert_eq!(
            decode(r#"{"ünï": -9223372036854775808, "": 0, "a.b": 1}"#, &ints),
            Ok(map(&[
                ("ünï", Val::Int(i64::MIN)),
                ("", Val::Int(0)),
                ("a.b", Val::Int(1))
            ]))
        );
        let level = decoding(levels());
        assert_eq!(decode(" \"high\"\n", &level), Ok(s("high")));
        // An optional at the root: `null` is nil, and so is a list's `null` item.
        let maybe = decoding(Shape::Optional(Box::new(Shape::Struct(1))));
        assert_eq!(decode("null", &maybe), Ok(Val::Nil));
        let items = decoding(Shape::List(Box::new(Shape::Optional(Box::new(
            Shape::String,
        )))));
        assert_eq!(
            decode(r#"["日本", null]"#, &items),
            Ok(Val::List(vec![s("日本"), Val::Nil]))
        );
        // An optional field missing or `null` is nil, and a recursive struct reads to its
        // leaves.
        for tree in ["", r#","tree":null"#] {
            let text = format!(r#"{{"level":"low","files":[],"counts":{{}}{tree}}}"#);
            let want = map(&[
                ("level", s("low")),
                ("files", Val::List(vec![])),
                ("tree", Val::Nil),
                ("counts", map(&[])),
            ]);
            assert_eq!(
                decode(&text, &decoding(Shape::Struct(0))),
                Ok(want),
                "{text}"
            );
        }
        let tree = decoding(Shape::Struct(2));
        assert_eq!(
            decode(
                r#"{"name":"root","kids":[{"name":"日本","kids":[]}]}"#,
                &tree
            ),
            Ok(map(&[
                ("name", s("root")),
                (
                    "kids",
                    Val::List(vec![map(&[
                        ("name", s("日本")),
                        ("kids", Val::List(vec![]))
                    ])])
                ),
            ]))
        );
    }

    #[test]
    fn decode_skips_the_keys_a_struct_has_no_field_for() {
        // `Release :: struct { tag_name: str }`.
        let release = ReplyShape {
            shown: "Release".into(),
            root: Shape::Struct(0),
            structs: vec![ReplyStruct {
                name: "Release".into(),
                def: "Release".into(),
                fields: vec![ShapeField {
                    name: "tag_name".into(),
                    shape: Shape::String,
                    description: None,
                }],
                description: None,
            }],
            enums: Vec::new(),
        };
        let tag = map(&[("tag_name", s("v1.2.0"))]);
        for extra in [
            r#""name":"Release 1.2""#,
            r#""id":7"#,
            r#""author":{"login":"a","tag_name":1}"#,
            r#""assets":[{"size":3},[]]"#,
            r#""body":null"#,
            r#""日本":true"#,
        ] {
            let text = format!(r#"{{{extra},"tag_name":"v1.2.0"}}"#);
            assert_eq!(decode(&text, &release), Ok(tag.clone()), "{text}");
        }
        assert_eq!(
            decode(r#"{"id":7,"draft":false}"#, &release),
            Err(misfit("tag_name", "tag_name is missing, not a string"))
        );
        for (text, why) in [
            (
                r#"{"tag_name":3,"id":7}"#,
                "tag_name is a number, not a string",
            ),
            (
                r#"{"tag_name":null,"id":7}"#,
                "tag_name is null, not a string",
            ),
        ] {
            assert_eq!(
                decode(text, &release),
                Err(misfit("tag_name", why)),
                "{text}"
            );
        }

        // An extra key in a nested struct, in a struct inside a list and in one inside a map.
        let report = decoding(Shape::Struct(0));
        let tree = map(&[
            ("name", s("r")),
            (
                "kids",
                Val::List(vec![map(&[("name", s("k")), ("kids", Val::List(vec![]))])]),
            ),
        ]);
        assert_eq!(
            decode(
                r#"{"level":"low","files":[],"counts":{},"x":1,"tree":{"name":"r","y":[1],
                "kids":[{"name":"k","kids":[],"z":{"w":null}}]}}"#,
                &report
            ),
            Ok(map(&[
                ("level", s("low")),
                ("files", Val::List(vec![])),
                ("tree", tree),
                ("counts", map(&[])),
            ]))
        );
        let file = map(&[
            ("path", s("a")),
            ("score", f(1.0)),
            ("ok", Val::Bool(true)),
            ("lines", map(&[("n", Val::Int(2))])),
        ]);
        let text = r#"{"path":"a","score":1,"ok":true,"lines":{"n":2},"size":3}"#;
        let list = decoding(Shape::List(Box::new(Shape::Struct(1))));
        assert_eq!(
            decode(&format!("[{text}]"), &list),
            Ok(Val::List(vec![file.clone()]))
        );
        let by_name = decoding(Shape::Map(
            Box::new(Shape::String),
            Box::new(Shape::Struct(1)),
        ));
        assert_eq!(
            decode(&format!(r#"{{"a":{text}}}"#), &by_name),
            Ok(map(&[("a", file)]))
        );
        // A skipped key's value is not read, but a field's still is.
        assert_eq!(
            decode(
                r#"[{"path":"a","score":1,"ok":true,"lines":{"n":2.5},"size":3}]"#,
                &list
            ),
            Err(misfit(
                r#"[0].lines["n"]"#,
                r#"[0].lines["n"] is 2.5, not an int"#
            ))
        );

        // A map takes every key, and a member that carries values only its own places.
        let ints = decoding(Shape::Map(Box::new(Shape::String), Box::new(Shape::Int)));
        assert_eq!(
            decode(r#"{"a":1,"b":2}"#, &ints),
            Ok(map(&[("a", Val::Int(1)), ("b", Val::Int(2))]))
        );
        let build = ReplyShape {
            root: Shape::Tagged(0),
            ..builds()
        };
        assert_eq!(
            decode(r#"{"failed":{"0":"red","1":101,"2":true}}"#, &build),
            Err(misfit(
                "failed.2",
                "failed.2 is not a value of Build.failed"
            ))
        );
        assert_eq!(
            decode(r#"{"running":2,"queued":1}"#, &build),
            Err(misfit(
                "",
                "the document holds 2 keys, not one member of Build"
            ))
        );
    }

    #[test]
    fn arguments_refuse_a_key_a_nested_struct_has_no_field_for() {
        let input = report();
        let given: Value = serde_json::from_str(
            r#"{"level":"low","counts":{},"files":[{"path":"a","score":1,"ok":true,"lines":{},"size":3}]}"#,
        )
        .unwrap();
        assert_eq!(
            arguments(&given, &input, &[true; 4]),
            Err("files[0].size is not a field of Bad_File".to_owned())
        );
    }

    #[test]
    fn decode_says_where_a_text_falls_short() {
        let file = r#"{"path":"a","score":1,"ok":true,"lines":{}}"#;
        let list = decoding(Shape::List(Box::new(Shape::Struct(1))));
        let rows: Vec<(String, Misfit)> = vec![
            (
                format!(r#"[{file},{{"score":1,"ok":true,"lines":{{}}}}]"#),
                misfit("[1].path", "[1].path is missing, not a string"),
            ),
            (
                r#"[{"path":null,"score":1,"ok":true,"lines":{}}]"#.into(),
                misfit("[0].path", "[0].path is null, not a string"),
            ),
            (
                format!(
                    r#"[{file},{file},{{"path":"c","score":1,"ok":true,"lines":{{"日本":1.5}}}}]"#
                ),
                misfit(
                    r#"[2].lines["日本"]"#,
                    r#"[2].lines["日本"] is 1.5, not an int"#,
                ),
            ),
            (
                "null".into(),
                misfit("", "the document is null, not an array"),
            ),
            (
                r#"{"files":[]}"#.into(),
                misfit("", "the document is an object, not an array"),
            ),
            (
                "[1, 2".into(),
                misfit(
                    "",
                    "invalid JSON: EOF while parsing a list at line 1 column 5",
                ),
            ),
            (
                "{\"a\":".into(),
                misfit(
                    "",
                    "invalid JSON: EOF while parsing a value at line 1 column 5",
                ),
            ),
            (
                "Found two files: src/ünï.rs".into(),
                misfit("", "invalid JSON: expected value at line 1 column 1"),
            ),
        ];
        for (text, want) in rows {
            assert_eq!(decode(&text, &list), Err(want), "{text}");
        }
        // A key the struct has no field for is not a misfit: `decode` skips it.
        assert_eq!(
            decode(
                r#"[{"path":"a","score":1,"ok":true,"lines":{},"size":3}]"#,
                &list
            ),
            Ok(Val::List(vec![map(&[
                ("path", s("a")),
                ("score", f(1.0)),
                ("ok", Val::Bool(true)),
                ("lines", map(&[])),
            ])]))
        );
        let report = decoding(Shape::Struct(0));
        assert_eq!(
            decode(r#"{"level":"huge","files":[],"counts":{}}"#, &report),
            Err(misfit(
                "level",
                r#"level is "huge", not one of "low", "high""#
            ))
        );
        assert_eq!(
            decode(
                r#"{"level":"low","files":[],"counts":{},"tree":{"name":"r","kids":[{"name":7,"kids":[]}]}}"#,
                &report
            ),
            Err(misfit(
                "tree.kids[0].name",
                "tree.kids[0].name is a number, not a string"
            ))
        );
        // A map's key is quoted in the path, `.` and all.
        let ints = decoding(Shape::Map(Box::new(Shape::String), Box::new(Shape::Int)));
        assert_eq!(
            decode(r#"{"a.b":"x"}"#, &ints),
            Err(misfit(r#"["a.b"]"#, r#"["a.b"] is a string, not an int"#))
        );
        // A map keyed by an enum takes its members' names as keys and no other key, which
        // is refused as that enum's value would be, before its value is read.
        let targets = Shape::Enum {
            members: vec!["staging".into(), "production".into()],
            description: None,
        };
        let by_target = decoding(Shape::Map(Box::new(targets), Box::new(Shape::Int)));
        assert_eq!(
            decode(r#"{"staging": 2, "production": 0}"#, &by_target),
            Ok(map(&[
                ("production", Val::Int(0)),
                ("staging", Val::Int(2))
            ]))
        );
        assert_eq!(decode("{}", &by_target), Ok(map(&[])));
        assert_eq!(
            decode(r#"{"staging": 2, "出荷": "x"}"#, &by_target),
            Err(misfit(
                r#"["出荷"]"#,
                r#"["出荷"] is "出荷", not one of "staging", "production""#
            ))
        );
    }

    #[test]
    fn decode_keeps_the_limits() {
        let deep = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        let nested = |depth: usize| {
            let mut shape = Shape::List(Box::new(Shape::Int));
            for _ in 1..depth {
                shape = Shape::List(Box::new(shape));
            }
            decoding(shape)
        };
        assert_eq!(
            decode(&deep(128), &nested(128)),
            Ok((1..128).fold(Val::List(vec![]), |inner, _| Val::List(vec![inner])))
        );
        assert_eq!(
            decode(&deep(129), &nested(129)),
            Err(misfit(
                "",
                "invalid JSON: nested deeper than 128 levels at line 1 column 129"
            ))
        );
        assert_eq!(
            decode(&format!("{}1", " ".repeat(MAX_TEXT)), &nested(1)),
            Err(misfit(
                "",
                "the text is 16777217 bytes, over the 16 MiB limit"
            ))
        );
        assert!(decode(&"[".repeat(1_000_000), &nested(1)).is_err());
    }

    /// `shape`, written as a type alias described by `text` (reference §2.14).
    fn described(shape: Shape, text: &str) -> Shape {
        Shape::Described {
            shape: Box::new(shape),
            description: text.to_owned(),
        }
    }

    #[test]
    fn a_position_written_as_a_described_alias_reads_and_writes_as_its_type() {
        // `/// Names, as written.` over `Names :: list[Name?]`, `/// A name — 日本.` over
        // `Name :: str`, and a struct whose optional field is written as an alias.
        let names = decoding(described(
            Shape::List(Box::new(Shape::Optional(Box::new(described(
                Shape::String,
                "A name — 日本.",
            ))))),
            "Names, as written.",
        ));
        let read = Val::List(vec![s("山田 太郎"), Val::Nil]);
        assert_eq!(
            decode(r#"["山田 太郎", null]"#, &names),
            Ok(read.clone()),
            "a list of optional names"
        );
        assert_eq!(compact(&read, names.root.clone()), r#"["山田 太郎",null]"#);
        assert_eq!(
            decode(r#"["山田 太郎", 7]"#, &names),
            Err(misfit("[1]", "[1] is a number, not a string")),
            "a misfit names the type the alias stands for"
        );
        let level = decoding(described(levels(), "How sure it is."));
        assert_eq!(
            decode(r#""huge""#, &level),
            Err(misfit(
                "",
                r#"the document is "huge", not one of "low", "high""#
            )),
            "an enum's words under an alias"
        );
        // An optional field written as an alias may be missing, and is nil then.
        let mut maybe = decoding(Shape::Struct(2));
        maybe.structs[2].fields[0].shape = described(
            Shape::Optional(Box::new(Shape::String)),
            "The tree's name, if it has one.",
        );
        let tree = map(&[("name", Val::Nil), ("kids", Val::List(vec![]))]);
        assert_eq!(
            decode(r#"{"kids":[]}"#, &maybe),
            Ok(tree),
            "a missing field"
        );
        let unnamed = map(&[("kids", Val::List(vec![]))]);
        assert_eq!(
            encode(&unnamed, &maybe, false),
            Ok(r#"{"name":null,"kids":[]}"#.to_owned()),
            "a field left out is written null"
        );
    }

    /// `value` written compact in `shape`, which it fits.
    fn compact(value: &Val, shape: Shape) -> String {
        encode(value, &decoding(shape), false).unwrap()
    }

    /// A report whose declaration order, `level, files, tree, counts`, is not byte-wise,
    /// holding unicode, escapes, a nil optional and empty containers.
    fn sample_report() -> Val {
        map(&[
            ("level", s("high")),
            (
                "files",
                Val::List(vec![
                    map(&[
                        ("path", s("src/ünï.rs")),
                        ("score", f(0.25)),
                        ("ok", Val::Bool(false)),
                        ("lines", map(&[("日本", Val::Int(7)), ("", Val::Int(-1))])),
                    ]),
                    map(&[
                        ("path", s("docs/a \"b\".md\nnext")),
                        ("score", f(690.0)),
                        ("ok", Val::Bool(true)),
                        ("lines", map(&[])),
                    ]),
                ]),
            ),
            ("tree", Val::Nil),
            ("counts", map(&[("b", Val::Int(1)), ("B", Val::Int(2))])),
        ])
    }

    #[test]
    fn encode_writes_each_type() {
        // A string is escaped as RFC 8259 asks, and every other character kept as UTF-8.
        let text = "q\" b\\ n\n t\t \u{1} \u{1f} \u{8}\u{c}\r / \u{7f} Kia — 日本 ✓ 🚗";
        assert_eq!(
            compact(&s(text), Shape::String),
            "\"q\\\" b\\\\ n\\n t\\t \\u0001 \\u001f \\b\\f\\r / \u{7f} Kia — 日本 ✓ 🚗\""
        );
        assert_eq!(compact(&s(""), Shape::String), "\"\"");
        // An int is written whole.
        for (n, want) in [
            (i64::MIN, "-9223372036854775808"),
            (i64::MAX, "9223372036854775807"),
            (0, "0"),
        ] {
            assert_eq!(compact(&Val::Int(n), Shape::Int), want, "{n}");
        }
        // A float always has a fraction or an exponent, in its shortest form.
        for (x, want) in [
            (690.0, "690.0"),
            (-0.0, "-0.0"),
            (0.1, "0.1"),
            (1e21, "1e+21"),
            (1e-7, "1e-7"),
            (5e-324, "5e-324"),
            (f64::MAX, "1.7976931348623157e+308"),
        ] {
            assert_eq!(compact(&f(x), Shape::Float), want, "{x}");
        }
        assert_eq!(compact(&Val::Bool(true), Shape::Bool), "true");
        assert_eq!(compact(&Val::Bool(false), Shape::Bool), "false");
        let level = levels();
        assert_eq!(compact(&s("high"), level), "\"high\"");
        let maybe = Shape::Optional(Box::new(Shape::Int));
        assert_eq!(compact(&Val::Nil, maybe.clone()), "null");
        assert_eq!(compact(&Val::Int(3), maybe), "3");
        assert_eq!(
            compact(
                &Val::List(vec![s("a"), s("日本")]),
                Shape::List(Box::new(Shape::String))
            ),
            r#"["a","日本"]"#
        );
        // A map's keys come out byte-wise.
        let keys = map(&[
            ("b", Val::Int(1)),
            ("B", Val::Int(2)),
            ("", Val::Int(3)),
            ("日本", Val::Int(4)),
            ("a.b", Val::Int(5)),
        ]);
        assert_eq!(
            compact(
                &keys,
                Shape::Map(Box::new(Shape::String), Box::new(Shape::Int))
            ),
            r#"{"":3,"B":2,"a.b":5,"b":1,"日本":4}"#
        );
        // A struct's fields come out in declaration order, a nil optional as null.
        assert_eq!(
            compact(&sample_report(), Shape::Struct(0)),
            r#"{"level":"high","files":[{"path":"src/ünï.rs","score":0.25,"ok":false,"lines":{"":-1,"日本":7}},{"path":"docs/a \"b\".md\nnext","score":690.0,"ok":true,"lines":{}}],"tree":null,"counts":{"B":2,"b":1}}"#
        );
        // A field missing from the value is null when its type is optional.
        let bare = map(&[
            ("level", s("low")),
            ("files", Val::List(vec![])),
            ("counts", map(&[])),
        ]);
        assert_eq!(
            compact(&bare, Shape::Struct(0)),
            r#"{"level":"low","files":[],"tree":null,"counts":{}}"#
        );
        assert_eq!(
            compact(&Val::List(vec![]), Shape::List(Box::new(Shape::Int))),
            "[]"
        );
        assert_eq!(
            compact(
                &map(&[]),
                Shape::Map(Box::new(Shape::String), Box::new(Shape::Int))
            ),
            "{}"
        );
        let empty = ReplyShape {
            shown: "Empty".into(),
            root: Shape::Struct(0),
            structs: vec![ReplyStruct {
                name: "Empty".into(),
                def: "Empty".into(),
                fields: vec![],
                description: None,
            }],
            enums: Vec::new(),
        };
        assert_eq!(encode(&map(&[]), &empty, true).unwrap(), "{}");
    }

    #[test]
    fn encode_indents_two_spaces_per_level() {
        let shape = decoding(Shape::Struct(0));
        let pretty = encode(&sample_report(), &shape, true).unwrap();
        assert_eq!(
            pretty,
            r#"{
  "level": "high",
  "files": [
    {
      "path": "src/ünï.rs",
      "score": 0.25,
      "ok": false,
      "lines": {
        "": -1,
        "日本": 7
      }
    },
    {
      "path": "docs/a \"b\".md\nnext",
      "score": 690.0,
      "ok": true,
      "lines": {}
    }
  ],
  "tree": null,
  "counts": {
    "B": 2,
    "b": 1
  }
}"#
        );
        // Without indent the text holds no whitespace outside its strings.
        let flat = encode(&sample_report(), &shape, false).unwrap();
        let mut in_string = false;
        let mut escaped = false;
        for c in flat.chars() {
            match c {
                _ if escaped => escaped = false,
                '\\' if in_string => escaped = true,
                '"' => in_string = !in_string,
                _ => assert!(
                    in_string || !c.is_whitespace(),
                    "whitespace outside a string: {flat}"
                ),
            }
        }
        assert_eq!(flat.chars().filter(|c| *c == '\n').count(), 0, "{flat}");
    }

    #[test]
    fn encode_refuses_a_value_that_does_not_fit() {
        assert_eq!(
            encode(&Val::Duration(1000), &decoding(Shape::String), false),
            Err("a duration does not fit a string".into())
        );
        assert_eq!(
            encode(
                &map(&[("level", s("low"))]),
                &decoding(Shape::Struct(0)),
                true
            ),
            Err("Report.files is missing, not an array".into())
        );
        assert_eq!(
            encode(
                &Val::List(vec![Val::Nil]),
                &decoding(Shape::List(Box::new(Shape::Int))),
                false
            ),
            Err("nil does not fit an int".into())
        );
    }

    #[test]
    fn encode_then_decode_gives_the_value_back() {
        let shape = decoding(Shape::Struct(0));
        let mut report = sample_report();
        for indent in [false, true] {
            let text = encode(&report, &shape, indent).unwrap();
            assert_eq!(decode(&text, &shape), Ok(report.clone()), "{text}");
        }
        // The same with the optional set, to a recursive struct.
        let Val::Map(fields) = &mut report else {
            unreachable!("a report is a map")
        };
        fields.insert(
            "tree".into(),
            map(&[
                ("name", s("root \u{1} ✓")),
                (
                    "kids",
                    Val::List(vec![map(&[
                        ("name", s("日本")),
                        ("kids", Val::List(vec![])),
                    ])]),
                ),
            ]),
        );
        for indent in [false, true] {
            let text = encode(&report, &shape, indent).unwrap();
            assert_eq!(decode(&text, &shape), Ok(report.clone()), "{text}");
        }
    }

    #[test]
    fn floats_survive_the_round_trip() {
        let shape = decoding(Shape::Float);
        let mut edges = vec![
            5e-324,
            2.225_073_858_507_201_4e-308,
            f64::MAX,
            f64::MIN,
            0.300_000_000_000_000_04,
            -0.0,
            1.071_566_039_146_582_6e-75,
        ];
        // A fixed xorshift walk over finite bit patterns, so a failure reproduces.
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        while edges.len() < 100_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let x = f64::from_bits(state);
            if x.is_finite() {
                edges.push(x);
            }
        }
        for x in edges {
            let text = compact(&f(x), Shape::Float);
            let Ok(Val::Float(back)) = decode(&text, &shape) else {
                panic!("{text} does not decode as a float");
            };
            assert_eq!(back.get().to_bits(), x.to_bits(), "{text}");
        }
    }

    /// `Build :: enum { queued, running(int), failed(str, int), done(Ran) }` with
    /// `Ran :: struct { sha: str, took: int }`, `Lane :: enum { fast(int) }` and
    /// `Gate :: enum { open, shut, held(str), failed(str, int) }`.
    fn builds() -> ReplyShape {
        let member = |name: &str, values| ShapeMember {
            name: name.to_owned(),
            values,
            description: None,
        };
        let tagged = |name: &str, members| ReplyEnum {
            name: name.to_owned(),
            def: name.to_owned(),
            members,
            description: None,
        };
        let field = |name: &str, shape| ShapeField {
            name: name.to_owned(),
            shape,
            description: None,
        };
        ReplyShape {
            shown: "Build".into(),
            root: Shape::Tagged(0),
            structs: vec![ReplyStruct {
                name: "Ran".into(),
                def: "Ran".into(),
                fields: vec![field("sha", Shape::String), field("took", Shape::Int)],
                description: None,
            }],
            enums: vec![
                tagged(
                    "Build",
                    vec![
                        member("queued", Vec::new()),
                        member("running", vec![Shape::Int]),
                        member("failed", vec![Shape::String, Shape::Int]),
                        member("done", vec![Shape::Struct(0)]),
                    ],
                ),
                tagged("Lane", vec![member("fast", vec![Shape::Int])]),
                tagged(
                    "Gate",
                    vec![
                        member("open", Vec::new()),
                        member("shut", Vec::new()),
                        member("held", vec![Shape::String]),
                        member("failed", vec![Shape::String, Shape::Int]),
                    ],
                ),
            ],
        }
    }

    fn carried(name: &str, values: Vec<Val>) -> Val {
        Val::Member(Box::new(MemberVal {
            name: name.to_owned(),
            values,
        }))
    }

    #[test]
    fn a_member_that_carries_values_decodes_from_its_one_key() {
        let shape = builds();
        let rows = [
            (r#"{"value":"queued"}"#, s("queued")),
            (
                r#"{"value":{"running":2}}"#,
                carried("running", vec![Val::Int(2)]),
            ),
            (
                r#"{"value":{"failed":{"1":101,"0":"clippy is red — 日本"}}}"#,
                carried("failed", vec![s("clippy is red — 日本"), Val::Int(101)]),
            ),
            (
                r#"{"value":{"done":{"sha":"6ac7e1f","took":95}}}"#,
                carried(
                    "done",
                    vec![map(&[("sha", s("6ac7e1f")), ("took", Val::Int(95))])],
                ),
            ),
        ];
        for (text, want) in rows {
            assert_eq!(reply(text, &shape), Ok(want), "{text}");
        }
    }

    #[test]
    fn a_member_that_does_not_fit_says_where() {
        let misfit = |why: &str| format!("the reply does not fit Build: {why}");
        let needs = r#""queued", or an object keyed by "running", "failed" or "done""#;
        let rows = [
            (
                r#"{"value":"running"}"#,
                misfit(&format!(r#"value is "running", not {needs}"#)),
            ),
            (
                r#"{"value":101}"#,
                misfit(&format!("value is a number, not {needs}")),
            ),
            (
                r#"{"value":["failed"]}"#,
                misfit(&format!("value is an array, not {needs}")),
            ),
            (
                r#"{"value":{"running":2,"failed":{"0":"red","1":1}}}"#,
                misfit("value holds 2 keys, not one member of Build"),
            ),
            (
                r#"{"value":{}}"#,
                misfit("value holds 0 keys, not one member of Build"),
            ),
            (
                r#"{"value":{"queued":null}}"#,
                misfit(
                    r#"value.queued is not a member of Build that carries values; those are "running", "failed" and "done""#,
                ),
            ),
            (
                r#"{"value":{"running":"2"}}"#,
                misfit("value.running is a string, not an int"),
            ),
            (
                r#"{"value":{"failed":{"0":"red"}}}"#,
                misfit("value.failed.1 is missing, not an int"),
            ),
            (
                r#"{"value":{"failed":{"0":"red","1":101,"2":true}}}"#,
                misfit("value.failed.2 is not a value of Build.failed"),
            ),
            (
                r#"{"value":{"failed":["red",101]}}"#,
                misfit("value.failed is an array, not an object"),
            ),
            (
                r#"{"value":{"done":{"sha":"a","took":1.5}}}"#,
                misfit("value.done.took is 1.5, not an int"),
            ),
        ];
        let shape = builds();
        for (text, message) in rows {
            assert_eq!(reply(text, &shape), Err(message), "{text}");
        }
        // The needs read as many plain members as the enum has.
        let lane = ReplyShape {
            shown: "Lane".into(),
            root: Shape::Tagged(1),
            ..builds()
        };
        assert_eq!(
            reply(r#"{"value":"slow"}"#, &lane),
            Err(
                r#"the reply does not fit Lane: value is "slow", not an object keyed by "fast""#
                    .into()
            )
        );
        assert_eq!(
            reply(r#"{"value":{"slow":1}}"#, &lane),
            Err(r#"the reply does not fit Lane: value.slow is not a member of Lane that carries values; that is "fast""#.into())
        );
        let gate = ReplyShape {
            shown: "Gate".into(),
            root: Shape::Tagged(2),
            ..builds()
        };
        assert_eq!(
            reply(r#"{"value":"ajar"}"#, &gate),
            Err(r#"the reply does not fit Gate: value is "ajar", not one of "open", "shut", or an object keyed by "held" or "failed""#.into())
        );
    }

    #[test]
    fn decode_names_a_members_place_in_its_path() {
        let shape = decoding(Shape::Tagged(0));
        let shape = ReplyShape {
            enums: builds().enums,
            structs: builds().structs,
            ..shape
        };
        assert_eq!(
            decode(r#"{"failed":{"0":"red"}}"#, &shape),
            Err(misfit("failed.1", "failed.1 is missing, not an int"))
        );
        assert_eq!(
            decode(r#""merge""#, &shape),
            Err(misfit(
                "",
                r#"the document is "merge", not "queued", or an object keyed by "running", "failed" or "done""#
            ))
        );
        assert_eq!(
            decode(r#"{"failed":{"0":"red","1":101}}"#, &shape),
            Ok(carried("failed", vec![s("red"), Val::Int(101)]))
        );
    }

    #[test]
    fn encode_writes_a_member_as_its_name_or_its_one_key() {
        let shape = builds();
        let rows = [
            (s("queued"), r#""queued""#),
            (carried("running", vec![Val::Int(2)]), r#"{"running":2}"#),
            (
                carried("failed", vec![s("clippy is \"red\"\n日本"), Val::Int(101)]),
                r#"{"failed":{"0":"clippy is \"red\"\n日本","1":101}}"#,
            ),
            (
                carried(
                    "done",
                    vec![map(&[("took", Val::Int(95)), ("sha", s("6ac7e1f"))])],
                ),
                r#"{"done":{"sha":"6ac7e1f","took":95}}"#,
            ),
        ];
        for (value, want) in rows {
            assert_eq!(encode(&value, &shape, false).as_deref(), Ok(want), "{want}");
            // And reads back as the value it was.
            assert_eq!(decode(want, &shape), Ok(value.clone()), "{want}");
        }
        assert_eq!(
            encode(
                &carried("failed", vec![s("red"), Val::Int(101)]),
                &shape,
                true
            )
            .as_deref(),
            Ok("{\n  \"failed\": {\n    \"0\": \"red\",\n    \"1\": 101\n  }\n}")
        );
        let unfit = "an enum member that carries values does not fit \"queued\", or an object \
                     keyed by \"running\", \"failed\" or \"done\"";
        for value in [
            carried("failed", vec![s("red")]),
            carried("queued", vec![Val::Int(1)]),
        ] {
            assert_eq!(encode(&value, &shape, false), Err(unfit.to_owned()));
        }
    }

    #[test]
    fn a_hostile_reply_ends_in_an_error_never_a_panic() {
        let deep = ReplyShape {
            shown: "Tree".into(),
            root: Shape::Struct(0),
            structs: report().structs.split_off(2),
            enums: Vec::new(),
        };
        let tree = |depth: usize| {
            format!(
                r#"{{"value":{}{{"name":"leaf","kids":[]}}{}}}"#,
                r#"{"name":"n","kids":["#.repeat(depth),
                "]}".repeat(depth)
            )
        };
        let fixed = |shape: &ReplyShape| {
            let mut shape = shape.clone();
            shape.structs[0].fields[1].shape = Shape::List(Box::new(Shape::Struct(0)));
            shape
        };
        let deep = fixed(&deep);
        // The wrapper, 62 levels of struct and list, and the leaf with its empty list:
        // 128 opened at once.
        assert!(reply(&tree(62), &deep).is_ok());
        assert_eq!(
            reply(&tree(63), &deep),
            Err(
                "the reply is invalid JSON: nested deeper than 128 levels at line 1 column 1292"
                    .into()
            )
        );
        assert_eq!(
            reply(&format!("{}1", " ".repeat(MAX_TEXT)), &deep),
            Err("the reply is 16777217 bytes, over the 16 MiB limit".into())
        );
        assert!(reply(&"[".repeat(1_000_000), &deep).is_err());
    }
}
