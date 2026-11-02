//! Run-time values (lang-v2 §5): what a local holds, how a load-time [`Value`]
//! becomes one, and how one is written into text.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::time::Instant;

use afkd_lang::ast::{BinaryOp, UnaryOp};
use afkd_lang::consts::{apply_binary, apply_unary, Instance, OpFault, ProcRef};
use afkd_lang::ir::DefRef;
use afkd_lang::{Entries, Float, Value};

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
    List(Vec<Self>),
    /// In byte-wise key order.
    Map(BTreeMap<String, Self>),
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
    /// A reading of the clock (§14.8).
    Time(Box<Time>),
    /// A proc (§8.1), by identity: code, not data.
    Proc(String),
    /// What a proc with no `-> T` and `delete_key` return.
    Unit,
    /// `nil`: a `T?` that holds nothing (§5.7).
    Nil,
    /// A multi-value proc's return (§7.6), or a std call's value and error (§7.9): a
    /// strconv parse's, a json getter's (§14.10), an `fs.read_file`'s (§14.2) or a
    /// `git.is_merged`'s (§14.5); only a destructuring or `_ =` takes one, and it is never
    /// stored.
    Values(Vec<Self>),
}

/// A `core.Process_Result` (§5.4).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CallResult {
    pub(crate) code: i64,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    /// Why it failed, a `core.Process_Error`'s `message`; `None` when it worked.
    pub(crate) error: Option<String>,
    pub(crate) duration_ms: i64,
}

/// A package's error (§5.4): `fs.Error`, `daemon.Error`, `git.Error`, `strconv.Error`,
/// `json.Error`, a plugin's `<leaf>.Error`, or what a failed process's result, reply or
/// outcome carries, which the checker tells apart.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CallError {
    /// Always `message`; `path` for an `fs.Error` and a `json.Error`, `service` for a
    /// `daemon.Error`, `code` for a `core.Process_Error`.
    pub(crate) fields: BTreeMap<String, Val>,
}

impl CallError {
    /// An error whose `message` is `message`.
    pub(crate) fn new(message: String) -> Self {
        Self {
            fields: BTreeMap::from([("message".to_owned(), Val::Str(message))]),
        }
    }

    /// This error with its type's other field `field` set to `value`.
    pub(crate) fn with(mut self, field: &str, value: String) -> Self {
        self.fields.insert(field.to_owned(), Val::Str(value));
        self
    }

    /// This error with its `code` set to `code`: a `core.Process_Error`'s exit status.
    pub(crate) fn with_code(mut self, code: i64) -> Self {
        self.fields.insert("code".to_owned(), Val::Int(code));
        self
    }
}

/// A reply of any kind (§9.3).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Reply {
    /// The answer, as the agent's type: the text for an agent without `-> T`; `None`
    /// when the send failed.
    pub(crate) value: Option<Val>,
    pub(crate) duration_ms: i64,
    /// Why the send failed, its kind's error's `message`; `None` when it worked.
    pub(crate) error: Option<String>,
    /// The US dollars claude reported for the send, unrounded; `0.0` when unreported
    /// or failed.
    pub(crate) cost: Float,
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

/// A `time.Time` (§14.8): a wall reading, and a monotonic one when the time was read off
/// the clock by `time.now` or moved from such a time by `time.add`. `time.since` and the
/// comparisons read the monotonic one when it is there, so a change to the system clock
/// moves neither; the wall one is what `time.to_unix`, `time.format` and `#{…}` give.
#[derive(Debug, Clone)]
pub(crate) struct Time {
    /// The monotonic reading; `None` for a time `time.from_unix`, `time.today` or
    /// `time.parse` made.
    pub(crate) mono: Option<Instant>,
    /// Whole seconds since 1970-01-01 UTC.
    pub(crate) unix: i64,
    /// The wall reading as RFC 3339 in the daemon's zone, which `#{…}` inserts.
    pub(crate) text: String,
}

impl Time {
    /// How this time orders against `other`: by their monotonic readings when both hold
    /// one, else by their wall seconds.
    pub(crate) fn moment_cmp(&self, other: &Self) -> Ordering {
        match (self.mono, other.mono) {
            (Some(mine), Some(theirs)) => mine.cmp(&theirs),
            _ => self.unix.cmp(&other.unix),
        }
    }
}

/// Two times are `==` when they are one moment, as the order reads them, so a list's `==`
/// and `contains` agree with `<=` and `>=`.
impl PartialEq for Time {
    fn eq(&self, other: &Self) -> bool {
        self.moment_cmp(other).is_eq()
    }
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
    pub(crate) fn from_value(value: &Value) -> Self {
        match value {
            Value::Int(v) => Self::Int(*v),
            Value::Float(v) => Self::Float(*v),
            Value::Bool(v) => Self::Bool(*v),
            Value::Str(v) => Self::Str(v.clone()),
            Value::Duration(v) => Self::Duration(*v),
            Value::Nil => Self::Nil,
            Value::List(items) => Self::List(items.iter().map(Self::from_value).collect()),
            // A struct is a map at run time (§5.8): the checker keeps the two apart.
            Value::Map(entries)
            | Value::Struct {
                fields: entries, ..
            } => Self::Map(
                entries
                    .iter()
                    .map(|(k, v)| (k.clone(), Self::from_value(v)))
                    .collect(),
            ),
            Value::Instance(instance) => Self::Instance(instance.clone()),
            Value::Proc(ProcRef::Named(identity)) => Self::Proc(identity.clone()),
            // The IR builder names every local proc, so this never runs; a call through
            // it is an unknown proc.
            Value::Proc(ProcRef::Local(..)) => Self::Proc(String::new()),
        }
    }

