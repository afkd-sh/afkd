//! The shape of an agent's typed reply (lang-v2 §9.3): what `agent(kind) -> T` declares,
//! as the JSON a reply of it is, and the JSON schemas the agent's CLI is handed so it
//! answers in that shape. Vendor-blind: a provider picks the [`SchemaForm`] its CLI
//! takes, and the engine decodes every reply against the one shape.

use serde_json::{json, Map, Value as Json};

/// The key of the object a typed reply is: `{"value": …}`. A schema's root is an object
/// on both forms, so the type sits under this key, and a misfit's path starts with it.
pub const REPLY_KEY: &str = "value";

/// The type of an agent's reply as JSON data, with the structs it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyShape {
    /// The type as a message writes it: `list[Bad_File]`.
    pub shown: String,
    /// The reply's value.
    pub root: Shape,
    /// The structs the shape names, each once, recursive ones included; a
    /// [`Shape::Struct`] is an index into it.
    pub structs: Vec<ReplyStruct>,
}

/// One struct of a [`ReplyShape`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyStruct {
    /// Its name as a message writes it: `Bad_File`.
    pub name: String,
    /// Its name in the schema's `$defs`: its name, with `_2`, `_3`… after it when
    /// structs of two packages share one.
    pub def: String,
    /// Its fields, in declaration order, each required.
    pub fields: Vec<(String, Shape)>,
}

/// One position of a [`ReplyShape`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shape {
    /// `string`
    String,
    /// `int`: an integral number in 64 bits.
    Int,
    /// `float`: any number.
    Float,
    /// `bool`
    Bool,
    /// An enum: one of its members' names.
    Enum(Vec<String>),
    /// `list[T]`
    List(Box<Self>),
    /// `map[T]`
    Map(Box<Self>),
    /// `T?`: a `T`, or `null` or absent.
    Optional(Box<Self>),
    /// A struct, by its index in [`ReplyShape::structs`].
    Struct(usize),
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
    /// required and allows no other, and an optional as its type or `null`.
    #[must_use]
    pub fn schema(&self, form: SchemaForm) -> Json {
        let mut root = object(vec![(
            REPLY_KEY.to_owned(),
            self.position(&self.root, form),
        )]);
        if !self.structs.is_empty() {
            let defs: Map<String, Json> = self
                .structs
                .iter()
                .map(|s| {
                    let fields = s
                        .fields
                        .iter()
                        .map(|(name, shape)| (name.clone(), self.position(shape, form)))
                        .collect();
                    (s.def.clone(), object(fields))
                })
                .collect();
            root["$defs"] = Json::Object(defs);
        }
        root
    }

    fn position(&self, shape: &Shape, form: SchemaForm) -> Json {
        match shape {
            Shape::String => json!({"type": "string"}),
            Shape::Int => json!({"type": "integer"}),
            Shape::Float => json!({"type": "number"}),
            Shape::Bool => json!({"type": "boolean"}),
            Shape::Enum(members) => json!({"type": "string", "enum": members}),
            Shape::List(item) => json!({"type": "array", "items": self.position(item, form)}),
            Shape::Map(item) => match form {
                SchemaForm::Open => {
                    json!({"type": "object", "additionalProperties": self.position(item, form)})
                }
                SchemaForm::Strict => {
                    let pair = object(vec![
                        ("key".to_owned(), json!({"type": "string"})),
                        ("value".to_owned(), self.position(item, form)),
                    ]);
                    json!({"type": "array", "items": pair})
                }
            },
            Shape::Optional(inner) => {
                json!({"anyOf": [self.position(inner, form), {"type": "null"}]})
            }
            Shape::Struct(i) => json!({"$ref": format!("#/$defs/{}", self.structs[*i].def)}),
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
            (Shape::Map(item), json @ Json::Array(_)) => {
                let Some(mut map) = pairs(json) else {
                    return;
                };
                for json in map.values_mut() {
                    self.unpair_at(item, json, depth + 1);
                }
                *json = Json::Object(map);
            }
            (Shape::Map(item), Json::Object(map)) => {
                for json in map.values_mut() {
                    self.unpair_at(item, json, depth + 1);
                }
            }
            (Shape::Optional(inner), json) => self.unpair_at(inner, json, depth),
            (Shape::Struct(i), Json::Object(map)) => {
                for (name, shape) in &self.structs[*i].fields {
                    if let Some(json) = map.get_mut(name) {
                        self.unpair_at(shape, json, depth + 1);
                    }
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
    /// `Bad_File :: struct { path: string, lines: map[int], score: float, ok: bool }` and
    /// `Tree :: struct { name: string, kids: list[Tree] }`: every position there is.
    fn report() -> ReplyShape {
        let levels = Shape::Enum(vec!["low".into(), "high".into()]);
        ReplyShape {
            shown: "Report".into(),
            root: Shape::Struct(0),
            structs: vec![
                ReplyStruct {
                    name: "Report".into(),
                    def: "Report".into(),
                    fields: vec![
                        ("level".into(), levels),
                        ("files".into(), Shape::List(Box::new(Shape::Struct(1)))),
                        ("tree".into(), Shape::Optional(Box::new(Shape::Struct(2)))),
                    ],
                },
                ReplyStruct {
                    name: "Bad_File".into(),
                    def: "Bad_File".into(),
                    fields: vec![
                        ("path".into(), Shape::String),
                        ("lines".into(), Shape::Map(Box::new(Shape::Int))),
                        ("score".into(), Shape::Float),
                        ("ok".into(), Shape::Bool),
                    ],
                },
                ReplyStruct {
                    name: "Tree".into(),
                    def: "Tree".into(),
                    fields: vec![
                        ("name".into(), Shape::String),
                        ("kids".into(), Shape::List(Box::new(Shape::Struct(2)))),
                    ],
                },
            ],
        }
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
    fn a_shape_without_structs_has_no_defs() {
        let shape = ReplyShape {
            shown: "map[string?]".into(),
            root: Shape::Map(Box::new(Shape::Optional(Box::new(Shape::String)))),
            structs: Vec::new(),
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
            shown: "list[map[int]]".into(),
            root: Shape::List(Box::new(Shape::Map(Box::new(Shape::Int)))),
            structs: Vec::new(),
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
