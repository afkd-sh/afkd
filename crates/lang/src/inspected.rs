//! What the checker knows of the value each `inspect` is passed (§3.8): the shape of its type,
//! so the writer can tell a member from a string. A member that carries no values is a
//! [`Value::Str`](crate::Value::Str) at load (§5.2), and only the type says it is one.

use std::collections::HashMap;

use crate::diag::Span;
use crate::package::FileId;
use crate::types::Type;

/// The shape of a type, as far as writing a value of it goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Node {
    /// A type whose values are written as they are, or one that is not known.
    Plain,
    /// An enum: a `str` value is one of its members, written `.name`.
    Member,
    /// `T?`, its `T`.
    Optional(usize),
    /// `list[T]`, its `T`.
    List(usize),
    /// `map[K, V]`, its `V`.
    Map(usize),
    /// `result[T, E]`, its `T` and its `E`.
    Result(usize, usize),
    /// A struct, each field in declaration order.
    Struct(Vec<(String, usize)>),
}

/// The shape of the value each `inspect` call of a program is passed, by file and the call's
/// span. A type is a node once, and a node names the nodes it holds by their index, so a struct
/// that holds itself is a cycle and not an endless tree.
#[derive(Debug, Default, Clone)]
pub(crate) struct Inspected {
    calls: HashMap<(FileId, Span), usize>,
    nodes: Vec<Node>,
    /// The nodes built so far, by the type they are the shape of.
    seen: Vec<(Type, usize)>,
}

/// The fields of a struct type, in declaration order, each with its type.
pub(crate) type Fields<'f> = &'f dyn Fn(&Type) -> Option<Vec<(String, Type)>>;

impl Inspected {
    /// Notes that the call `site` is passed a value of `ty`, whose struct types' fields `fields`
    /// reads.
    pub(crate) fn record(&mut self, site: (FileId, Span), ty: &Type, fields: Fields<'_>) {
        let at = self.node(ty, fields);
        self.calls.insert(site, at);
    }

    fn node(&mut self, ty: &Type, fields: Fields<'_>) -> usize {
        if let Some((_, at)) = self.seen.iter().find(|(seen, _)| seen == ty) {
            return *at;
        }
        let at = self.nodes.len();
        self.nodes.push(Node::Plain);
        self.seen.push((ty.clone(), at));
        let node = match ty {
            Type::Enum(_) => Node::Member,
            Type::Optional(inner) => Node::Optional(self.node(inner, fields)),
            Type::List(item) => Node::List(self.node(item, fields)),
            Type::Map(_, value) => Node::Map(self.node(value, fields)),
            Type::Result(ok, err) => {
                let ok = self.node(ok, fields);
                Node::Result(ok, self.node(err, fields))
            }
            Type::Struct { .. } => match fields(ty) {
                Some(list) => Node::Struct(
                    list.iter()
                        .map(|(name, ty)| (name.clone(), self.node(ty, fields)))
                        .collect(),
                ),
                None => Node::Plain,
            },
            _ => Node::Plain,
        };
        self.nodes[at] = node;
        at
    }

    /// The shape of what the call `site` is passed, when the checker typed it.
    pub(crate) fn at(&self, site: (FileId, Span)) -> Option<Look<'_>> {
        let &at = self.calls.get(&site)?;
        Some(Look { all: self, at })
    }
}

/// One node of an [`Inspected`], to walk a value alongside.
#[derive(Clone, Copy)]
pub(crate) struct Look<'a> {
    all: &'a Inspected,
    at: usize,
}

impl<'a> Look<'a> {
    pub(crate) fn node(&self) -> &'a Node {
        &self.all.nodes[self.at]
    }

    /// The node at index `at`, which this one holds.
    pub(crate) fn to(&self, at: usize) -> Self {
        Self { all: self.all, at }
    }
}
