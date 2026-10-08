//! Run-time values (lang-v2 §5): what a local holds, how a load-time [`Value`]
//! becomes one, and how one is written into text.

use std::collections::BTreeMap;

use afkd_lang::ast::{BinaryOp, UnaryOp};
use afkd_lang::consts::{apply_binary, apply_unary, Instance, OpFault, ProcRef};
use afkd_lang::ir::DefRef;
use afkd_lang::{Float, Value};

/// A value at run time. `Clone` is the deep copy §5.6 asks for: reading a local
/// yields its own copy, so nothing is shared between names.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Val {
    Int(i64),
    Float(Float),
    Bool(bool),
    Str(String),
    /// Milliseconds.
    Duration(i64),
    List(Vec<Val>),
    /// In byte-wise key order.
    Map(BTreeMap<String, Val>),
    /// What `sh(...)`, a `$` command or `git.fetch` returned: a `core.Process_Result` (§5.4).
    Result(Box<CallResult>),
    /// A package's error (§5.4): what a fallible call other than a process returned
    /// when it failed; a call that worked gives `nil`.
    Error(Box<CallError>),
    /// What an agent send returned (§9.3).
    Reply(Box<Reply>),
    /// A tracker's claimed item (§13.8).
    Handle(Box<Handle>),
    /// A definition, by identity: `self`, a service, an agent.
    Def(DefRef),
    /// An instance of a schema (§5.11), fixed at load: copies are copies of one value.
    Instance(Box<Instance>),
    /// A conversation with an agent (§9.5): copies name the same one.
    Session(Box<Session>),
    /// A proc (§8.1), by identity: code, not data.
    Proc(String),
    /// What a proc with no `-> T` and `delete_key` return.
    Unit,
    /// `nil`: a `T?` that holds nothing (§5.7).
    Nil,
    /// A multi-value proc's return (§7.6), or a std call's value and error (§7.9): a
    /// strconv parse's, an `fs.read_file`'s (§14.2) or a `git.is_merged`'s (§14.5); only a
    /// destructuring or `_ =` takes one, and it is never stored.
    Values(Vec<Val>),
}

/// A `core.Process_Result` (§5.4), plus the message its failure fails the run with when
/// nothing uses it (§7.9).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CallResult {
    pub(crate) failure: String,
    pub(crate) ok: bool,
    pub(crate) code: i64,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) error: String,
    pub(crate) duration_ms: i64,
}

/// A package's error (§5.4): `fs.Error`, `daemon.Error`, `git.Error`, `strconv.Error` or a
/// plugin's `<leaf>.Error`, which the checker tells apart, plus the message it fails the run with when nothing
/// uses it (§7.9).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CallError {
    pub(crate) failure: String,
    /// Always `message`; `path` for an `fs.Error`, `service` for a `daemon.Error`.
    pub(crate) fields: BTreeMap<String, Val>,
}

impl CallError {
    /// An error whose `message` is `message`, failing the run with `failure` when unused.
    pub(crate) fn new(failure: String, message: String) -> Self {
        CallError {
            failure,
            fields: BTreeMap::from([("message".to_string(), Val::Str(message))]),
        }
    }

    /// This error with its type's other field `field` set to `value`.
    pub(crate) fn with(mut self, field: &str, value: String) -> Self {
        self.fields.insert(field.to_string(), Val::Str(value));
        self
    }
}

/// A reply of any kind (§9.3), plus the message its failure fails the run with when
/// nothing uses it (§7.9).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Reply {
    pub(crate) failure: String,
    pub(crate) ok: bool,
    pub(crate) text: String,
    pub(crate) duration_ms: i64,
    pub(crate) error: String,
    /// Formatted as v1's `@{run:cost}`: `$0.42`.
    pub(crate) cost: String,
    pub(crate) turns: i64,
    /// The conversation id; empty on a cold start.
    pub(crate) session: String,
    /// A plugin kind's fields beyond the core ones, as its manifest types them; empty
    /// for a compiled-in kind.
    pub(crate) fields: BTreeMap<String, Val>,
}

