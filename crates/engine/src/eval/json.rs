//! `std:json`'s getters (lang-v2 §14.10): one value, or one list of values, read out of
//! JSON text by a path. Each call parses its text again; nothing here holds a document.
//!
//! - **The text** is RFC 8259 JSON, refused past [`MAX_TEXT`] bytes before it is read,
//!   and past [`MAX_DEPTH`] levels of nesting by an iterative scan before `serde_json`,
//!   which recurses, reads it. A duplicated object key keeps its last value.
//! - **A path** is the empty path, the whole document, or steps: `key`, `.key`, `[n]`,
//!   `[]` and `["key"]`, whose only escapes are `\"` and `\\`. A bad one is an error
//!   naming its 1-based character, and is found before the text is read.
//! - **A single getter** gives `nil` where the path reaches nothing: a missing key, an
//!   index out of range or a `null`, at the end or on the way.
//! - **A list getter** gives `[]` where the path reaches nothing before its first `[]`;
//!   after it every item must reach a value of the type, or the item is an error naming
//!   its index. A path with no `[]` reads the items of the array it reaches.
//! - **Every other value of the wrong JSON type** is an error naming where it stands and
//!   both types: `items[0].id is a number, not a string`.
//!
//! A typed agent's reply (§9.3) is read here too, whole, by [`reply`], and so is the text
//! `json.decode` reads as a type (§14.10), by [`decode`]: the same text limits, and the
//! same phrasing of where a value falls short. The text `json.encode` writes is made here
//! too, by [`encode`], in the same shape, so `decode` reads it back as the value it was.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use afkd_lang::{Float, ReplyEnum, ReplyShape, Shape, ShapeField, ShapeMember, REPLY_KEY};
use serde::ser::{Error as _, SerializeMap as _};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{error::Category, Map, Number, Value};

use super::value::{MemberVal, Val};
use super::MAX_TEXT;

/// The deepest nesting a getter reads: arrays and objects open at once.
const MAX_DEPTH: usize = 128;

/// The type a getter reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Want {
    String,
    Int,
    Float,
    Bool,
}

impl Want {
    /// The type as a message names it: `a string`.
    fn shown(self) -> &'static str {
        match self {
            Self::String => "a string",
            Self::Int => "an int",
            Self::Float => "a float",
            Self::Bool => "a bool",
        }
    }
}

/// One step of a path.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// `key`, `.key` or `["key"]`: an object's member.
    Key(String),
    /// `[n]`: an array's item, from 0.
    Index(usize),
    /// `[]`: every item of an array.
    Each,
    /// A map's key in a reply, which a path writes in brackets as the language reads it:
    /// `["日本"]`.
    Entry(String),
}

impl Step {
    /// What the value this step reads into must be.
    fn needs(&self) -> &'static str {
        match self {
            Self::Key(_) | Self::Entry(_) => "an object",
            Self::Index(_) | Self::Each => "an array",
        }
    }
}

/// `json.string`, `json.int`, `json.float` or `json.bool` (§14.10): the value of type
/// `want` at `path` in `text`, `None` where the path reaches nothing, or the message of
/// why it cannot be read.
pub(super) fn one(text: &str, path: &str, want: Want) -> Result<Option<Val>, String> {
    let steps = parse_path(path, false)?;
    let document = document(text)?;
    let mut value = &document;
    for (n, step) in steps.iter().enumerate() {
        let found = match (step, value) {
            (_, Value::Null) => None,
            (Step::Key(key), Value::Object(members)) => members.get(key),
            (Step::Index(index), Value::Array(items)) => items.get(*index),
            _ => return Err(is_not(&steps[..n], &[], kind(value), step.needs())),
        };
        match found {
            Some(next) => value = next,
            None => return Ok(None),
        }
    }
    if value.is_null() {
        return Ok(None);
    }
    read(value, want)
        .map(Some)
        .map_err(|kind| is_not(&steps, &[], &kind, want.shown()))
}

