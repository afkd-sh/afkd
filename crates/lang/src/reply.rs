//! The shape of a typed reply (reference §7.4): what the `[T]` of `ask agent[T](…)` names,
//! as the JSON a reply of it is, and the JSON schemas the agent's CLI is handed so it
//! answers in that shape. Vendor-blind: a provider picks the [`SchemaForm`] its CLI
//! takes, and the engine decodes every reply against the one shape.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value as Json};

/// The key of the object a typed reply is: `{"value": …}`. A schema's root is an object
/// on both forms, so the type sits under this key, and a misfit's path starts with it.
pub const REPLY_KEY: &str = "value";

/// The type of an agent's reply as JSON data, with the structs and enums it names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyShape {
    /// The type as a message writes it: `list[Bad_File]`.
    pub shown: String,
    /// The reply's value.
    pub root: Shape,
    /// The structs the shape names, each once, recursive ones included; a
    /// [`Shape::Struct`] is an index into it.
    pub structs: Vec<ReplyStruct>,
    /// The enums with a member that carries values the shape names, each once, recursive
    /// ones included; a [`Shape::Tagged`] is an index into it.
    pub enums: Vec<ReplyEnum>,
}

/// One struct of a [`ReplyShape`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyStruct {
    /// Its name as a message writes it: `Bad_File`.
    pub name: String,
    /// Its name in the schema's `$defs`: its name, a struct with type parameters' types
    /// written into it as plain word characters, `Box_int`, with `_2`, `_3`… after it when
    /// two structs would share one.
    pub def: String,
    /// Its fields, in declaration order, each required.
    pub fields: Vec<ShapeField>,
    /// Its description, from the `///` lines above its declaration (reference §1.2).
    pub description: Option<String>,
}

/// One field of a [`ReplyStruct`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShapeField {
    /// Its name.
    pub name: String,
    /// Its type's shape.
    pub shape: Shape,
    /// Its description, from the `///` lines above it (reference §1.2).
    pub description: Option<String>,
}

/// One enum of a [`ReplyShape`] with a member that carries values (reference §2.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyEnum {
    /// Its name as a message writes it: `Build`.
    pub name: String,
    /// Its name in the schema's `$defs`, which it shares with the structs: its name, with
    /// `_2`, `_3`… after it when two types share one.
    pub def: String,
    /// Its members, in declaration order.
    pub members: Vec<ShapeMember>,
    /// Its description, from the `///` lines above its declaration (reference §1.2).
    pub description: Option<String>,
}

impl ReplyEnum {
    /// The member named `name`, which carries values; `None` for a member that carries
    /// none, and for a name that is no member.
    #[must_use]
    pub fn carrying(&self, name: &str) -> Option<&ShapeMember> {
        self.members
            .iter()
            .find(|member| member.name == name && !member.values.is_empty())
    }
}

/// One member of a [`ReplyEnum`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShapeMember {
    /// Its name.
    pub name: String,
    /// The shapes of the values it carries, in order; none for a member that carries none.
    pub values: Vec<Shape>,
    /// Its description, from the `///` lines above it (reference §1.2).
    pub description: Option<String>,
}

impl ShapeMember {
    /// The key of value `place` in the object a member that carries several holds:
    /// `"0"`, `"1"` and on.
    #[must_use]
    pub fn key(place: usize) -> String {
        place.to_string()
    }
}

/// One position of a [`ReplyShape`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Shape {
    /// `str`
    String,
    /// `int`: an integral number in 64 bits.
    Int,
    /// `float`: any number.
    Float,
    /// `bool`
    Bool,
    /// An enum: one of its members' names.
    Enum {
        /// Its members' names, in declaration order.
        members: Vec<String>,
        /// Its description, from the `///` lines above its declaration (reference §1.2).
        description: Option<String>,
    },
    /// `list[T]`
    List(Box<Self>),
    /// `map[K, V]`: its key, a [`Shape::String`] or a [`Shape::Enum`], and its value.
    Map(Box<Self>, Box<Self>),
    /// `T?`: a `T`, or `null` or absent.
    Optional(Box<Self>),
    /// A struct, by its index in [`ReplyShape::structs`].
    Struct(usize),
    /// An enum with a member that carries values, by its index in [`ReplyShape::enums`]: a
    /// member that carries none is its name, and one that carries values an object of its
    /// one key, holding its one value or an object of its values keyed by position.
    Tagged(usize),
    /// A position whose type is written as a described type alias (reference §2.14): `shape`,
    /// carrying the alias's description. It is decoded as `shape` is.
    Described {
        /// The shape of the type the alias names.
        shape: Box<Self>,
        /// The alias's description, from the `///` lines above its declaration.
        description: String,
    },
}

impl Shape {
    /// The shape a value at this position is decoded and written as: this one, under any
    /// alias's description.
    #[must_use]
    pub fn plain(&self) -> &Self {
        let mut shape = self;
        while let Self::Described { shape: inner, .. } = shape {
            shape = inner;
        }
        shape
    }
}

/// The form of JSON schema a CLI takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaForm {
    /// Any JSON schema: a map is an object of its values.
    Open,
    /// The strict form codex takes, where every object lists its properties, so a map is a
    /// list of `{"key": …, "value": …}` pairs, which [`ReplyShape::unpair`] folds back.
    Strict,
}

