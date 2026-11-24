//! What `inspect` writes of a value (§3.8): [`Value`]'s v2 source form on one line, with two
//! changes. A member that carries no values is written `.name`, and a struct the
//! configuration declares lists its fields in declaration order, under the name the test's
//! package writes it: bare in its own package, `pkg.Name` in any other.
//!
//! A member that carries no values is a [`Value::Str`] at load (§5.2), so the value alone does
//! not say it is one: the writer walks the value alongside the shape of its type, which the
//! checker typed the call's argument with.

use std::fmt::Write as _;

use super::super::{Entries, Value};
use crate::diag::Span;
use crate::inspected::{Look, Node};
use crate::lexer::is_identifier;
use crate::package::FileId;
use crate::parser::{ERR_MEMBER, OK_MEMBER};
use crate::resolve::Resolver;

impl Resolver<'_, '_> {
    /// `value` as the `inspect` call at `site` writes it, for a test of the package
    /// [`Self::in_test`] names.
    pub(super) fn inspect_text(&self, value: &Value, site: (FileId, Span)) -> String {
        let mut out = String::new();
        self.write_inspected(value, self.inspected.at(site), &mut out);
        out
    }

    /// Writes `value`, of the type `look` is the shape of, when it is known.
    fn write_inspected(&self, value: &Value, look: Option<Look<'_>>, out: &mut String) {
        let node = look.map(|look| look.node());
        // A `T?` is written as the `T` it holds, or `nil`.
        let (look, node) = match (look, node) {
            (Some(look), Some(Node::Optional(inner))) if *value != Value::Nil => {
                let inner = look.to(*inner);
                (Some(inner), Some(inner.node()))
            }
            _ => (look, node),
        };
        match (value, node) {
            (Value::Str(name), Some(Node::Member)) => {
                let _ = write!(out, ".{name}");
            }
            (Value::List(items), _) if items.is_empty() => out.push_str("[ ]"),
            (Value::List(items), _) => {
                let item = match (look, node) {
                    (Some(look), Some(Node::List(item))) => Some(look.to(*item)),
                    _ => None,
                };
                out.push_str("[ ");
                for (i, value) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    self.write_inspected(value, item, out);
                }
                out.push_str(" ]");
            }
            (Value::Map(entries), _) if entries.is_empty() => out.push_str("{ }"),
            (Value::Map(entries), _) => {
                let item = match (look, node) {
                    (Some(look), Some(Node::Map(item))) => Some(look.to(*item)),
                    _ => None,
                };
                self.write_fields(entries.iter().map(|(key, value)| (key, value, item)), out);
            }
            (Value::Struct { name, fields }, _) => {
                out.push_str(&self.written_name(name));
                if fields.is_empty() {
                    out.push_str("{ }");
                    return;
                }
                let shaped = match (look, node) {
                    (Some(look), Some(Node::Struct(list))) => Some((look, list)),
                    _ => None,
                };
                let field = |key: &String| {
                    let (look, list) = shaped?;
                    let (_, at) = list.iter().find(|(name, _)| name == key)?;
                    Some(look.to(*at))
                };
                let ordered = self.declared_order(name, fields);
                self.write_fields(
                    ordered
                        .into_iter()
                        .map(|(key, value)| (key, value, field(key))),
                    out,
                );
            }
            (Value::Error(fields), _) => {
                out.push_str("Error");
                if fields.is_empty() {
                    out.push_str("{ }");
                } else {
                    self.write_fields(fields.iter().map(|(key, value)| (key, value, None)), out);
                }
            }
            (Value::Member { name, values }, node) => {
                let _ = write!(out, ".{name}");
                if values.is_empty() {
                    return;
                }
                // A result's value is its `T` or its `E`; any other member's are not typed.
                let held = match (look, node, name.as_str()) {
                    (Some(look), Some(Node::Result(ok, _)), OK_MEMBER) => Some(look.to(*ok)),
                    (Some(look), Some(Node::Result(_, err)), ERR_MEMBER) => Some(look.to(*err)),
                    _ => None,
                };
                out.push('(');
                for (i, value) in values.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    self.write_inspected(value, held, out);
                }
                out.push(')');
            }
            (leaf, _) => {
                let _ = write!(out, "{leaf}");
            }
        }
    }

    /// `{ key: value, … }` of non-empty `fields`, each with the shape of its value, a key that
    /// is no identifier written as a string.
    fn write_fields<'v, 'l>(
        &self,
        fields: impl IntoIterator<Item = (&'v String, &'v Value, Option<Look<'l>>)>,
        out: &mut String,
    ) {
        out.push_str("{ ");
        for (i, (key, value, look)) in fields.into_iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            if is_identifier(key) {
                out.push_str(key);
            } else {
                let _ = write!(out, "{}", Value::Str(key.clone()));
            }
            out.push_str(": ");
            self.write_inspected(value, look, out);
        }
        out.push_str(" }");
    }

    /// The fields of the struct `identity` in the order its declaration lists them; in key
    /// order where no declaration is found whose fields are exactly these.
    fn declared_order<'v>(
        &self,
        identity: &str,
        fields: &'v Entries,
    ) -> Vec<(&'v String, &'v Value)> {
        let declared = self
            .struct_field_names(identity)
            .filter(|names| names.len() == fields.len());
        let ordered: Option<Vec<_>> = declared.and_then(|names| {
            names
                .iter()
                .map(|name| fields.iter().find(|(key, _)| *key == name))
                .collect()
        });
        ordered.unwrap_or_else(|| fields.iter().collect())
    }

    /// The name of the struct `identity`, as the test's package writes it: bare in the
    /// package that declares it, and `pkg.Name` in any other.
    fn written_name(&self, identity: &str) -> String {
        let own = self
            .in_test
            .and_then(|pkg| identity.strip_prefix(pkg)?.strip_prefix('.'));
        own.unwrap_or(identity).to_owned()
    }
}