/// A conversation with an agent (§9.5), what `claude.session_open` returns. Two are
/// `==` when they name one conversation: the same agent and key.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Session {
    /// The agent's identity.
    pub(crate) agent: String,
    /// The conversation's key: the one `session_open` was given, or the run-scoped
    /// `<run>/session-<n>`.
    pub(crate) key: String,
}

/// A plugin's handle (§13.8): its `id` and `key`, and every field its type declares
/// beyond them, `None` the ones the plugin did not send, so a read can name who left
/// one out.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Handle {
    pub(crate) id: String,
    pub(crate) key: String,
    pub(crate) fields: BTreeMap<String, Option<Val>>,
    /// The plugin's install name, `@acme/kanban`.
    pub(crate) plugin: String,
    /// How a message names the item: `card` for a `Card`.
    pub(crate) noun: String,
}

impl Handle {
    /// What reading `field`, declared but not sent, fails the run with.
    pub(crate) fn unsent(&self, field: &str) -> String {
        format!("{} sent no {field} for this {}", self.plugin, self.noun)
    }
}

impl Val {
    /// The run-time form of `value`, known at load (§19.2).
    pub(crate) fn from_value(value: &Value) -> Val {
        match value {
            Value::Int(v) => Val::Int(*v),
            Value::Float(v) => Val::Float(*v),
            Value::Bool(v) => Val::Bool(*v),
            Value::Str(v) => Val::Str(v.clone()),
            Value::Duration(v) => Val::Duration(*v),
            Value::Nil => Val::Nil,
            Value::List(items) => Val::List(items.iter().map(Val::from_value).collect()),
            // A struct is a map at run time (§5.8): the checker keeps the two apart.
            Value::Map(entries)
            | Value::Struct {
                fields: entries, ..
            } => Val::Map(
                entries
                    .iter()
                    .map(|(k, v)| (k.clone(), Val::from_value(v)))
                    .collect(),
            ),
            Value::Instance(instance) => Val::Instance(instance.clone()),
            Value::Proc(ProcRef::Named(identity)) => Val::Proc(identity.clone()),
            // The IR builder names every local proc, so this never runs; a call through
            // it is an unknown proc.
            Value::Proc(ProcRef::Local(..)) => Val::Proc(String::new()),
        }
    }

    /// The load-time form of a value that holds only data, for the operators lang
    /// shares; `None` for a result, a reply, a definition, a session, a proc or nothing. A handle is the
    /// map of its `id`, its `key` and the fields its plugin sent.
    pub(crate) fn to_data(&self) -> Option<Value> {
        Some(match self {
            Val::Int(v) => Value::Int(*v),
            Val::Float(v) => Value::Float(*v),
            Val::Bool(v) => Value::Bool(*v),
            Val::Str(v) => Value::Str(v.clone()),
            Val::Duration(v) => Value::Duration(*v),
            Val::Nil => Value::Nil,
            Val::List(items) => Value::List(items.iter().map(Val::to_data).collect::<Option<_>>()?),
            Val::Map(entries) => Value::Map(
                entries
                    .iter()
                    .map(|(k, v)| Some((k.clone(), v.to_data()?)))
                    .collect::<Option<_>>()?,
            ),
            Val::Handle(handle) => {
                let mut entries = BTreeMap::from([
                    ("id".to_string(), Value::Str(handle.id.clone())),
                    ("key".to_string(), Value::Str(handle.key.clone())),
                ]);
                for (name, value) in &handle.fields {
                    if let Some(value) = value {
                        entries.insert(name.clone(), value.to_data()?);
                    }
                }
                Value::Map(entries)
            }
            Val::Instance(instance) => Value::Instance(instance.clone()),
            Val::Result(_)
            | Val::Error(_)
            | Val::Reply(_)
            | Val::Def(_)
            | Val::Session(_)
            | Val::Proc(_)
            | Val::Unit
            | Val::Values(_) => return None,
        })
    }