impl ReplyShape {
    /// The JSON schema of a reply of this shape, in `form`: an object with the value
    /// under [`REPLY_KEY`], every struct a `$defs` entry that lists each field as
    /// required and allows no other, and an optional as its type or `null`. A described
    /// struct, enum or field has its text as `"description"` on its `$defs` entry, its
    /// schema or its property, beside the `$ref` of a struct-typed field, and so does a
    /// position written as a described alias. Texts that meet at one schema are joined by
    /// a blank line: a field's first, then an alias's, then an enum's.
    ///
    /// An enum with a member that carries values is a `$defs` entry too, an `anyOf` of its
    /// members: those that carry none as one `enum` of strings, whose description is a
    /// `name: text` line for each described one, then each that carries values as an object
    /// of its one key, carrying its description. That key holds the member's one value, or
    /// an object of its values keyed `"0"`, `"1"` and on, each required, since a CLI's
    /// structured output takes no tuple arrays.
    #[must_use]
    pub fn schema(&self, form: SchemaForm) -> Json {
        let mut root = object(vec![(
            REPLY_KEY.to_owned(),
            self.position(&self.root, form),
        )]);
        let defs = self.defs(form, None);
        if !defs.is_empty() {
            root["$defs"] = Json::Object(defs);
        }
        root
    }

