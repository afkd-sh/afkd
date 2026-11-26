//! `std:json`'s reading and writing at load (reference §14.10). [`decode`] reads the whole
//! of a text as a type, as `json.decode[T](text)` does, and builds a load-time [`Value`];
//! [`reply`] reads a typed agent's reply (§7.4) the same way, the value under [`REPLY_KEY`]
//! of the object the reply is; and [`arguments`] reads a tool call's arguments (§7.6) as the
//! parameters of its tool. [`encode_value`] writes a load-time [`Value`] as the text a run's
//! `json.encode` writes, which the engine's encoder makes from the value's type. A load-time
//! value has no type, so that walk follows the value itself and asks a lookup for the declared
//! field order of each struct it meets.
//!
//! - **The text** is RFC 8259 JSON. Read, it is refused past [`MAX_TEXT`] bytes before it is
//!   read, and past `MAX_DEPTH` levels of nesting by an iterative scan before `serde_json`,
//!   which recurses, reads it; a duplicated object key keeps its last value. Written, it is
//!   made by `serde_json`'s compact or two-space pretty writer, so a string's escapes, a
//!   float's shortest form (always with a fraction or an exponent) and an empty `[]` or `{}`
//!   are the engine's.
//! - **A value that does not fit** is an error naming where it stands and both what it is
//!   and what its type needs: `items[0].id is a number, not a string`.
//! - **A key a struct has no field for** is skipped by [`decode`], at every depth, and a
//!   misfit in a typed reply and in a tool call's arguments, whose schema names every key.
//! - **A struct** read by [`decode`] is a named [`Value::Struct`] holding every field when
//!   it is given the struct's identity (§3.6), a missing or `null` optional among them
//!   [`Value::Nil`], and a [`Value::Map`] otherwise. Written, it is an object of its fields in
//!   declaration order, a nil among them `null`; a map is an object in its keys' byte-wise
//!   order; a member that carries values is an object of its one key, holding its one value
//!   or an object of its values keyed `"0"`, `"1"` and on.
//! - **A value that is not JSON data**, a duration, a time, a proc, a std error, an
//!   instance, or a struct the lookup does not know, is not written: [`encode_value`] gives
//!   no text.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};

use serde::ser::{Error as _, SerializeMap as _};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{error::Category, Map, Number, Value as Json};

use crate::consts::{Entries, Value};
use crate::float::Float;
use crate::reply::{ReplyEnum, ReplyShape, Shape, ShapeMember, REPLY_KEY};
use crate::stdcore::MAX_TEXT;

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
fn kind(value: &Json) -> &'static str {
    match value {
        Json::Null => "null",
        Json::Bool(_) => "a bool",
        Json::Number(_) => "a number",
        Json::String(_) => "a string",
        Json::Array(_) => "an array",
        Json::Object(_) => "an object",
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
///
/// # Errors
///
/// The message of where the reply falls short of `shape`, or of why it is not within the
/// limits of one JSON document.
pub fn reply(text: &str, shape: &ReplyShape) -> Result<Value, String> {
    if text.len() > MAX_TEXT {
        return Err(format!(
            "the reply is {} bytes, over the 16 MiB limit",
            text.len()
        ));
    }
    let document = document(text).map_err(|e| format!("the reply is {e}"))?;
    let misfit = |why: String| format!("the reply does not fit {}: {why}", shape.shown);
    let Json::Object(members) = &document else {
        return Err(misfit(is_not(&[], kind(&document), "an object")));
    };
    let mut at = vec![Step::Key(REPLY_KEY.to_owned())];
    Typed {
        shape,
        identities: None,
        unknown: UnknownKey::Refuse,
    }
    .decode(members.get(REPLY_KEY), &shape.root, &mut at)
    .map_err(misfit)
}

/// Where and why a text does not decode into a type (§14.10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Misfit {
    /// Where the value falls short, written as a place is: `[1].reason`, or `""` for the root
    /// and for the text itself.
    pub path: String,
    /// Why: `[1].reason is missing, not a string`.
    pub message: String,
}