/// Where a list getter's walk stands: the value it reached and the index each `[]` on
/// the way took.
struct Reached<'v> {
    value: &'v Value,
    items: Vec<usize>,
}

/// `json.strings` or `json.ints` (§14.10): the values of type `want` that `path` reaches
/// in `text`, in document order, or the message of why they cannot be read.
pub(super) fn list(text: &str, path: &str, want: Want) -> Result<Vec<Val>, String> {
    let mut steps = parse_path(path, true)?;
    if !steps.contains(&Step::Each) {
        steps.push(Step::Each);
    }
    let document = document(text)?;
    let mut reached = vec![Reached {
        value: &document,
        items: Vec::new(),
    }];
    let mut past_each = false;
    for (n, step) in steps.iter().enumerate() {
        let mut next = Vec::with_capacity(reached.len());
        for at in reached {
            let found = match (step, at.value) {
                // Before the first `[]` there is one value, and nothing there is no items.
                (_, Value::Null) if !past_each => return Ok(Vec::new()),
                (Step::Key(key), Value::Object(members)) => members.get(key),
                (Step::Index(index), Value::Array(items)) => items.get(*index),
                (Step::Each, Value::Array(items)) => {
                    next.extend(items.iter().enumerate().map(|(index, value)| Reached {
                        value,
                        items: [at.items.as_slice(), &[index]].concat(),
                    }));
                    continue;
                }
                (_, value) => {
                    return Err(is_not(&steps[..n], &at.items, kind(value), step.needs()))
                }
            };
            match found {
                Some(value) => next.push(Reached {
                    value,
                    items: at.items,
                }),
                None if !past_each => return Ok(Vec::new()),
                None => {
                    let needs = steps.get(n + 1).map_or(want.shown(), Step::needs);
                    return Err(is_not(&steps[..=n], &at.items, "missing", needs));
                }
            }
        }
        past_each |= *step == Step::Each;
        reached = next;
    }
    reached
        .into_iter()
        .map(|at| {
            read(at.value, want).map_err(|kind| is_not(&steps, &at.items, &kind, want.shown()))
        })
        .collect()
}

/// `value` as a value of type `want`, or what it is instead: `a number`, or for an int the
/// number itself, `1.5`.
fn read(value: &Value, want: Want) -> Result<Val, String> {
    match (want, value) {
        (Want::String, Value::String(text)) => Ok(Val::Str(text.clone())),
        (Want::Bool, Value::Bool(b)) => Ok(Val::Bool(*b)),
        (Want::Int, Value::Number(n)) => int(n).map(Val::Int).ok_or_else(|| n.to_string()),
        (Want::Float, Value::Number(n)) => float(n).map(Val::Float).ok_or_else(|| n.to_string()),
        _ => Err(kind(value).to_owned()),
    }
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

/// `<where> is <is>, not <needs>`, where `steps` and the indices of their `[]`s, `items`,
/// say where.
fn is_not(steps: &[Step], items: &[usize], is: &str, needs: &str) -> String {
    format!("{} is {is}, not {needs}", shown(steps, items))
}

/// The concrete place `steps` reach, each `[]` written as the index it took from `items`:
/// `items[0].id`, `["a.b"]`, or `the document` for none.
fn shown(steps: &[Step], items: &[usize]) -> String {
    if steps.is_empty() {
        return "the document".to_owned();
    }
    let mut items = items.iter();
    let mut out = String::new();
    for step in steps {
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
            Step::Each => match items.next() {
                Some(index) => {
                    let _ = write!(out, "[{index}]");
                }
                None => out.push_str("[]"),
            },
        }
    }
    out
}