    /// The JSON schema of a tool's input (reference §7.6), when this shape's root is the
    /// struct of the parameters the agent sets: an object of its fields, each written as a
    /// struct's field is in the open form of [`schema`](Self::schema), listing as required
    /// those `required` marks, in order, and allowing no other property. The other structs
    /// and enums it names are its `$defs` entries. `None` when the root is no struct.
    #[must_use]
    pub fn input_schema(&self, required: &[bool]) -> Option<Json> {
        let Shape::Struct(root) = self.root else {
            return None;
        };
        let fields = &self.structs[root].fields;
        let properties: Map<String, Json> = fields
            .iter()
            .map(|field| (field.name.clone(), self.property(field, SchemaForm::Open)))
            .collect();
        let required: Vec<&str> = fields
            .iter()
            .zip(required)
            .filter(|(_, required)| **required)
            .map(|(field, _)| field.name.as_str())
            .collect();
        let mut schema = json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        });
        let defs = self.defs(SchemaForm::Open, Some(root));
        if !defs.is_empty() {
            schema["$defs"] = Json::Object(defs);
        }
        Some(schema)
    }

    /// The `$defs` entries of the structs and enums the shape names, in `form`, but for
    /// struct `skip`.
    fn defs(&self, form: SchemaForm, skip: Option<usize>) -> Map<String, Json> {
        let structs = (self.structs.iter().enumerate())
            .filter(|(i, _)| Some(*i) != skip)
            .map(|(_, s)| {
                let fields = s
                    .fields
                    .iter()
                    .map(|field| (field.name.clone(), self.property(field, form)))
                    .collect();
                let mut def = object(fields);
                if let Some(text) = &s.description {
                    describe(&mut def, text);
                }
                (s.def.clone(), def)
            });
        let enums = self.enums.iter().map(|e| {
            let mut def = json!({"anyOf": self.members(e, form)});
            if let Some(text) = &e.description {
                describe(&mut def, text);
            }
            (e.def.clone(), def)
        });
        structs.chain(enums).collect()
    }

    /// The schema of struct field `field`, in `form`, with its description.
    fn property(&self, field: &ShapeField, form: SchemaForm) -> Json {
        let mut property = self.position(&field.shape, form);
        if let Some(text) = &field.description {
            describe(&mut property, text);
        }
        property
    }

    /// The cases of the `anyOf` enum `e` is: its members that carry nothing as one, then
    /// each that carries values.
    fn members(&self, e: &ReplyEnum, form: SchemaForm) -> Vec<Json> {
        let (plain, carrying): (Vec<&ShapeMember>, Vec<&ShapeMember>) = e
            .members
            .iter()
            .partition(|member| member.values.is_empty());
        let mut cases = Vec::with_capacity(carrying.len() + 1);
        if !plain.is_empty() {
            let names: Vec<&str> = plain.iter().map(|member| member.name.as_str()).collect();
            let mut case = json!({"type": "string", "enum": names});
            let described = plain
                .iter()
                .map(|member| (member.name.as_str(), member.description.as_deref()));
            if let Some(text) = member_lines(described) {
                describe(&mut case, &text);
            }
            cases.push(case);
        }
        for member in carrying {
            let held = match member.values.as_slice() {
                [one] => self.position(one, form),
                values => object(
                    values
                        .iter()
                        .enumerate()
                        .map(|(place, value)| (ShapeMember::key(place), self.position(value, form)))
                        .collect(),
                ),
            };
            let mut case = object(vec![(member.name.clone(), held)]);
            if let Some(text) = &member.description {
                describe(&mut case, text);
            }
            cases.push(case);
        }
        cases
    }

    fn position(&self, shape: &Shape, form: SchemaForm) -> Json {
        match shape {
            Shape::String => json!({"type": "string"}),
            Shape::Int => json!({"type": "integer"}),
            Shape::Float => json!({"type": "number"}),
            Shape::Bool => json!({"type": "boolean"}),
            Shape::Enum {
                members,
                description,
            } => {
                let mut schema = json!({"type": "string", "enum": members});
                if let Some(text) = description {
                    describe(&mut schema, text);
                }
                schema
            }
            Shape::List(item) => json!({"type": "array", "items": self.position(item, form)}),
            Shape::Map(key, item) => match form {
                SchemaForm::Open => {
                    let values = self.position(item, form);
                    let mut schema = json!({"type": "object", "additionalProperties": values});
                    // A key of an enum names its members; a string key is any property's.
                    if **key != Shape::String {
                        schema["propertyNames"] = self.position(key, form);
                    }
                    schema
                }
                SchemaForm::Strict => {
                    let pair = object(vec![
                        ("key".to_owned(), self.position(key, form)),
                        ("value".to_owned(), self.position(item, form)),
                    ]);
                    json!({"type": "array", "items": pair})
                }
            },
            Shape::Optional(inner) => {
                json!({"anyOf": [self.position(inner, form), {"type": "null"}]})
            }
            Shape::Struct(i) => json!({"$ref": format!("#/$defs/{}", self.structs[*i].def)}),
            Shape::Tagged(i) => json!({"$ref": format!("#/$defs/{}", self.enums[*i].def)}),
            Shape::Described { shape, description } => {
                let mut schema = self.position(shape, form);
                describe(&mut schema, description);
                schema
            }
        }
    }

    /// Folds a reply written in the [`SchemaForm::Strict`] form back into the open
    /// one: at each map position, a list of `{"key": …, "value": …}` pairs becomes an
    /// object. Anything that does not have the form is left as it is, for the decode
    /// to report.
    pub fn unpair(&self, reply: &mut Json) {
        if let Some(value) = reply.get_mut(REPLY_KEY) {
            self.unpair_at(&self.root, value, 0);
        }
    }

    fn unpair_at(&self, shape: &Shape, json: &mut Json, depth: usize) {
        // Stop past any depth a parsed reply reaches, so a value built by hand cannot
        // run the stack out.
        if depth > UNPAIR_DEPTH {
            return;
        }
        match (shape, json) {
            (Shape::List(item), Json::Array(items)) => {
                for json in items {
                    self.unpair_at(item, json, depth + 1);
                }
            }
            (Shape::Map(_, item), json @ Json::Array(_)) => {
                let Some(mut map) = pairs(json) else {
                    return;
                };
                for json in map.values_mut() {
                    self.unpair_at(item, json, depth + 1);
                }
                *json = Json::Object(map);
            }
            (Shape::Map(_, item), Json::Object(map)) => {
                for json in map.values_mut() {
                    self.unpair_at(item, json, depth + 1);
                }
            }
            (Shape::Optional(inner) | Shape::Described { shape: inner, .. }, json) => {
                self.unpair_at(inner, json, depth);
            }
            (Shape::Struct(i), Json::Object(map)) => {
                for field in &self.structs[*i].fields {
                    if let Some(json) = map.get_mut(&field.name) {
                        self.unpair_at(&field.shape, json, depth + 1);
                    }
                }
            }
            (Shape::Tagged(i), Json::Object(map)) if map.len() == 1 => {
                let Some((name, held)) = map.iter_mut().next() else {
                    return;
                };
                let Some(member) = self.enums[*i].carrying(name) else {
                    return;
                };
                match (member.values.as_slice(), held) {
                    ([one], held) => self.unpair_at(one, held, depth + 1),
                    (values, Json::Object(places)) => {
                        for (place, value) in values.iter().enumerate() {
                            if let Some(json) = places.get_mut(&ShapeMember::key(place)) {
                                self.unpair_at(value, json, depth + 2);
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

/// How deep [`ReplyShape::unpair`] walks: past the 128 levels `serde_json` parses.
const UNPAIR_DEPTH: usize = 256;

/// An object schema of `fields`, each required, with no other property.
fn object(fields: Vec<(String, Json)>) -> Json {
    let required: Vec<Json> = fields.iter().map(|(name, _)| json!(name)).collect();
    let properties: Map<String, Json> = fields.into_iter().collect();
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

/// The description of an enum's members that carry nothing, from their own, `members`
/// with each one's name: a `name: text` line for each described one, or `None` when none
/// is.
pub(crate) fn member_lines<'m>(
    members: impl Iterator<Item = (&'m str, Option<&'m str>)>,
) -> Option<String> {
    let mut lines = String::new();
    for (name, text) in members {
        let Some(text) = text else {
            continue;
        };
        if !lines.is_empty() {
            lines.push('\n');
        }
        let _ = write!(lines, "{name}: {text}");
    }
    (!lines.is_empty()).then_some(lines)
}

/// The `$defs` word of a struct written `name`: its name, and a struct that takes type
/// parameters with each `[`, `, `, `]` and `?` of its types as `_`, `Box_list_int` for
/// `Box[list[int]]`, since the agent CLIs read a `$defs` key as a plain word (§5.8).
pub(crate) fn def_word(name: &str) -> String {
    let word: String = name
        .replace(", ", "_")
        .chars()
        .map(|c| {
            if matches!(c, '[' | ']' | ' ' | '?') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let mut word = word.trim_end_matches('_').to_owned();
    while word.contains("__") {
        word = word.replace("__", "_");
    }
    word
}

/// The `$defs` key of the next type whose word is `word`: the word, with `_2`, `_3`…
/// after it while `taken` says a struct or enum already has that key.
pub(crate) fn free_def(word: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut key = word.to_owned();
    let mut n = 1;
    while taken(&key) {
        n += 1;
        key = format!("{word}_{n}");
    }
    key
}

/// Gives `schema` the description `text`, ahead of the one it has, an enum's or an
/// alias's, with a blank line between them.
fn describe(schema: &mut Json, text: &str) {
    let description = match schema.get("description").and_then(Json::as_str) {
        Some(own) => format!("{text}\n\n{own}"),
        None => text.to_owned(),
    };
    schema["description"] = Json::String(description);
}

/// The object a list of `{"key": …, "value": …}` pairs `json` writes, or `None` when it
/// is not one.
fn pairs(json: &Json) -> Option<Map<String, Json>> {
    let Json::Array(items) = json else {
        return None;
    };
    items
        .iter()
        .map(|item| {
            let pair = item.as_object().filter(|pair| pair.len() == 2)?;
            let key = pair.get("key")?.as_str()?;
            Some((key.to_owned(), pair.get("value")?.clone()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Report :: struct { level: Level, files: list[Bad_File], tree: Tree? }` with
    /// `Bad_File :: struct { path: str, lines: map[str, int], score: float, ok: bool }` and
    /// `Tree :: struct { name: str, kids: list[Tree] }`: every position there is.
    fn report() -> ReplyShape {
        let levels = Shape::Enum {
            members: vec!["low".into(), "high".into()],
            description: None,
        };
        ReplyShape {
            shown: "Report".into(),
            root: Shape::Struct(0),
            structs: vec![
                ReplyStruct {
                    name: "Report".into(),
                    def: "Report".into(),
                    fields: vec![
                        field("level", levels),
                        field("files", Shape::List(Box::new(Shape::Struct(1)))),
                        field("tree", Shape::Optional(Box::new(Shape::Struct(2)))),
                    ],
                    description: None,
                },
                ReplyStruct {
                    name: "Bad_File".into(),
                    def: "Bad_File".into(),
                    fields: vec![
                        field("path", Shape::String),
                        field(
                            "lines",
                            Shape::Map(Box::new(Shape::String), Box::new(Shape::Int)),
                        ),
                        field("score", Shape::Float),
                        field("ok", Shape::Bool),
                    ],
                    description: None,
                },
                ReplyStruct {
                    name: "Tree".into(),
                    def: "Tree".into(),
                    fields: vec![
                        field("name", Shape::String),
                        field("kids", Shape::List(Box::new(Shape::Struct(2)))),
                    ],
                    description: None,
                },
            ],
            enums: Vec::new(),
        }
    }

    fn field(name: &str, shape: Shape) -> ShapeField {
        ShapeField {
            name: name.into(),
            shape,
            description: None,
        }
    }

    /// The shape each `ask a[T](…)` among the top-level statements of proc `name`'s body
    /// names for its reply, in order: an agent takes no reply type, so a call's brackets are
    /// where a shape is read from.
    fn asked(config: &crate::model::Config, name: &str) -> Vec<ReplyShape> {
        use crate::ir::{Expr, SendReply, StmtKind};

        let proc = config
            .workflows
            .iter()
            .find(|w| w.name == name)
            .unwrap_or_else(|| panic!("a proc {name}"));
        proc.code
            .body
            .stmts
            .iter()
            .filter_map(|stmt| match &stmt.kind {
                StmtKind::Let { value, .. } | StmtKind::Discard(value) => match value {
                    Expr::Send {
                        reply: SendReply::Typed(shape),
                        ..
                    } => Some(ReplyShape::clone(shape)),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    fn strict_object(properties: &Json, required: &[&str]) -> Json {
        json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        })
    }

    fn defs(lines: &Json) -> Json {
        json!({
            "Report": strict_object(
                &json!({
                    "level": {"type": "string", "enum": ["low", "high"]},
                    "files": {"type": "array", "items": {"$ref": "#/$defs/Bad_File"}},
                    "tree": {"anyOf": [{"$ref": "#/$defs/Tree"}, {"type": "null"}]},
                }),
                &["level", "files", "tree"],
            ),
            "Bad_File": strict_object(
                &json!({
                    "path": {"type": "string"},
                    "lines": lines,
                    "score": {"type": "number"},
                    "ok": {"type": "boolean"},
                }),
                &["path", "lines", "score", "ok"],
            ),
            "Tree": strict_object(
                &json!({
                    "name": {"type": "string"},
                    "kids": {"type": "array", "items": {"$ref": "#/$defs/Tree"}},
                }),
                &["name", "kids"],
            ),
        })
    }

    #[test]
    fn the_open_schema_writes_a_map_as_an_object_of_its_values() {
        let mut want = strict_object(&json!({"value": {"$ref": "#/$defs/Report"}}), &["value"]);
        want["$defs"] =
            defs(&json!({"type": "object", "additionalProperties": {"type": "integer"}}));
        assert_eq!(report().schema(SchemaForm::Open), want, "open schema");
    }

    #[test]
    fn the_strict_schema_writes_a_map_as_key_value_pairs() {
        let pair = strict_object(
            &json!({"key": {"type": "string"}, "value": {"type": "integer"}}),
            &["key", "value"],
        );
        let mut want = strict_object(&json!({"value": {"$ref": "#/$defs/Report"}}), &["value"]);
        want["$defs"] = defs(&json!({"type": "array", "items": pair}));
        assert_eq!(report().schema(SchemaForm::Strict), want, "strict schema");
    }

    #[test]
    fn a_map_keyed_by_an_enum_names_its_members_as_its_keys() {
        // An enum key's members bound the keys in both forms; a `str` key bounds none, so
        // its map is written as any other object of its values.
        let src = r#"import "ai:claude"

/// Where a build ships — 出荷先.
Target :: enum { Staging, Production }

counter :: agent(claude) {
  timeout 5m
}

go :: proc() {
  _ = ask counter[map[Target, int]]("count")
  _ = ask counter[map[str, int]]("tally")
}
"#;
        let config = crate::testload::config(&[("daemon.afk", src)]);
        let replies = asked(&config, "go");
        let reply = |name: &str| match (name, replies.as_slice()) {
            ("counter", [counter, _]) => counter.clone(),
            ("tally", [_, tally]) => tally.clone(),
            _ => panic!("{name}'s reply shape"),
        };
        let target = json!({
            "type": "string",
            "enum": ["Staging", "Production"],
            "description": "Where a build ships — 出荷先.",
        });
        let value = |schema: Json| strict_object(&json!({ "value": schema }), &["value"]);
        let counter = reply("counter");
        assert_eq!(counter.shown, "map[Target, int]");
        assert_eq!(
            counter.schema(SchemaForm::Open),
            value(json!({
                "type": "object",
                "additionalProperties": {"type": "integer"},
                "propertyNames": target,
            })),
            "open schema"
        );
        let pair = strict_object(
            &json!({"key": target, "value": {"type": "integer"}}),
            &["key", "value"],
        );
        assert_eq!(
            counter.schema(SchemaForm::Strict),
            value(json!({"type": "array", "items": pair})),
            "strict schema"
        );
        let tally = reply("tally");
        assert_eq!(
            tally.schema(SchemaForm::Open),
            value(json!({"type": "object", "additionalProperties": {"type": "integer"}})),
            "a str key bounds no property name"
        );
        // A reply in the strict form folds back keyed by the members' names.
        let mut written = json!({"value": [{"key": "Staging", "value": 2}]});
        counter.unpair(&mut written);
        assert_eq!(written, json!({"value": {"Staging": 2}}), "pairs folded");
    }

    #[test]
    fn the_schema_carries_the_descriptions_doc_comments_write() {
        // `///` lines describe a struct, an enum and a field, in both forms; a `//`
        // comment describes nothing. A field of a described enum's type carries both
        // texts, a field's beside a `$ref` or around an optional, list or map its own.
        let src = "import \"ai:claude\"

/// A file the review found wrong — パス, ünï and all.
///   Each one is reported once.
Bad_File :: struct {
  /// The path, from the repo root.
  path: str,
  /// How bad it is.
  level: Level,
  /// Every level it was seen at.
  seen: list[Level],
  /// Who owns the file.
  owner: Owner,
  /// Who reviewed it, if anyone did.
  reviewer: Owner?,
  /// Line counts by author.
  lines: map[str, int],
  // Why it is wrong.
  reason: str,
}

/// How bad a finding is.
Level :: enum { Low, High }

// A person.
Owner :: struct { name: str }

finder :: agent(claude) {
  timeout 5m
}

go :: proc() {
  _ = ask finder[list[Bad_File]](\"find\")
}
";
        let config = crate::testload::config(&[("daemon.afk", src)]);
        let replies = asked(&config, "go");
        let [reply] = replies.as_slice() else {
            panic!("finder's reply shape: {replies:?}");
        };
        let level = json!({
            "type": "string",
            "enum": ["Low", "High"],
            "description": "How bad a finding is.",
        });
        let bad_file = |lines: Json| {
            let mut def = strict_object(
                &json!({
                    "path": {"type": "string", "description": "The path, from the repo root."},
                    "level": {
                        "type": "string",
                        "enum": ["Low", "High"],
                        "description": "How bad it is.\n\nHow bad a finding is.",
                    },
                    "seen": {
                        "type": "array",
                        "items": level,
                        "description": "Every level it was seen at.",
                    },
                    "owner": {"$ref": "#/$defs/Owner", "description": "Who owns the file."},
                    "reviewer": {
                        "anyOf": [{"$ref": "#/$defs/Owner"}, {"type": "null"}],
                        "description": "Who reviewed it, if anyone did.",
                    },
                    "lines": lines,
                    "reason": {"type": "string"},
                }),
                &[
                    "path", "level", "seen", "owner", "reviewer", "lines", "reason",
                ],
            );
            def["description"] = json!(
                "A file the review found wrong — パス, ünï and all.\n  Each one is reported once."
            );
            def
        };
        let want = |lines: Json| {
            let mut want = strict_object(
                &json!({"value": {"type": "array", "items": {"$ref": "#/$defs/Bad_File"}}}),
                &["value"],
            );
            want["$defs"] = json!({
                "Bad_File": bad_file(lines),
                "Owner": strict_object(&json!({"name": {"type": "string"}}), &["name"]),
            });
            want
        };
        let open = json!({
            "type": "object",
            "additionalProperties": {"type": "integer"},
            "description": "Line counts by author.",
        });
        assert_eq!(reply.schema(SchemaForm::Open), want(open), "open schema");
        let pair = strict_object(
            &json!({"key": {"type": "string"}, "value": {"type": "integer"}}),
            &["key", "value"],
        );
        let strict = json!({
            "type": "array",
            "items": pair,
            "description": "Line counts by author.",
        });
        assert_eq!(
            reply.schema(SchemaForm::Strict),
            want(strict),
            "strict schema"
        );
    }

    #[test]
    fn an_alias_carries_its_description_where_it_is_used() {
        // `///` lines describe an alias (§5.12), and each position written as the alias
        // carries them: a call's `[T]`, a field, a list's item, under `?`, and an alias of
        // a described enum or of a map. A field's text comes first, then the alias's, then
        // the enum's. An alias with no `///` lines adds nothing, and an alias of an alias
        // carries both texts, the outer one first.
        let src = "import \"ai:claude\"

/// Files the review found wrong — パス, ünï and all.
Findings :: list[Bad_File]

/// A person's name, as written: 山田 太郎.
Person_Name :: str

/// The person who signs off.
Signer :: Person_Name

/// How sure the reviewer is.
Sureness :: Level

/// How sure a finding is.
Level :: enum { Low, High }

/// Line counts by author.
Counts :: map[str, int]

Path :: str

Bad_File :: struct {
  path: Path,
  /// Who owns it.
  owner: Person_Name,
  seen_by: list[Person_Name],
  signer: Signer,
  sure: Sureness,
  /// How sure a second reviewer is, if one looked.
  second: Sureness?,
  lines: Counts,
}

finder :: agent(claude) {
  timeout 5m
}

go :: proc() {
  _ = ask finder[Findings](\"find\")
}
";
        let config = crate::testload::config(&[("daemon.afk", src)]);
        let replies = asked(&config, "go");
        let [reply] = replies.as_slice() else {
            panic!("finder's reply shape: {replies:?}");
        };
        let name =
            json!({"type": "string", "description": "A person's name, as written: 山田 太郎."});
        let sure = json!({
            "type": "string",
            "enum": ["Low", "High"],
            "description": "How sure the reviewer is.\n\nHow sure a finding is.",
        });
        let want = |lines: Json| {
            let mut want = strict_object(
                &json!({"value": {
                    "type": "array",
                    "items": {"$ref": "#/$defs/Bad_File"},
                    "description": "Files the review found wrong — パス, ünï and all.",
                }}),
                &["value"],
            );
            want["$defs"] = json!({"Bad_File": strict_object(
                &json!({
                    "path": {"type": "string"},
                    "owner": {
                        "type": "string",
                        "description": "Who owns it.\n\nA person's name, as written: 山田 太郎.",
                    },
                    "seen_by": {"type": "array", "items": name},
                    "signer": {
                        "type": "string",
                        "description":
                            "The person who signs off.\n\nA person's name, as written: 山田 太郎.",
                    },
                    "sure": sure,
                    "second": {
                        "anyOf": [sure, {"type": "null"}],
                        "description": "How sure a second reviewer is, if one looked.",
                    },
                    "lines": lines,
                }),
                &["path", "owner", "seen_by", "signer", "sure", "second", "lines"],
            )});
            want
        };
        let open = json!({
            "type": "object",
            "additionalProperties": {"type": "integer"},
            "description": "Line counts by author.",
        });
        assert_eq!(reply.schema(SchemaForm::Open), want(open), "open schema");
        let pair = strict_object(
            &json!({"key": {"type": "string"}, "value": {"type": "integer"}}),
            &["key", "value"],
        );
        let strict = json!({
            "type": "array",
            "items": pair,
            "description": "Line counts by author.",
        });
        assert_eq!(
            reply.schema(SchemaForm::Strict),
            want(strict),
            "strict schema"
        );
        // A strict reply's pairs fold back under the alias's description.
        let mut answer = json!({"value": [{
            "path": "src/main.rs",
            "owner": "山田 太郎",
            "seen_by": [],
            "signer": "Ana",
            "sure": "High",
            "second": null,
            "lines": [{"key": "山田 太郎", "value": 12}],
        }]});
        reply.unpair(&mut answer);
        assert_eq!(
            answer["value"][0]["lines"],
            json!({"山田 太郎": 12}),
            "the pairs under an alias of a map fold into an object"
        );
    }

    #[test]
    fn an_alias_with_type_parameters_carries_its_description_written_with_its_types() {
        // A `///` line on an alias that takes type parameters (§5.12) describes each
        // position written as the alias with its types, a call's `[T]` and a field, as it
        // does one written as an alias that takes none.
        let src = "import \"ai:claude\"

/// Names, each once — 名前.
Labels[T] :: list[T]

Finding :: struct { tags: Labels[str] }

finder :: agent(claude) {
  timeout 5m
}

go :: proc() {
  _ = ask finder[Labels[Finding]](\"find\")
}
";
        let config = crate::testload::config(&[("daemon.afk", src)]);
        let replies = asked(&config, "go");
        let [reply] = replies.as_slice() else {
            panic!("finder's reply shape: {replies:?}");
        };
        let text = "Names, each once — 名前.";
        let described = |items: Json| json!({"type": "array", "items": items, "description": text});
        let mut want = strict_object(
            &json!({"value": described(json!({"$ref": "#/$defs/Finding"}))}),
            &["value"],
        );
        want["$defs"] = json!({
            "Finding": strict_object(
                &json!({"tags": described(json!({"type": "string"}))}),
                &["tags"],
            ),
        });
        assert_eq!(reply.schema(SchemaForm::Open), want);
    }

    #[test]
    fn an_enum_carrying_values_is_an_any_of_its_members() {
        // Members that carry nothing are one string case, each that carries values an
        // object of its one key: one value as its own schema, several keyed by position.
        // The enum's description is on its `$defs` entry, a member's on its case, and the
        // plain members' as `name: text` lines on theirs.
        let src = "import \"ai:claude\"

/// What the reviewer decided.
Verdict :: enum {
  Approve,
  /// It goes in once these change, one line each.
  Change(list[str]),
  /// It can never go in, and why.
  Reject(str),
}

Ran :: struct { sha: str, took: int }

/// Where an issue's build stands — 日本 ✓.
Build :: enum {
  /// It waits for a lane.
  ///   Nothing has run.
  Queued,
  /// It builds, on the lane it was given.
  Running(int),
  /// The gate said no: why, and the exit code.
  Failed(str, int),
  Done(Ran),
}

reviewer :: agent(claude) { model \"sonnet\" }
builder :: agent(claude) { model \"sonnet\" }

review :: proc(diff: str) -> int {
  verdict := ok(ask reviewer[Verdict](\"Review this diff:\\n#{diff}\")) ?? fail(\"no verdict\")
  match verdict {
    Approve => 0
    Change(items) => len(items)
    Reject(why) => fail(\"rejected: #{why}\")
  }
}

go :: proc() {
  _ = ask reviewer[Verdict](\"verdict\")
  _ = ask builder[Build](\"build\")
}
";
        let config = crate::testload::config(&[("daemon.afk", src)]);
        let replies = asked(&config, "go");
        let reply = |name: &str| match (name, replies.as_slice()) {
            ("reviewer", [reviewer, _]) => reviewer.clone(),
            ("builder", [_, builder]) => builder.clone(),
            _ => panic!("{name}'s reply shape"),
        };
        let with_defs = |root: &str, defs: Json| {
            let mut want = strict_object(
                &json!({"value": {"$ref": format!("#/$defs/{root}")}}),
                &["value"],
            );
            want["$defs"] = defs;
            want
        };
        let described = |mut case: Json, text: &str| {
            case["description"] = json!(text);
            case
        };
        let verdict = with_defs(
            "Verdict",
            json!({"Verdict": {
                "anyOf": [
                    {"type": "string", "enum": ["Approve"]},
                    described(
                        strict_object(
                            &json!({"Change": {"type": "array", "items": {"type": "string"}}}),
                            &["Change"],
                        ),
                        "It goes in once these change, one line each.",
                    ),
                    described(
                        strict_object(&json!({"Reject": {"type": "string"}}), &["Reject"]),
                        "It can never go in, and why.",
                    ),
                ],
                "description": "What the reviewer decided.",
            }}),
        );
        let build = with_defs(
            "Build",
            json!({
                "Build": {
                    "anyOf": [
                        {
                            "type": "string",
                            "enum": ["Queued"],
                            "description": "Queued: It waits for a lane.\n  Nothing has run.",
                        },
                        described(
                            strict_object(&json!({"Running": {"type": "integer"}}), &["Running"]),
                            "It builds, on the lane it was given.",
                        ),
                        described(
                            strict_object(
                                &json!({"Failed": strict_object(
                                    &json!({"0": {"type": "string"}, "1": {"type": "integer"}}),
                                    &["0", "1"],
                                )}),
                                &["Failed"],
                            ),
                            "The gate said no: why, and the exit code.",
                        ),
                        strict_object(&json!({"Done": {"$ref": "#/$defs/Ran"}}), &["Done"]),
                    ],
                    "description": "Where an issue's build stands — 日本 ✓.",
                },
                "Ran": strict_object(
                    &json!({"sha": {"type": "string"}, "took": {"type": "integer"}}),
                    &["sha", "took"],
                ),
            }),
        );
        for form in [SchemaForm::Open, SchemaForm::Strict] {
            assert_eq!(reply("reviewer").schema(form), verdict, "Verdict, {form:?}");
            assert_eq!(reply("builder").schema(form), build, "Build, {form:?}");
        }
    }

    #[test]
    fn a_plain_enums_member_descriptions_follow_its_own() {
        let src = "import \"ai:claude\"

/// How bad a finding is.
Level :: enum {
  /// It can wait.
  Low,
  High,
}

Mood :: enum {
  Glad,
  /// Nothing went right.
  Sad,
  /// It could go either way.
  Meh,
}

asker :: agent(claude)

go :: proc() {
  _ = ask asker[Level](\"level\")
  _ = ask asker[Mood](\"mood\")
}
";
        let config = crate::testload::config(&[("daemon.afk", src)]);
        let replies = asked(&config, "go");
        let value = |name: &str| {
            let reply = match (name, replies.as_slice()) {
                ("leveler", [leveler, _]) => leveler,
                ("mooder", [_, mooder]) => mooder,
                _ => panic!("{name}'s reply shape"),
            };
            reply.schema(SchemaForm::Open)["properties"]["value"].clone()
        };
        assert_eq!(
            value("leveler"),
            json!({
                "type": "string",
                "enum": ["Low", "High"],
                "description": "How bad a finding is.\n\nLow: It can wait.",
            }),
            "the enum's text, then its members'"
        );
        assert_eq!(
            value("mooder"),
            json!({
                "type": "string",
                "enum": ["Glad", "Sad", "Meh"],
                "description": "Sad: Nothing went right.\nMeh: It could go either way.",
            }),
            "the members' text alone"
        );
    }

    /// The description a std enum `ty` of the package at `path` is given, built from the doc
    /// tables: its own text, then a blank line and a line per value when it has any.
    fn std_text(path: &str, ty: &str) -> String {
        let package = crate::collection::package(path, crate::agent::fixture()).expect("a package");
        let doc = package
            .type_docs()
            .into_iter()
            .find(|doc| doc.name == ty)
            .expect("a type");
        let lines: Vec<String> = doc
            .values
            .iter()
            .map(|value| format!("{}: {}", value.name, value.description))
            .collect();
        if lines.is_empty() {
            doc.description.to_owned()
        } else {
            format!("{}\n\n{}", doc.description, lines.join("\n"))
        }
    }

    #[test]
    fn a_std_enums_descriptions_are_its_packages() {
        let src = "import \"afkd\"
import \"ai:claude\"
import \"std:time\"

asker :: agent(claude)

go :: proc() {
  _ = ask asker[time.Weekday](\"day\")
  _ = ask asker[afkd.Priority](\"level\")
  _ = ask asker[claude.Effort](\"effort\")
  _ = ask asker[map[time.Weekday, int]](\"by day\")
}
";
        let config = crate::testload::config(&[("daemon.afk", src)]);
        let replies = asked(&config, "go");
        let value = |name: &str| {
            let reply = match (name, replies.as_slice()) {
                ("dayer", [dayer, ..]) => dayer,
                ("leveler", [_, leveler, ..]) => leveler,
                ("effort", [_, _, effort, _]) => effort,
                ("by_day", [.., by_day]) => by_day,
                _ => panic!("{name}'s reply shape"),
            };
            reply.schema(SchemaForm::Open)["properties"]["value"].clone()
        };
        let weekday = std_text("std:time", "Weekday");
        assert!(weekday.starts_with("A day of the week") && weekday.contains("\nFri: Friday."));
        assert_eq!(
            value("dayer"),
            json!({
                "type": "string",
                "enum": ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"],
                "description": weekday,
            })
        );
        let priority = std_text("afkd", "Priority");
        assert_eq!(
            value("leveler"),
            json!({
                "type": "string",
                "enum": ["Low", "Normal", "High"],
                "description": priority,
            })
        );
        let effort = value("effort");
        assert_eq!(
            effort["description"],
            json!(std_text("ai:claude", "Effort")),
            "the kind's text only: its words are the manifest's"
        );
        assert!(!effort["description"].as_str().unwrap_or("").contains('\n'));
        let by_day = value("by_day").to_string();
        assert!(
            by_day.contains(&json!(weekday).to_string()),
            "a map keyed by the enum carries its text: {by_day}"
        );
    }

    #[test]
    fn an_enum_that_carries_itself_refers_to_its_own_def() {
        let src = "import \"ai:codex\"

Expr :: enum { Lit(int), Add(list[Expr]), Neg(Expr?, str) }

parser :: agent(codex)

go :: proc() {
  _ = ask parser[map[str, Expr]](\"parse\")
}
";
        let config = crate::testload::config(&[("daemon.afk", src)]);
        let replies = asked(&config, "go");
        let [reply] = replies.as_slice() else {
            panic!("parser's reply shape: {replies:?}");
        };
        let expr = json!({"$ref": "#/$defs/Expr"});
        let mut want = strict_object(
            &json!({"value": {"type": "object", "additionalProperties": expr}}),
            &["value"],
        );
        want["$defs"] = json!({"Expr": {"anyOf": [
            strict_object(&json!({"Lit": {"type": "integer"}}), &["Lit"]),
            strict_object(&json!({"Add": {"type": "array", "items": expr}}), &["Add"]),
            strict_object(
                &json!({"Neg": strict_object(
                    &json!({"0": {"anyOf": [expr, {"type": "null"}]}, "1": {"type": "string"}}),
                    &["0", "1"],
                )}),
                &["Neg"],
            ),
        ]}});
        assert_eq!(
            reply.schema(SchemaForm::Open),
            want,
            "one $defs entry, referred to"
        );
    }

    #[test]
    fn unpair_folds_the_pairs_inside_a_members_values() {
        // `Found :: enum { None, Lines(map[str, int]), Pair(string, map[str, int]) }`.
        let ints = || Shape::Map(Box::new(Shape::String), Box::new(Shape::Int));
        let member = |name: &str, values| ShapeMember {
            name: name.into(),
            values,
            description: None,
        };
        let shape = ReplyShape {
            shown: "list[Found]".into(),
            root: Shape::List(Box::new(Shape::Tagged(0))),
            structs: Vec::new(),
            enums: vec![ReplyEnum {
                name: "Found".into(),
                def: "Found".into(),
                members: vec![
                    member("None", Vec::new()),
                    member("Lines", vec![ints()]),
                    member("Pair", vec![Shape::String, ints()]),
                ],
                description: None,
            }],
        };
        let mut reply = json!({"value": [
            "None",
            {"Lines": [{"key": "日本", "value": 7}]},
            {"Pair": {"0": "a", "1": [{"key": "ünï", "value": 1}]}},
            {"None": [{"key": "a", "value": 1}]},
            {"Lines": [], "Pair": []},
        ]});
        shape.unpair(&mut reply);
        let want = json!({"value": [
            "None",
            {"Lines": {"日本": 7}},
            {"Pair": {"0": "a", "1": {"ünï": 1}}},
            {"None": [{"key": "a", "value": 1}]},
            {"Lines": [], "Pair": []},
        ]});
        assert_eq!(
            reply, want,
            "pairs folded inside the members that carry a map"
        );
    }

    #[test]
    fn a_shape_without_structs_has_no_defs() {
        let shape = ReplyShape {
            shown: "map[str, str?]".into(),
            root: Shape::Map(
                Box::new(Shape::String),
                Box::new(Shape::Optional(Box::new(Shape::String))),
            ),
            structs: Vec::new(),
            enums: Vec::new(),
        };
        let want = strict_object(
            &json!({"value": {
                "type": "object",
                "additionalProperties": {"anyOf": [{"type": "string"}, {"type": "null"}]},
            }}),
            &["value"],
        );
        assert_eq!(shape.schema(SchemaForm::Open), want, "no $defs");
    }

    #[test]
    fn unpair_folds_the_strict_form_into_the_open_one() {
        let mut reply = json!({"value": {
            "level": "high",
            "files": [
                {"path": "src/日本.rs", "lines": [{"key": "ünï", "value": 3}, {"key": "日本", "value": 7}],
                 "score": 0.5, "ok": false},
                {"path": "b", "lines": [], "score": 1, "ok": true},
            ],
            "tree": null,
        }});
        report().unpair(&mut reply);
        let want = json!({"value": {
            "level": "high",
            "files": [
                {"path": "src/日本.rs", "lines": {"ünï": 3, "日本": 7}, "score": 0.5, "ok": false},
                {"path": "b", "lines": {}, "score": 1, "ok": true},
            ],
            "tree": null,
        }});
        assert_eq!(reply, want, "pairs folded into objects");
    }

    #[test]
    fn unpair_leaves_what_is_not_the_strict_form_for_the_decode() {
        let shape = ReplyShape {
            shown: "list[map[str, int]]".into(),
            root: Shape::List(Box::new(Shape::Map(
                Box::new(Shape::String),
                Box::new(Shape::Int),
            ))),
            structs: Vec::new(),
            enums: Vec::new(),
        };
        let written = json!({"value": [
            [{"key": "a", "value": 1, "extra": 2}],
            [{"key": 3, "value": 1}],
            [1, 2],
            {"a": 1},
            "text",
        ]});
        let mut reply = written.clone();
        shape.unpair(&mut reply);
        assert_eq!(reply, written, "nothing folded");
        let mut bare = json!([{"key": "a", "value": 1}]);
        shape.unpair(&mut bare);
        assert_eq!(
            bare,
            json!([{"key": "a", "value": 1}]),
            "no wrapper, nothing folded"
        );
    }
}