impl fmt::Display for Misfit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Misfit {}

/// `json.decode[T](text)` (§14.10): the whole of `text` read as `shape`, as a typed reply's
/// value is, with no object around it: all or nothing, an extra key on a struct skipped at
/// every depth, and a missing or `null` optional `nil`, at the root too. Within [`MAX_TEXT`]
/// and `MAX_DEPTH`.
///
/// `identities` gives the qualified identity (§3.6) of each entry of `shape.structs`, by
/// index. A struct with an identity is a [`Value::Struct`] of that name holding every one of
/// its fields, a missing or `null` optional among them `nil`; one without, for there is no
/// list or it does not reach the index, is a [`Value::Map`].
///
/// # Errors
///
/// A [`Misfit`] naming where the text falls short of `shape` and why, or why it is not one
/// JSON document within the limits.
pub fn decode(
    text: &str,
    shape: &ReplyShape,
    identities: Option<&[String]>,
) -> Result<Value, Misfit> {
    let document = document(text).map_err(|message| Misfit {
        path: String::new(),
        message,
    })?;
    let mut at = Vec::new();
    Typed {
        shape,
        identities,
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
///
/// # Errors
///
/// The message of where the arguments fall short of `input`.
pub fn arguments(
    arguments: &Json,
    input: &ReplyShape,
    required: &[bool],
) -> Result<BTreeMap<String, Value>, String> {
    let Shape::Struct(root) = input.root else {
        return Err(format!("{} takes no arguments", input.shown));
    };
    let declared = &input.structs[root];
    let empty = Map::new();
    let members = match arguments {
        Json::Object(members) => members,
        Json::Null => &empty,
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
        identities: None,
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
    /// The qualified identity of each of `shape.structs`, by index, if the walk names its
    /// structs.
    identities: Option<&'s [String]>,
    /// What a key a struct has no field for is.
    unknown: UnknownKey,
}

impl Typed<'_> {
    /// `value`, found at `at`, as a value of `shape`; `None` for a member that is missing.
    /// The recursion follows the document, which [`document`] bounds. On a misfit `at` is
    /// left at the step where the value falls short.
    fn decode(
        &self,
        value: Option<&Json>,
        shape: &Shape,
        at: &mut Vec<Step>,
    ) -> Result<Value, String> {
        // A position written as a described alias decodes as the type it names.
        let shape = shape.plain();
        let needs_here = |shape| needs(shape, self.shape);
        let value = match (value, shape) {
            (None | Some(Json::Null), Shape::Optional(_)) => return Ok(Value::Nil),
            (Some(value), Shape::Optional(inner)) => return self.decode(Some(value), inner, at),
            (None, _) => return Err(is_not(at, "missing", &needs_here(shape))),
            (Some(value), _) => value,
        };
        let wrong = |at: &[Step]| is_not(at, kind(value), &needs_here(shape));
        Ok(match (shape, value) {
            (Shape::String, Json::String(text)) => Value::Str(text.clone()),
            (Shape::Bool, Json::Bool(b)) => Value::Bool(*b),
            (Shape::Int, Json::Number(n)) => match int(n) {
                Some(n) => Value::Int(n),
                None => return Err(is_not(at, &n.to_string(), "an int")),
            },
            (Shape::Float, Json::Number(n)) => match float(n) {
                Some(x) => Value::Float(x),
                None => return Err(is_not(at, &n.to_string(), "a float")),
            },
            (Shape::Enum { members, .. }, Json::String(word)) => {
                if !members.contains(word) {
                    return Err(is_not(at, &quoted(word), &needs_here(shape)));
                }
                Value::Str(word.clone())
            }
            (Shape::List(item), Json::Array(items)) => {
                let mut list = Vec::with_capacity(items.len());
                for (index, value) in items.iter().enumerate() {
                    at.push(Step::Index(index));
                    list.push(self.decode(Some(value), item, at)?);
                    at.pop();
                }
                Value::List(list)
            }
            (Shape::Map(keyed, item), Json::Object(members)) => {
                let mut pairs = Vec::with_capacity(members.len());
                for (key, value) in members {
                    at.push(Step::Entry(key.clone()));
                    // A key of an enum is one of its members, as that enum's value is.
                    if **keyed != Shape::String {
                        self.decode(Some(&Json::String(key.clone())), keyed, at)?;
                    }
                    pairs.push((key.clone(), self.decode(Some(value), item, at)?));
                    at.pop();
                }
                Value::Map(pairs.into_iter().collect())
            }
            (Shape::Struct(i), Json::Object(members)) => self.fields(*i, members, at)?,
            (Shape::Tagged(i), Json::String(word)) => {
                let declared = &self.shape.enums[*i];
                let plain = declared
                    .members
                    .iter()
                    .any(|member| member.name == *word && member.values.is_empty());
                if !plain {
                    return Err(is_not(at, &quoted(word), &needs_here(shape)));
                }
                Value::Str(word.clone())
            }
            (Shape::Tagged(i), Json::Object(members)) => self.member(*i, members, at)?,
            _ => return Err(wrong(at)),
        })
    }

    /// The object `members`, found at `at`, as a member of enum `i` of the shape that
    /// carries values: its one key names the member, and holds its one value, or an object
    /// of its values keyed by position.
    fn member(
        &self,
        i: usize,
        members: &Map<String, Json>,
        at: &mut Vec<Step>,
    ) -> Result<Value, String> {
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
                let Json::Object(places) = held else {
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
        Ok(Value::Member {
            name: member.name.clone(),
            values,
        })
    }

    /// The object `members`, found at `at`, as struct `i` of the shape: each field, and
    /// under `Refuse` no other key. It is a [`Value::Struct`] named by the identity the walk
    /// has for `i`, and a [`Value::Map`] when it has none.
    fn fields(
        &self,
        i: usize,
        members: &Map<String, Json>,
        at: &mut Vec<Step>,
    ) -> Result<Value, String> {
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
        let mut pairs = Vec::with_capacity(declared.fields.len());
        for field in &declared.fields {
            at.push(Step::Key(field.name.clone()));
            let value = self.decode(members.get(&field.name), &field.shape, at)?;
            pairs.push((field.name.clone(), value));
            at.pop();
        }
        let fields: Entries = pairs.into_iter().collect();
        Ok(match self.identities.and_then(|names| names.get(i)) {
            Some(name) => Value::Struct {
                name: name.clone(),
                fields,
            },
            None => Value::Map(fields),
        })
    }
}

/// What a value of `shape`, a part of `reply`'s, must be, as a message names it: `a
/// string`, `an array`, `one of "Low", "High"`, or `"Approve", or an object keyed by
/// "Change" or "Reject"`.
#[must_use]
pub fn needs(shape: &Shape, reply: &ReplyShape) -> String {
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
#[must_use]
pub fn quoted(text: &str) -> String {
    Json::String(text.to_owned()).to_string()
}

/// `text` parsed as one JSON document, or the message of why it is not one within the
/// limits: its size, then its nesting, then `serde_json`'s reading of it, which names the
/// line and column.
///
/// # Errors
///
/// The message of the limit the text is over, or of where `serde_json` finds it is not JSON.
pub fn document(text: &str) -> Result<Json, String> {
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
fn parse(text: &str) -> Result<Json, serde_json::Error> {
    let mut de = serde_json::Deserializer::from_str(text);
    de.disable_recursion_limit();
    let value = Json::deserialize(&mut de)?;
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
    use super::*;
    use crate::consts::ProcRef;
    use crate::parser::{ERR_MEMBER, OK_MEMBER};
    use crate::reply::{ReplyStruct, ShapeField};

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
                        field(
                            "level",
                            Shape::Enum {
                                members: vec!["Low".into(), "High".into()],
                                description: None,
                            },
                        ),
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

    /// A struct of `name` holding `pairs`.
    fn named(name: &str, pairs: &[(&str, Value)]) -> Value {
        let Value::Map(fields) = map(pairs) else {
            unreachable!("map builds a map")
        };
        Value::Struct {
            name: name.to_owned(),
            fields,
        }
    }

    #[test]
    fn decode_given_identities_builds_named_structs_with_every_field() {
        let shape = report();
        let identities = ["Report", "shared.Bad_File", "Tree"].map(str::to_owned);
        let text = r#"{
          "level": "High",
          "extra": {"x": [1, 2]},
          "files": [
            {"path": "src/ünï.rs", "score": 1, "ok": false, "size": 3,
             "lines": {"日本": 7, "": -1}},
            {"path": "docs/a \"b\".md\nnext", "score": 0.25, "ok": true, "lines": {}}
          ],
          "tree": {"name": "root", "kids": [{"name": "日本", "kids": [], "z": null}]},
          "counts": {"ünï": 9223372036854775807}
        }"#;
        let leaf = |name: &str| named("Tree", &[("name", s(name)), ("kids", Value::List(vec![]))]);
        let want = named(
            "Report",
            &[
                ("level", s("High")),
                (
                    "files",
                    Value::List(vec![
                        named(
                            "shared.Bad_File",
                            &[
                                ("path", s("src/ünï.rs")),
                                ("score", f(1.0)),
                                ("ok", Value::Bool(false)),
                                (
                                    "lines",
                                    map(&[("日本", Value::Int(7)), ("", Value::Int(-1))]),
                                ),
                            ],
                        ),
                        named(
                            "shared.Bad_File",
                            &[
                                ("path", s("docs/a \"b\".md\nnext")),
                                ("score", f(0.25)),
                                ("ok", Value::Bool(true)),
                                ("lines", map(&[])),
                            ],
                        ),
                    ]),
                ),
                (
                    "tree",
                    named(
                        "Tree",
                        &[
                            ("name", s("root")),
                            ("kids", Value::List(vec![leaf("日本")])),
                        ],
                    ),
                ),
                ("counts", map(&[("ünï", Value::Int(i64::MAX))])),
            ],
        );
        assert_eq!(decode(text, &shape, Some(&identities)), Ok(want));

        // An optional left out, or `null`, is nil, and the struct still holds the field.
        for tree in ["", r#","tree":null"#] {
            let text = format!(r#"{{"level":"Low","files":[],"counts":{{}}{tree}}}"#);
            let want = named(
                "Report",
                &[
                    ("level", s("Low")),
                    ("files", Value::List(vec![])),
                    ("tree", Value::Nil),
                    ("counts", map(&[])),
                ],
            );
            assert_eq!(decode(&text, &shape, Some(&identities)), Ok(want), "{text}");
        }

        // Without identities a struct is a map, with the same fields.
        let plain = decode(
            r#"{"level":"Low","files":[],"counts":{},"tree":{"name":"r","kids":[]}}"#,
            &shape,
            None,
        );
        assert_eq!(
            plain,
            Ok(map(&[
                ("level", s("Low")),
                ("files", Value::List(vec![])),
                (
                    "tree",
                    map(&[("name", s("r")), ("kids", Value::List(vec![]))])
                ),
                ("counts", map(&[])),
            ]))
        );
        // A list that does not reach an index leaves that struct a map.
        let short = &identities[..1];
        assert_eq!(
            decode(
                r#"{"level":"Low","files":[],"counts":{},"tree":{"name":"r","kids":[]}}"#,
                &shape,
                Some(short)
            ),
            Ok(named(
                "Report",
                &[
                    ("level", s("Low")),
                    ("files", Value::List(vec![])),
                    (
                        "tree",
                        map(&[("name", s("r")), ("kids", Value::List(vec![]))])
                    ),
                    ("counts", map(&[])),
                ]
            ))
        );
    }
}