/// A typed agent's reply `text` (§9.3) read as `shape`: the value under [`REPLY_KEY`]
/// of the object the reply is, or the message of where it falls short. All or nothing:
/// the first misfit is the error, and no part of the value is kept. An extra key on a
/// struct is a misfit, a missing or `null` optional is `nil`, a struct is a map that
/// holds each of its fields, and an enum's member that carries values is an object of its
/// one key.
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
        return Err(misfit(is_not(&[], &[], kind(&document), "an object")));
    };
    let mut at = vec![Step::Key(REPLY_KEY.to_owned())];
    Typed { shape }
        .decode(members.get(REPLY_KEY), &shape.root, &mut at)
        .map_err(misfit)
}

/// Where and why a text does not decode into a type (§14.10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Misfit {
    /// Where the value falls short, in a getter's path syntax: `[1].reason`, or `""` for
    /// the root and for the text itself.
    pub(super) path: String,
    /// Why: `[1].reason is missing, not a string`.
    pub(super) message: String,
}

/// `json.decode[T](text)` (§14.10): the whole of `text` read as `shape`, as a typed reply's
/// value is, with no object around it: all or nothing, an extra key on a struct a misfit,
/// and a missing or `null` optional `nil`, at the root too. Within the getters' limits.
pub(super) fn decode(text: &str, shape: &ReplyShape) -> Result<Val, Misfit> {
    let document = document(text).map_err(|message| Misfit {
        path: String::new(),
        message,
    })?;
    let mut at = Vec::new();
    Typed { shape }
        .decode(Some(&document), &shape.root, &mut at)
        .map_err(|message| Misfit {
            path: if at.is_empty() {
                String::new()
            } else {
                shown(&at, &[])
            },
            message,
        })
}

/// A tool call's `arguments` (§9.8), the object an agent sent, read as the parameters of
/// `input`, the struct of those the tool takes: each key a parameter, its value read as the
/// parameter's type as `json.decode` reads a struct's field, all or nothing. A parameter
/// `required` marks must be there, unless it is a `T?`; one it does not is left out, for the
/// call to give its default. No arguments at all, or `null`, are an empty object.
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
            shown(&at, &[]),
            declared.name
        ));
    }
    let typed = Typed { shape: input };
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