    /// The text `#{…}` inserts (§2.6): a string as is, an int in decimal, a float as
    /// its shortest round-trip decimal with a `.`, a bool as `true` or `false`, a
    /// duration in at most its two largest units.
    pub(crate) fn interp_text(&self) -> Result<String, String> {
        match self {
            Val::Int(_) | Val::Float(_) | Val::Bool(_) | Val::Str(_) | Val::Duration(_) => self
                .to_data()
                .and_then(|value| value.interp_text())
                .ok_or_else(|| format!("{} does not interpolate", self.describe())),
            _ => Err(format!("{} does not interpolate", self.describe())),
        }
    }

    /// How a message names the value's kind.
    pub(crate) fn describe(&self) -> &'static str {
        match self {
            Val::Int(_) => "an int",
            Val::Float(_) => "a float",
            Val::Bool(_) => "a bool",
            Val::Str(_) => "a string",
            Val::Duration(_) => "a duration",
            Val::List(_) => "a list",
            Val::Map(_) => "a map",
            // Not a type: every package's error is one value here, and so is every
            // kind's reply.
            Val::Result(_) => "a call's result",
            Val::Error(_) => "an error",
            Val::Reply(_) => "an agent's reply",
            Val::Handle(_) => "a handle",
            Val::Def(_) => "a definition",
            Val::Instance(_) => "an instance",
            Val::Session(_) => "a session",
            Val::Proc(_) => "a proc",
            Val::Unit => "nothing",
            Val::Nil => "nil",
            Val::Values(_) => "several values",
        }
    }
}

/// `op operand` at run time, through the operator the constant evaluator applies.
pub(crate) fn unary(op: UnaryOp, operand: &Val) -> Result<Val, String> {
    let data = operand.to_data();
    let applied = data.map(|value| apply_unary(op, value));
    settle(applied, || {
        format!(
            "operator {} does not apply to {}",
            op.as_str(),
            operand.describe()
        )
    })
}

/// `lhs op rhs` at run time, `&&`, `||` and `??` aside: through the operator the
/// constant evaluator applies when both sides are data, and by value for `==` and `!=`
/// over anything else (a definition, a result).
pub(crate) fn binary(op: BinaryOp, lhs: &Val, rhs: &Val) -> Result<Val, String> {
    let applied = match (lhs.to_data(), rhs.to_data()) {
        (Some(l), Some(r)) => Some(apply_binary(op, l, r)),
        _ => match (op, rhs) {
            (BinaryOp::Eq, _) => return Ok(Val::Bool(lhs == rhs)),
            (BinaryOp::Ne, _) => return Ok(Val::Bool(lhs != rhs)),
            _ => None,
        },
    };
    settle(applied, || {
        format!(
            "operator {} does not apply to {} and {}",
            op.as_str(),
            lhs.describe(),
            rhs.describe()
        )
    })
}

/// Whether an item of `items` equals `x` by `==` (§6.3), as `binary` applies it to data
/// and non-data values alike: `contains`'s answer (§6.7).
pub(crate) fn contains(items: &[Val], x: &Val) -> bool {
    items
        .iter()
        .any(|item| binary(BinaryOp::Eq, x, item) == Ok(Val::Bool(true)))
}

/// An operator's outcome as a value: its fault's own message, or `mismatch` for
/// operands of the wrong types, which the checker rules out.
fn settle(
    applied: Option<Result<Option<Value>, OpFault>>,
    mismatch: impl FnOnce() -> String,
) -> Result<Val, String> {
    match applied {
        Some(Ok(Some(value))) => Ok(Val::from_value(&value)),
        Some(Err(fault)) => Err(fault.message().to_string()),
        Some(Ok(None)) | None => Err(mismatch()),
    }
}

/// A cost as v1's `@{run:cost}` spells it: `$0.42`.
pub(super) fn dollars(cost: f64) -> String {
    format!("${cost:.2}")
}

/// `text` as exactly one `/bin/sh` word: single-quoted, each `'` written `'\''`
/// (§7.11). The empty string is `''`, still one word.
pub(crate) fn shell_quote(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('\'');
    for c in text.chars() {
        if c == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(c);
        }
    }
    quoted.push('\'');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_makes_one_word() {
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("a b;c"), "'a b;c'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote("$HOME `id` \\ 日本"), "'$HOME `id` \\ 日本'");
    }
}