    /// The load-time form of a value that holds only data, for the operators lang
    /// shares; `None` for a result, a reply, a definition, a session, a reading of the
    /// clock, a proc or nothing. A handle is the map of its `id`, its `key` and the fields
    /// its plugin sent.
    pub(crate) fn to_data(&self) -> Option<Value> {
        Some(match self {
            Self::Int(v) => Value::Int(*v),
            Self::Float(v) => Value::Float(*v),
            Self::Bool(v) => Value::Bool(*v),
            Self::Str(v) => Value::Str(v.clone()),
            Self::Duration(v) => Value::Duration(*v),
            Self::Nil => Value::Nil,
            Self::List(items) => {
                Value::List(items.iter().map(Self::to_data).collect::<Option<_>>()?)
            }
            Self::Map(entries) => Value::Map(
                entries
                    .iter()
                    .map(|(k, v)| Some((k.clone(), v.to_data()?)))
                    .collect::<Option<_>>()?,
            ),
            Self::Handle(handle) => {
                let mut entries = Entries::from([
                    ("id".to_owned(), Value::Str(handle.id.clone())),
                    ("key".to_owned(), Value::Str(handle.key.clone())),
                ]);
                for (name, value) in &handle.fields {
                    if let Some(value) = value {
                        entries.insert(name.clone(), value.to_data()?);
                    }
                }
                Value::Map(entries)
            }
            Self::Instance(instance) => Value::Instance(instance.clone()),
            Self::Result(_)
            | Self::Error(_)
            | Self::Reply(_)
            | Self::Def(_)
            | Self::Session(_)
            | Self::Time(_)
            | Self::Proc(_)
            | Self::Unit
            | Self::Values(_) => return None,
        })
    }

    /// The text `#{…}` inserts (§2.6): a string as is, an int in decimal, a float as
    /// its shortest round-trip decimal with a `.`, a bool as `true` or `false`, a
    /// duration in at most its two largest units, a reading of the clock as RFC 3339 in
    /// the daemon's zone with whole seconds.
    pub(crate) fn interp_text(&self) -> Result<String, String> {
        match self {
            Self::Time(time) => Ok(time.text.clone()),
            Self::Int(_) | Self::Float(_) | Self::Bool(_) | Self::Str(_) | Self::Duration(_) => {
                self.to_data()
                    .and_then(|value| value.interp_text())
                    .ok_or_else(|| format!("{} does not interpolate", self.describe()))
            }
            _ => Err(format!("{} does not interpolate", self.describe())),
        }
    }

    /// How a message names the value's kind.
    pub(crate) fn describe(&self) -> &'static str {
        match self {
            Self::Int(_) => "an int",
            Self::Float(_) => "a float",
            Self::Bool(_) => "a bool",
            Self::Str(_) => "a string",
            Self::Duration(_) => "a duration",
            Self::List(_) => "a list",
            Self::Map(_) => "a map",
            // Not a type: every package's error is one value here, and so is every
            // kind's reply.
            Self::Result(_) => "a call's result",
            Self::Error(_) => "an error",
            Self::Reply(_) => "an agent's reply",
            Self::Handle(_) => "a handle",
            Self::Def(_) => "a definition",
            Self::Instance(_) => "an instance",
            Self::Session(_) => "a session",
            Self::Time(_) => "a time",
            Self::Proc(_) => "a proc",
            Self::Unit => "nothing",
            Self::Nil => "nil",
            Self::Values(_) => "several values",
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
/// constant evaluator applies when both sides are data, by [`Time::moment_cmp`] for two
/// times, and by value for `==` and `!=` over anything else (a definition, a result).
pub(crate) fn binary(op: BinaryOp, lhs: &Val, rhs: &Val) -> Result<Val, String> {
    if let (Val::Time(l), Val::Time(r)) = (lhs, rhs) {
        if let Some(holds) = ordered(op, l.moment_cmp(r)) {
            return Ok(Val::Bool(holds));
        }
    }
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

/// Whether `order`, how the left side compares to the right, satisfies comparison `op`;
/// `None` for an operator that is no comparison.
fn ordered(op: BinaryOp, order: Ordering) -> Option<bool> {
    Some(match op {
        BinaryOp::Eq => order.is_eq(),
        BinaryOp::Ne => order.is_ne(),
        BinaryOp::Lt => order.is_lt(),
        BinaryOp::Le => order.is_le(),
        BinaryOp::Gt => order.is_gt(),
        BinaryOp::Ge => order.is_ge(),
        _ => return None,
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
        Some(Err(fault)) => Err(fault.message().to_owned()),
        Some(Ok(None)) | None => Err(mismatch()),
    }
}

/// A reported cost as the reply's `cost`: its dollars, unrounded, or `0.0` when none
/// was reported or it is not finite.
pub(super) fn dollars(cost: Option<f64>) -> Float {
    cost.and_then(Float::new).unwrap_or(Float::from_int(0))
}