/// A walk of a reply's value against its shape.
struct Typed<'s> {
    shape: &'s ReplyShape,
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
            (None, _) => return Err(is_not(at, &[], "missing", &needs_here(shape))),
            (Some(value), _) => value,
        };
        let wrong = |at: &[Step]| is_not(at, &[], kind(value), &needs_here(shape));
        Ok(match (shape, value) {
            (Shape::String, Value::String(text)) => Val::Str(text.clone()),
            (Shape::Bool, Value::Bool(b)) => Val::Bool(*b),
            (Shape::Int, Value::Number(n)) => match int(n) {
                Some(n) => Val::Int(n),
                None => return Err(is_not(at, &[], &n.to_string(), "an int")),
            },
            (Shape::Float, Value::Number(n)) => match float(n) {
                Some(x) => Val::Float(x),
                None => return Err(is_not(at, &[], &n.to_string(), "a float")),
            },
            (Shape::Enum { members, .. }, Value::String(word)) => {
                if !members.contains(word) {
                    return Err(is_not(at, &[], &quoted(word), &needs_here(shape)));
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
                    return Err(is_not(at, &[], &quoted(word), &needs_here(shape)));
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
                shown(at, &[]),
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
                shown(at, &[]),
                declared.name
            ));
        };
        let values = match member.values.as_slice() {
            [one] => vec![self.decode(Some(held), one, at)?],
            shapes => {
                let Value::Object(places) = held else {
                    return Err(is_not(at, &[], kind(held), "an object"));
                };
                let keys: Vec<String> = (0..shapes.len()).map(ShapeMember::key).collect();
                if let Some(extra) = places.keys().find(|key| !keys.contains(key)) {
                    at.push(Step::Key(extra.clone()));
                    return Err(format!(
                        "{} is not a value of {}.{}",
                        shown(at, &[]),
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
    /// no other key.
    fn fields(
        &self,
        i: usize,
        members: &Map<String, Value>,
        at: &mut Vec<Step>,
    ) -> Result<Val, String> {
        let declared = &self.shape.structs[i];
        if let Some(extra) = members
            .keys()
            .find(|key| !declared.fields.iter().any(|field| field.name == **key))
        {
            at.push(Step::Key(extra.clone()));
            return Err(format!(
                "{} is not a field of {}",
                shown(at, &[]),
                declared.name
            ));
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

/// The steps of `path` (§14.10), `[]` allowed only in a list getter's, or the message
/// naming the 1-based character where it goes wrong, `len + 1` for its end.
fn parse_path(path: &str, list: bool) -> Result<Vec<Step>, String> {
    let chars: Vec<char> = path.chars().collect();
    let invalid =
        |at: usize, what: &str| format!("invalid path \"{path}\" at character {}: {what}", at + 1);
    let mut steps = Vec::new();
    if chars.is_empty() {
        return Ok(steps);
    }
    let mut at = 0;
    if chars[0] != '[' {
        at = bare_key(&chars, 0, &mut steps).map_err(|(at, what)| invalid(at, what))?;
    }
    loop {
        at = match chars.get(at) {
            None => return Ok(steps),
            Some('.') => bare_key(&chars, at + 1, &mut steps),
            Some('[') => bracket(&chars, at, list, &mut steps),
            Some(']') => Err((at, "] without [")),
            Some(_) => Err((at, "expected . or [ after ]")),
        }
        .map_err(|(at, what)| invalid(at, what))?;
    }
}

/// Reads the bare key starting at `start` onto `steps`: the end of the key, or where and
/// why there is none.
fn bare_key(
    chars: &[char],
    start: usize,
    steps: &mut Vec<Step>,
) -> Result<usize, (usize, &'static str)> {
    let len = chars[start..]
        .iter()
        .take_while(|c| !matches!(c, '.' | '[' | ']'))
        .count();
    match chars.get(start) {
        Some(']') => Err((start, "] without [")),
        _ if len == 0 => Err((start, "a key is empty")),
        _ => {
            steps.push(Step::Key(chars[start..start + len].iter().collect()));
            Ok(start + len)
        }
    }
}

/// Reads the bracket step whose `[` is at `open` onto `steps`: the character after its
/// `]`, or where and why it is not one.
fn bracket(
    chars: &[char],
    open: usize,
    list: bool,
    steps: &mut Vec<Step>,
) -> Result<usize, (usize, &'static str)> {
    let never_closed = (open, "[ is never closed");
    let first = open + 1;
    match chars.get(first) {
        None => Err(never_closed),
        Some(']') if list => {
            steps.push(Step::Each);
            Ok(first + 1)
        }
        Some(']') => Err((
            open,
            "[] takes every item, which only json.strings and json.ints read",
        )),
        Some(c) if c.is_ascii_digit() => {
            let end = first
                + chars[first..]
                    .iter()
                    .take_while(|c| c.is_ascii_digit())
                    .count();
            match chars.get(end) {
                Some(']') => {}
                None => return Err(never_closed),
                Some(_) => return Err((end, "expected ] after the index")),
            }
            let digits: String = chars[first..end].iter().collect();
            let index = digits
                .parse()
                .map_err(|_| (first, "the index is too large"))?;
            steps.push(Step::Index(index));
            Ok(end + 1)
        }
        Some('"') => {
            let mut key = String::new();
            let mut at = first + 1;
            loop {
                match chars.get(at) {
                    None => return Err((first, "the quoted key is never closed")),
                    Some('"') => break,
                    Some('\\') => match chars.get(at + 1) {
                        Some(&c @ ('"' | '\\')) => {
                            key.push(c);
                            at += 2;
                        }
                        None => return Err((first, "the quoted key is never closed")),
                        Some(_) => return Err((at + 1, "expected \\\" or \\\\ after \\")),
                    },
                    Some(&c) => {
                        key.push(c);
                        at += 1;
                    }
                }
            }
            match chars.get(at + 1) {
                Some(']') => {
                    steps.push(Step::Key(key));
                    Ok(at + 2)
                }
                None => Err(never_closed),
                Some(_) => Err((at + 1, "expected ] after the quoted key")),
            }
        }
        Some(_) => Err((first, "expected an index, [] or a quoted key")),
    }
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

    /// A path's error, from a list getter's parse when `list`.
    fn path_error(path: &str, list: bool) -> String {
        parse_path(path, list).unwrap_err()
    }

    const CATALOG: &str = r#"{
  "items": [
    { "id": "6ac7…", "key": "KIA|Ceed — 日本 ✓", "seats": 5, "price": 1.5, "electric": false },
    { "id": "b2\n\"quoted\"", "key": "VW|ID.3", "seats": -9223372036854775808, "price": 3, "electric": true }
  ],
  "total": 690,
  "ratio": 1e300,
  "missing": null,
  "tags": ["a", "é", ""],
  "matrix": [[1, 2], [], [3]],
  "a.b": { "c]": "dotted", "say \"hi\"": "quoted", "back\\slash": "slashed" },
  "": "empty key",
  "日本": { "名前": "unicode key" }
}"#;

    #[test]
    fn a_missing_key_an_index_out_of_range_or_null_is_nil() {
        for path in [
            "nope",
            "items[2]",
            "items[2].id",
            "items[0].nope",
            "missing",
            "missing.id",
            "missing[0]",
            "tags[99]",
            "a.b",
        ] {
            for want in [Want::String, Want::Int, Want::Float, Want::Bool] {
                assert_eq!(one(CATALOG, path, want), Ok(None), "{path} {want:?}");
            }
        }
        assert_eq!(one("null", "", Want::String), Ok(None));
        assert_eq!(one(r#"{"a":null}"#, "a.b", Want::Bool), Ok(None));
        for path in ["nope", "nope[].id", "missing", "missing[].id", "items[5][]"] {
            assert_eq!(list(CATALOG, path, Want::String), Ok(Vec::new()), "{path}");
        }
        assert_eq!(list("null", "", Want::Int), Ok(Vec::new()));
        assert_eq!(
            list(r#"{"items":[]}"#, "items[].id", Want::String),
            Ok(Vec::new())
        );
    }

    #[test]
    fn a_value_of_another_type_names_the_path_and_both_types() {
        let catalog = r#"{"items":[{"id":7}],"meta":{"n":1},"tags":"x","ok":true,"list":[]}"#;
        let err = |path, want| one(catalog, path, want).unwrap_err();
        assert_eq!(
            err("items[0].id", Want::String),
            "items[0].id is a number, not a string"
        );
        assert_eq!(err("meta", Want::Int), "meta is an object, not an int");
        assert_eq!(err("list", Want::Float), "list is an array, not a float");
        assert_eq!(err("tags", Want::Bool), "tags is a string, not a bool");
        assert_eq!(err("ok", Want::String), "ok is a bool, not a string");
        assert_eq!(
            err("", Want::String),
            "the document is an object, not a string"
        );
        assert_eq!(
            err("items.id", Want::String),
            "items is an array, not an object"
        );
        assert_eq!(err("meta[0]", Want::Int), "meta is an object, not an array");
        assert_eq!(err("tags.x", Want::Int), "tags is a string, not an object");
        assert_eq!(
            list(catalog, "tags[]", Want::String).unwrap_err(),
            "tags is a string, not an array"
        );
        assert_eq!(
            list(catalog, "meta", Want::Int).unwrap_err(),
            "meta is an object, not an array"
        );
        assert_eq!(
            one(r#"{"a.b":{"":1}}"#, r#"["a.b"][""]"#, Want::String).unwrap_err(),
            r#"["a.b"][""] is a number, not a string"#
        );
        assert_eq!(
            one(
                r#"{"k":{"say \"hi\"\\":1}}"#,
                r#"k["say \"hi\"\\"]"#,
                Want::Bool
            )
            .unwrap_err(),
            r#"k["say \"hi\"\\"] is a number, not a bool"#
        );
    }

    #[test]
    fn json_int_takes_only_an_integer_that_fits() {
        let numbers = r#"{"half":1.5,"huge":1e300,"one":1.0,"hundred":1e2,"big":9223372036854775808,"low":-9223372036854775809,"max":9223372036854775807}"#;
        let err = |path| one(numbers, path, Want::Int).unwrap_err();
        assert_eq!(err("half"), "half is 1.5, not an int");
        assert_eq!(err("huge"), "huge is 1e+300, not an int");
        assert_eq!(err("one"), "one is 1.0, not an int");
        assert_eq!(err("hundred"), "hundred is 100.0, not an int");
        assert_eq!(err("big"), "big is 9223372036854775808, not an int");
        assert_eq!(
            one("0.0", "", Want::Int).unwrap_err(),
            "the document is 0.0, not an int"
        );
        // serde_json reads `-0` as `-0.0`, which no int is, so both read as 0.
        assert_eq!(one("-0.0", "", Want::Int), Ok(Some(Val::Int(0))));
        assert_eq!(err("low"), "low is -9.223372036854776e+18, not an int");
        assert_eq!(one(numbers, "max", Want::Int), Ok(Some(Val::Int(i64::MAX))));
        assert_eq!(
            one(numbers, "big", Want::Float),
            Ok(Some(f(9.223_372_036_854_776e18)))
        );
        assert_eq!(
            list("[1, 2.5]", "", Want::Int).unwrap_err(),
            "[1] is 2.5, not an int"
        );
    }

    #[test]
    fn a_list_item_of_another_type_names_its_index() {
        let rows = r#"{"items":[{"id":"a"},{"id":null},{"id":"c"}],"gap":[{"id":"a"},{}],
            "deep":[{"meta":{"id":"a"}},{"id":"b"}],"nulls":[{"meta":null}],
            "rows":[["a"],[1]],"tags":["a",null],"nested":[["a"]]}"#;
        let err = |path| list(rows, path, Want::String).unwrap_err();
        assert_eq!(err("items[].id"), "items[1].id is null, not a string");
        assert_eq!(err("gap[].id"), "gap[1].id is missing, not a string");
        assert_eq!(
            err("deep[].meta.id"),
            "deep[1].meta is missing, not an object"
        );
        assert_eq!(
            err("nulls[].meta.id"),
            "nulls[0].meta is null, not an object"
        );
        assert_eq!(err("rows[][]"), "rows[1][0] is a number, not a string");
        assert_eq!(err("tags"), "tags[1] is null, not a string");
        assert_eq!(err("nested[]"), "nested[0] is an array, not a string");
        assert_eq!(err("rows[][3]"), "rows[0][3] is missing, not a string");
        assert_eq!(
            list(rows, "items[].id", Want::Int).unwrap_err(),
            "items[0].id is a string, not an int"
        );
    }

    #[test]
    fn path_syntax() {
        use Step::{Each, Index, Key};
        let key = |k: &str| Key(k.to_owned());
        let parses = |path: &str| parse_path(path, true).unwrap();
        assert_eq!(parses(""), []);
        assert_eq!(parses("[0]"), [Index(0)]);
        assert_eq!(parses("[007]"), [Index(7)]);
        assert_eq!(parses(r#"["a.b"]"#), [key("a.b")]);
        assert_eq!(parses(r#"[""]"#), [key("")]);
        assert_eq!(parses(r#"a["b]c"].d"#), [key("a"), key("b]c"), key("d")]);
        assert_eq!(parses(r#"["say \"hi\" \\"]"#), [key(r#"say "hi" \"#)]);
        assert_eq!(parses("名前.ключ"), [key("名前"), key("ключ")]);
        assert_eq!(
            parses(r#"a key."quoted""#),
            [key("a key"), key(r#""quoted""#)]
        );
        assert_eq!(parses("rows[][]"), [key("rows"), Each, Each]);
        assert_eq!(
            parses("items[].id[2]"),
            [key("items"), Each, key("id"), Index(2)]
        );
        assert_eq!(parses("[][0]"), [Each, Index(0)]);

        let invalid = |path: &str, at: usize, what: &str| {
            assert_eq!(
                path_error(path, true),
                format!("invalid path \"{path}\" at character {at}: {what}")
            );
        };
        invalid("a..b", 3, "a key is empty");
        invalid(".a", 1, "a key is empty");
        invalid("a.", 3, "a key is empty");
        invalid("a.[0]", 3, "a key is empty");
        invalid("a[", 2, "[ is never closed");
        invalid("a[0", 2, "[ is never closed");
        invalid(r#"a["b"#, 3, "the quoted key is never closed");
        invalid(r#"a["b\"#, 3, "the quoted key is never closed");
        invalid(r#"a["b"#, 3, "the quoted key is never closed");
        invalid(r#"["b"x]"#, 5, "expected ] after the quoted key");
        invalid(r#"["b""#, 1, "[ is never closed");
        invalid(r#"["\n"]"#, 4, r#"expected \" or \\ after \"#);
        invalid("a]", 2, "] without [");
        invalid("]", 1, "] without [");
        invalid("a.]", 3, "] without [");
        invalid("a[0]]", 5, "] without [");
        invalid("a[0]b", 5, "expected . or [ after ]");
        invalid("[x]", 2, "expected an index, [] or a quoted key");
        invalid("[-1]", 2, "expected an index, [] or a quoted key");
        invalid("[ 0 ]", 2, "expected an index, [] or a quoted key");
        invalid("[0 ]", 3, "expected ] after the index");
        invalid("[99999999999999999999999]", 2, "the index is too large");
        // Positions count characters, not bytes.
        invalid("日本語..x", 5, "a key is empty");
        invalid("ключ[0]x", 8, "expected . or [ after ]");
        assert_eq!(
            path_error("items[].id", false),
            "invalid path \"items[].id\" at character 6: [] takes every item, which only \
             json.strings and json.ints read"
        );
        // The path is read before the text.
        assert_eq!(
            one("not json", "a..b", Want::String).unwrap_err(),
            "invalid path \"a..b\" at character 3: a key is empty"
        );
    }

    #[test]
    fn invalid_json_gives_line_and_column() {
        let err = |text: &str| one(text, "", Want::String).unwrap_err();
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
            one(r#"{"a":1,"a":2}"#, "a", Want::Int),
            Ok(Some(Val::Int(2)))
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
        let deepest = format!("{}a", "a.".repeat(127));
        assert_eq!(
            one(&objects(128), &deepest, Want::Int),
            Ok(Some(Val::Int(1)))
        );
        assert_eq!(
            list(&arrays(128), "", Want::Int).unwrap_err(),
            "[0] is an array, not an int"
        );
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
    fn decode_says_where_a_text_falls_short() {
        let file = r#"{"path":"a","score":1,"ok":true,"lines":{}}"#;
        let list = decoding(Shape::List(Box::new(Shape::Struct(1))));
        let rows: Vec<(String, Misfit)> = vec![
            (
                format!(r#"[{file},{{"score":1,"ok":true,"lines":{{}}}}]"#),
                misfit("[1].path", "[1].path is missing, not a string"),
            ),
            (
                r#"[{"path":"a","score":1,"ok":true,"lines":{},"size":3}]"#.into(),
                misfit("[0].size", "[0].size is not a field of Bad_File"),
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
        // A key the getters' paths quote is quoted in the path too.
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

    /// `shape`, written as a type alias described by `text` (lang-v2 §5.12).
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
    fn decode_names_a_members_place_in_the_getters_syntax() {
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
