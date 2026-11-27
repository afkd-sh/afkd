//! Run-time values (reference §2): what a local holds, how a load-time [`Value`]
//! becomes one, and how one is written into text.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

use afkd_lang::ast::{BinaryOp, UnaryOp};
use afkd_lang::consts::{self, apply_binary, apply_unary, Instance, OpFault, ProcRef};
use afkd_lang::ir::DefRef;
use afkd_lang::parser::{ERR_MEMBER, OK_MEMBER};
use afkd_lang::{written_name, Agent, Entries, Float, Value};
use serde::{Deserialize, Serialize};

use super::tools::LiveTool;
use crate::daemoncall::Daemon;
use crate::secret::Mask;

/// How a monotonic reading crosses a process: an `Instant` means nothing in another process,
/// so it is sent as how long before or after the sender's `Instant::now()` it was, and
/// rebuilt against the receiver's.
mod mono_age {
    use std::time::{Duration, Instant};

    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    /// Where a reading stands against the clock it was measured on.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub(super) enum Age {
        /// That long before `now`.
        Since(Duration),
        /// That long after `now`.
        Until(Duration),
    }

    /// `mono` as an age against `now`.
    pub(super) fn age(mono: Instant, now: Instant) -> Age {
        match now.checked_duration_since(mono) {
            Some(since) => Age::Since(since),
            None => Age::Until(mono.duration_since(now)),
        }
    }

    /// The reading `age` names against `now`, or `None` when the clock cannot hold it.
    pub(super) fn rebuilt(age: Age, now: Instant) -> Option<Instant> {
        match age {
            Age::Since(since) => now.checked_sub(since),
            Age::Until(until) => now.checked_add(until),
        }
    }

    // `serde(with)` hands the field by reference.
    #[expect(
        clippy::ref_option,
        reason = "the signature `serde(with)` calls the module's `serialize` with"
    )]
    pub(super) fn serialize<S: Serializer>(
        mono: &Option<Instant>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let now = Instant::now();
        mono.map(|mono| age(mono, now)).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Instant>, D::Error> {
        let now = Instant::now();
        Option::<Age>::deserialize(deserializer)?
            .map(|age| {
                rebuilt(age, now)
                    .ok_or_else(|| D::Error::custom("a monotonic reading out of the clock's range"))
            })
            .transpose()
    }
}

/// A value at run time. `Clone` is the deep copy §5.6 asks for: reading a local
/// yields its own copy, so nothing is shared between names.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// A member of an enum that carries values (§5.2), `Failed("red", 101)`: a member
    /// that carries none is its name, a [`Str`](Self::Str).
    Member(Box<MemberVal>),
    /// What a program that exited 0 gave, the `Ok` of `sh(...)`, `exec(...)`, a `$` value or
    /// `git.fetch`: an `afkd.Process_Result` (§5.4), whose `stdout`, `stderr` and `duration`
    /// are read off it.
    Result(Box<CallResult>),
    /// A package's error (§5.4): what the `Err` of a fallible call holds, and an
    /// outcome's `error` when the run failed.
    Error(Box<CallError>),
    /// `Ok(value)`: a `result[T, E]` that worked (§5.4).
    Ok(Box<Self>),
    /// `Err(error)`: a `result[T, E]` that did not (§5.4).
    Err(Box<Self>),
    /// A tracker's claimed item (§13.8).
    Handle(Box<Handle>),
    /// A definition, by identity: `self`, a service, an agent.
    Def(DefRef),
    /// An agent a local's call made when its code ran (§9.1), with the settings and the
    /// tools it was made with: two are `==` when they are one agent made alike.
    Made(Arc<MadeVal>),
    /// An instance of a schema (§5.11), fixed at load: copies are copies of one value.
    Instance(Box<Instance>),
    /// A conversation with an agent (§9.5): copies name the same one.
    Session(Box<Session>),
    /// A daemon a daemon call reaches (§14.7): copies name the same one.
    Daemon(Box<Daemon>),
    /// A reading of the clock (§14.8).
    Time(Box<Time>),
    /// A proc (§8.1), by identity: code, not data.
    Proc(String),
    /// A proc with some of its parameters set (§8.6): code, and the values `fn.partial`
    /// copied.
    Bound(Box<BoundVal>),
    /// Two procs run one after the other (§14.21), what `fn.compose` gives: code, and
    /// nothing else.
    Composed(Box<ComposedVal>),
    /// What a proc with no `-> T`, `list.push` and `map.delete` return.
    Unit,
    /// `nil`: a `T?` that holds nothing (§5.7).
    Nil,
    /// A multi-value proc's return (§7.6); only a destructuring or `_ =` takes one, and it is
    /// never stored.
    Values(Vec<Self>),
}

/// A member of an enum that carries values (§5.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct MemberVal {
    /// The member's name.
    pub(crate) name: String,
    /// The values it carries, in order.
    pub(crate) values: Vec<Val>,
}

/// An agent a local's call made (§9.1): the agent, lowered as a declared one is, and the
/// tools it calls, its `~tools` (§9.8).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct MadeVal {
    /// The agent.
    pub(crate) agent: Arc<Agent>,
    /// Its tools, each proc with the values its `fn.partial` copied.
    pub(crate) tools: Vec<LiveTool>,
}

/// A proc with some of its parameters set (§8.6).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct BoundVal {
    /// The proc's identity.
    pub(crate) proc: String,
    /// Each parameter set, by name, to the copy of the value it was bound to.
    pub(crate) values: BTreeMap<String, Val>,
}

/// Two procs a call runs one after the other (§14.21): `first` on the call's argument, then
/// `then` on what `first` returned, each a proc value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct ComposedVal {
    pub(crate) first: Val,
    pub(crate) then: Val,
}

/// How a program ran (§5.4): what a `$` line on its own fails the run on, and what a call
/// that runs one returns, through [`process`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct CallResult {
    pub(crate) code: i64,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    /// Why it failed, an `afkd.Process_Error`'s `message`; `None` when it worked.
    pub(crate) error: Option<String>,
    pub(crate) duration_ms: i64,
}

/// A package's error (§5.4): `fs.Error`, `afkd.Daemon_Error`, `git.Error`, `int.Error`,
/// `json.Error`, a `net.Http_Error`, a plugin's `<leaf>.Error`, an agent call's `Err`, or what
/// a failed process's `Err` or an outcome carries, which the checker tells apart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct CallError {
    /// Always `message`; `path` for an `fs.Error` and a `json.Error`, `service` for an
    /// `afkd.Daemon_Error`, `line` and `column` for a `csv.Error`, `code`, `stdout`,
    /// `stderr` and `duration` for an `afkd.Process_Error`.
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

    /// This error with its type's int field `field` set to `n`: a `csv.Error`'s `line`.
    pub(crate) fn with_int(mut self, field: &str, n: i64) -> Self {
        self.fields.insert(field.to_owned(), Val::Int(n));
        self
    }

    /// This error with its `code` set to `code`: an `afkd.Process_Error`'s exit status.
    pub(crate) fn with_code(mut self, code: i64) -> Self {
        self.fields.insert("code".to_owned(), Val::Int(code));
        self
    }
}

/// A std call's `result[T, E]` (§5.4): `Ok` of the value it gave, or `Err` of its package's
/// error of why it failed.
pub(super) fn outcome(result: Result<Val, CallError>) -> Val {
    match result {
        Ok(value) => Val::Ok(Box::new(value)),
        Err(error) => Val::Err(Box::new(Val::Error(Box::new(error)))),
    }
}

/// A std call's `result[nil, E]` (§5.4), when it gives nothing: `Ok(nil)` when it worked, or
/// `Err` of `error`, its package's error of why it did not.
pub(super) fn done(error: Option<CallError>) -> Val {
    outcome(error.map_or(Ok(Val::Nil), Err))
}

/// A call's `result[afkd.Process_Result, afkd.Process_Error]` (§5.4): `Ok` of the result when
/// the program exited 0, or `Err` of an error of why it did not, which carries its exit status
/// and its output too.
pub(super) fn process(result: CallResult) -> Val {
    let Some(message) = result.error.clone() else {
        return Val::Ok(Box::new(Val::Result(Box::new(result))));
    };
    let mut error = CallError::new(message)
        .with_code(result.code)
        .with("stdout", result.stdout)
        .with("stderr", result.stderr);
    error
        .fields
        .insert("duration".to_owned(), Val::Duration(result.duration_ms));
    outcome(Err(error))
}

/// A built-in value: a map of its fields, as a struct is at run time.
pub(super) fn record<const N: usize>(fields: [(&str, Val); N]) -> Val {
    Val::Map(
        fields
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect::<BTreeMap<_, _>>(),
    )
}

/// A conversation with an agent (§9.5), what `claude.session` returns. Two are
/// `==` when they name one conversation: the same agent and key.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Session {
    /// The agent's identity.
    pub(crate) agent: String,
    /// The conversation's key: the one `session` was given, or the run-scoped
    /// `<run>/session-<n>`.
    pub(crate) key: String,
    /// The agent, when a local's call made it as its code ran (§9.1); `None` for a
    /// declared one.
    pub(crate) made: Option<Arc<MadeVal>>,
}

impl PartialEq for Session {
    fn eq(&self, other: &Self) -> bool {
        (&self.agent, &self.key) == (&other.agent, &other.key)
    }
}

/// A `time.Time` (§14.8): a wall reading, and a monotonic one when the time was read off
/// the clock by `time.now` or moved from such a time by `time.add`. `time.since` and the
/// comparisons read the monotonic one when it is there, so a change to the system clock
/// moves neither; the wall one is what `time.to_unix`, `time.format` and `#{…}` give, and
/// what a plugin is sent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Time {
    /// The monotonic reading; `None` for a time `time.from_unix`, `time.today` or
    /// `time.parse` made, or a plugin sent. It crosses a process as an age, measured on the
    /// sender's clock and rebuilt on the receiver's ([`mono_age`]).
    #[serde(with = "mono_age")]
    pub(crate) mono: Option<Instant>,
    /// Whole seconds since 1970-01-01 UTC.
    pub(crate) unix: i64,
    /// The wall reading as RFC 3339 in the daemon's zone, which `#{…}` inserts; `None` for a
    /// time a plugin sent, or one made at a load without a zone, which `#{…}` reads off the
    /// clock's calendar instead.
    pub(crate) text: Option<String>,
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
/// one out. Two are `==` when they name one item (§6.3): the same plugin, handle type and
/// `key`, whatever the plugin said of it each time it handed it over.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Handle {
    pub(crate) id: String,
    pub(crate) key: String,
    pub(crate) fields: BTreeMap<String, Option<Val>>,
    /// The plugin's install name, `@acme/kanban`.
    pub(crate) plugin: String,
    /// The handle type's name, as its manifest declares it: `Card`.
    pub(crate) ty: String,
}

impl Handle {
    /// What reading `field`, declared but not sent, fails the run with.
    pub(crate) fn unsent(&self, field: &str) -> String {
        format!(
            "{} sent no {field} for this {}",
            self.plugin,
            noun(&self.ty)
        )
    }
}

impl PartialEq for Handle {
    fn eq(&self, other: &Self) -> bool {
        (&self.plugin, &self.ty, &self.key) == (&other.plugin, &other.ty, &other.key)
    }
}

/// How [`Val::data`] writes a handle.
#[derive(Debug, Clone, Copy)]
enum HandleAs {
    /// As its plugin sent it: the map of its `id`, its `key` and the fields sent, which an
    /// action is handed.
    Sent,
    /// As the item it names: the map of its plugin, its type and its `key`, which `==` and
    /// `!=` compare (§6.3).
    Item,
}

/// How a message names an item of handle type `name`: lowercased, each `_` a space, so
/// `Card` is `card` and `Pull_Request` is `pull request`.
fn noun(name: &str) -> String {
    name.to_lowercase().replace('_', " ")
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
            // A time made at load holds no monotonic reading: no clock was read.
            Value::Time { unix, text } => Self::Time(Box::new(Time {
                mono: None,
                unix: *unix,
                text: text.clone(),
            })),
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
            // A result a proc built at load (§5.4): no enum's `Ok` or `Err` member carries
            // a value.
            Value::Member { name, values } if name == OK_MEMBER && values.len() == 1 => {
                Self::Ok(Box::new(Self::from_value(&values[0])))
            }
            Value::Member { name, values } if name == ERR_MEMBER && values.len() == 1 => {
                Self::Err(Box::new(Self::from_value(&values[0])))
            }
            Value::Member { name, values } => Self::Member(Box::new(MemberVal {
                name: name.clone(),
                values: values.iter().map(Self::from_value).collect(),
            })),
            // A std error a call at load gave (§5.4), the one a run's call would have.
            Value::Error(fields) => Self::Error(Box::new(CallError {
                fields: fields
                    .iter()
                    .map(|(k, v)| (k.clone(), Self::from_value(v)))
                    .collect(),
            })),
            Value::Instance(instance) => Self::Instance(instance.clone()),
            Value::Proc(ProcRef::Named(identity)) => Self::Proc(identity.clone()),
            // The IR builder names every local proc, so this never runs; a call through
            // it is an unknown proc.
            Value::Proc(ProcRef::Local(..)) => Self::Proc(String::new()),
            Value::Bound(bound) => Self::Bound(Box::new(BoundVal {
                proc: match &bound.proc {
                    ProcRef::Named(identity) => identity.clone(),
                    ProcRef::Local(..) => String::new(),
                },
                values: bound
                    .values
                    .iter()
                    .map(|(name, value)| (name.clone(), Self::from_value(value)))
                    .collect(),
            })),
            Value::Composed(composed) => Self::Composed(Box::new(ComposedVal {
                first: Self::from_value(&composed.first),
                then: Self::from_value(&composed.then),
            })),
        }
    }

    /// The load-time form of a value that holds only data, for the operators lang
    /// shares and a plugin's arguments; `None` for a result, a reply, a definition, a
    /// session, a proc, bound or not, or nothing. A handle is the map of its `id`, its `key`
    /// and the fields its plugin sent, and a time its wall second.
    pub(crate) fn to_data(&self) -> Option<Value> {
        self.data(HandleAs::Sent)
    }

    /// [`Self::to_data`] as `==` and `!=` read it (§6.3): a handle is the item it names, so
    /// two handles of one item are equal whatever their plugin sent of it each time, and a
    /// time is no data, so two times compare as one moment ([`Time::moment_cmp`]).
    fn compared(&self) -> Option<Value> {
        self.data(HandleAs::Item)
    }

    /// [`Self::to_data`], each handle written as `handle` says.
    fn data(&self, handle: HandleAs) -> Option<Value> {
        let data = |val: &Self| val.data(handle);
        Some(match self {
            Self::Int(v) => Value::Int(*v),
            Self::Float(v) => Value::Float(*v),
            Self::Bool(v) => Value::Bool(*v),
            Self::Str(v) => Value::Str(v.clone()),
            Self::Duration(v) => Value::Duration(*v),
            Self::Nil => Value::Nil,
            Self::List(items) => Value::List(items.iter().map(data).collect::<Option<_>>()?),
            Self::Map(entries) => Value::Map(
                entries
                    .iter()
                    .map(|(k, v)| Some((k.clone(), data(v)?)))
                    .collect::<Option<_>>()?,
            ),
            Self::Member(member) => Value::Member {
                name: member.name.clone(),
                values: member.values.iter().map(data).collect::<Option<_>>()?,
            },
            Self::Handle(item) => match handle {
                HandleAs::Sent => {
                    let mut entries = Entries::from([
                        ("id".to_owned(), Value::Str(item.id.clone())),
                        ("key".to_owned(), Value::Str(item.key.clone())),
                    ]);
                    for (name, value) in &item.fields {
                        if let Some(value) = value {
                            entries.insert(name.clone(), data(value)?);
                        }
                    }
                    Value::Map(entries)
                }
                HandleAs::Item => Value::Map(Entries::from([
                    ("key".to_owned(), Value::Str(item.key.clone())),
                    ("plugin".to_owned(), Value::Str(item.plugin.clone())),
                    ("type".to_owned(), Value::Str(item.ty.clone())),
                ])),
            },
            Self::Instance(instance) => Value::Instance(instance.clone()),
            Self::Time(time) => match handle {
                HandleAs::Sent => Value::Time {
                    unix: time.unix,
                    text: time.text.clone(),
                },
                HandleAs::Item => return None,
            },
            Self::Result(_)
            | Self::Error(_)
            | Self::Ok(_)
            | Self::Err(_)
            | Self::Def(_)
            | Self::Made(_)
            | Self::Session(_)
            | Self::Daemon(_)
            | Self::Proc(_)
            | Self::Bound(_)
            | Self::Composed(_)
            | Self::Unit
            | Self::Values(_) => return None,
        })
    }

    /// The text `#{…}` inserts (§2.6): a string as is, an int in decimal, a float as
    /// its shortest round-trip decimal with a `.`, a bool as `true` or `false`, a
    /// duration in at most its two largest units. A time's is the interpreter's to write,
    /// since only it reads the clock's calendar.
    pub(crate) fn interp_text(&self) -> Result<String, String> {
        match self {
            Self::Int(_) | Self::Float(_) | Self::Bool(_) | Self::Str(_) | Self::Duration(_) => {
                self.to_data()
                    .and_then(|value| value.interp_text())
                    .ok_or_else(|| format!("{} does not interpolate", self.describe()))
            }
            _ => Err(format!("{} does not interpolate", self.describe())),
        }
    }

    /// The value as the config would write it, for a step's label in the trace: an afk
    /// literal as [`Value`] writes it, a proc or a definition by the name it was written under,
    /// and `{…}` for anything that holds fields (a map, a record, a handle, an error, a result,
    /// a session, a daemon, a made agent), so a header or an env never prints. Each string is
    /// masked before it is escaped, so a secret holding a `"` or a newline is still shown as
    /// `***`.
    pub(crate) fn written(&self, mask: &Mask) -> String {
        const ELIDED: &str = "{…}";
        match self {
            Self::Int(v) => Value::Int(*v).to_string(),
            Self::Float(v) => Value::Float(*v).to_string(),
            Self::Bool(v) => Value::Bool(*v).to_string(),
            Self::Str(text) => Value::Str(mask.mask(text).into_owned()).to_string(),
            Self::Duration(ms) => Value::Duration(*ms).to_string(),
            Self::Nil | Self::Unit => Value::Nil.to_string(),
            Self::Time(time) => format!("time.from_unix({})", time.unix),
            Self::List(items) if items.is_empty() => "[ ]".to_owned(),
            Self::List(items) => {
                let items: Vec<_> = items.iter().map(|item| item.written(mask)).collect();
                format!("[ {} ]", items.join(", "))
            }
            Self::Member(member) => {
                let values: Vec<_> = member.values.iter().map(|v| v.written(mask)).collect();
                format!("{}({})", member.name, values.join(", "))
            }
            Self::Ok(value) => format!("{OK_MEMBER}({})", value.written(mask)),
            Self::Err(value) => format!("{ERR_MEMBER}({})", value.written(mask)),
            Self::Def(def) => written_name(&def.identity).to_owned(),
            Self::Instance(instance) => written_name(&instance.identity).to_owned(),
            Self::Proc(identity) => proc_written(identity),
            Self::Bound(bound) => proc_written(&bound.proc),
            Self::Composed(composed) => format!(
                "fn.compose({}, {})",
                composed.first.written(mask),
                composed.then.written(mask)
            ),
            Self::Map(_)
            | Self::Result(_)
            | Self::Error(_)
            | Self::Handle(_)
            | Self::Made(_)
            | Self::Session(_)
            | Self::Daemon(_)
            | Self::Values(_) => ELIDED.to_owned(),
        }
    }

    /// How a message names the value's kind.
    pub(crate) fn describe(&self) -> &'static str {
        match self {
            Self::Int(_) => "an int",
            Self::Float(_) => "a float",
            Self::Bool(_) => "a bool",
            Self::Str(_) => "a str",
            Self::Duration(_) => "a duration",
            Self::List(_) => "a list",
            Self::Map(_) => "a map",
            Self::Member(_) => "an enum member that carries values",
            // Not a type: every package's error is one value here.
            Self::Result(_) => "a call's result",
            Self::Error(_) => "an error",
            Self::Ok(_) => "an Ok result",
            Self::Err(_) => "an Err result",
            Self::Handle(_) => "a handle",
            Self::Def(_) => "a definition",
            Self::Made(_) => "an agent",
            Self::Instance(_) => "an instance",
            Self::Session(_) => "a session",
            Self::Daemon(_) => "a daemon",
            Self::Time(_) => "a time",
            Self::Proc(_) | Self::Bound(_) | Self::Composed(_) => "a proc",
            Self::Unit => "nothing",
            Self::Nil => "nil",
            Self::Values(_) => "several values",
        }
    }
}

/// The proc `identity` as the config names it: a std function as `int.to_str`, any other by
/// [`written_name`].
fn proc_written(identity: &str) -> String {
    match consts::std_proc(identity) {
        Some((ns, name)) => format!("{ns}.{name}"),
        None => written_name(identity).to_owned(),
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
/// `==` and `!=` read a handle, on either path, as the item it names (§6.3).
pub(crate) fn binary(op: BinaryOp, lhs: &Val, rhs: &Val) -> Result<Val, String> {
    if let (Val::Time(l), Val::Time(r)) = (lhs, rhs) {
        if let Some(holds) = ordered(op, l.moment_cmp(r)) {
            return Ok(Val::Bool(holds));
        }
    }
    let data = |val: &Val| match op {
        BinaryOp::Eq | BinaryOp::Ne => val.compared(),
        _ => val.to_data(),
    };
    let applied = match (data(lhs), data(rhs)) {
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

/// `sort`'s answer (§14.1): strings in byte-wise order, ints and floats from least to
/// greatest. The sort is stable, so `-0.0` and `0.0`, which are equal, keep their order.
/// A list of anything else, or of two kinds, which the checker rules out, is an `Err`.
pub(crate) fn sorted(mut items: Vec<Val>) -> Result<Vec<Val>, String> {
    if !orderable(&items) {
        return Err("sort takes a list of strings, ints or floats".to_owned());
    }
    items.sort_by(|a, b| order(a, b).unwrap_or(Ordering::Equal));
    Ok(items)
}

/// `fn.sort_by`'s answer (§14.21): `items` in the order [`sorted`] gives `keys`, the key of
/// each item at its index, items with equal keys keeping their order. Keys `sort` cannot
/// order, which the checker rules out, are an `Err`.
pub(crate) fn sorted_by(items: Vec<Val>, keys: Vec<Val>) -> Result<Vec<Val>, String> {
    if !orderable(&keys) || keys.len() != items.len() {
        return Err("fn.sort_by's keys are strings, ints or floats".to_owned());
    }
    let mut pairs: Vec<(Val, Val)> = keys.into_iter().zip(items).collect();
    pairs.sort_by(|(a, _), (b, _)| order(a, b).unwrap_or(Ordering::Equal));
    Ok(pairs.into_iter().map(|(_, item)| item).collect())
}

/// How `sort` orders `a` before or after `b` (§14.1): two strings byte-wise, two ints or two
/// floats by value; `None` for any other pair.
fn order(a: &Val, b: &Val) -> Option<Ordering> {
    match (a, b) {
        (Val::Int(a), Val::Int(b)) => Some(a.cmp(b)),
        (Val::Float(a), Val::Float(b)) => Some(a.cmp(b)),
        (Val::Str(a), Val::Str(b)) => Some(a.cmp(b)),
        _ => None,
    }
}

/// Whether [`order`] orders every pair of `items`: they are all strings, all ints or all
/// floats, or there are none.
fn orderable(items: &[Val]) -> bool {
    items
        .first()
        .is_none_or(|first| items.iter().all(|item| order(first, item).is_some()))
}

/// `unique`'s answer (§14.1): `items` without repeats, the first of each kept in order.
/// A repeat is an item `==` one kept (§6.3), as for `contains`: strings and ints are looked
/// up in a set, and anything else is compared with each item kept so far.
pub(crate) fn unique(items: Vec<Val>) -> Vec<Val> {
    let (mut texts, mut ints) = (BTreeSet::new(), BTreeSet::new());
    let mut kept = Vec::with_capacity(items.len());
    for item in items {
        let fresh = match &item {
            Val::Str(text) => texts.insert(text.clone()),
            Val::Int(n) => ints.insert(*n),
            _ => !contains(&kept, &item),
        };
        if fresh {
            kept.push(item);
        }
    }
    kept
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn texts(items: &[&str]) -> Vec<Val> {
        items.iter().map(|s| Val::Str((*s).to_owned())).collect()
    }

    fn floats(items: &[f64]) -> Vec<Val> {
        items
            .iter()
            .map(|f| Val::Float(Float::new(*f).expect("finite")))
            .collect()
    }

    /// Each float's text, which shows the sign of a zero.
    fn shown(items: &[Val]) -> Vec<String> {
        items
            .iter()
            .map(|item| item.interp_text().expect("data"))
            .collect()
    }

    /// How many variants `Val` has: one fixture each.
    const VARIANTS: usize = 25;

    /// The place of `val`'s variant among the fixtures. The match names every variant, so a
    /// new one does not compile until it is given a place here, and a place no fixture holds
    /// fails the round trip below.
    fn place(val: &Val) -> usize {
        match val {
            Val::Int(_) => 0,
            Val::Float(_) => 1,
            Val::Bool(_) => 2,
            Val::Str(_) => 3,
            Val::Duration(_) => 4,
            Val::List(_) => 5,
            Val::Map(_) => 6,
            Val::Member(_) => 7,
            Val::Result(_) => 8,
            Val::Error(_) => 9,
            Val::Ok(_) => 10,
            Val::Err(_) => 11,
            Val::Handle(_) => 12,
            Val::Def(_) => 13,
            Val::Made(_) => 14,
            Val::Instance(_) => 15,
            Val::Session(_) => 16,
            Val::Daemon(_) => 17,
            Val::Time(_) => 18,
            Val::Proc(_) => 19,
            Val::Bound(_) => 20,
            Val::Composed(_) => 21,
            Val::Unit => 22,
            Val::Nil => 23,
            Val::Values(_) => 24,
        }
    }

    /// One value of each variant.
    fn fixtures() -> Vec<Val> {
        let text = || Val::Str("line one\nline two — 日本語 ✓ 🔌\n".to_owned());
        let float = Val::Float(Float::new(0.1 + 0.2).unwrap());
        let made = Arc::new(MadeVal {
            agent: Arc::new(Agent {
                declared: Some(&crate::testutil::agents()[0]),
                ..crate::testutil::agent("writer")
            }),
            tools: vec![LiveTool {
                def: afkd_lang::ToolDef {
                    name: "run_check".to_owned(),
                    description: "Runs the check.".to_owned(),
                    input: afkd_lang::ReplyShape {
                        shown: "int".to_owned(),
                        root: afkd_lang::Shape::Int,
                        structs: Vec::new(),
                        enums: Vec::new(),
                    },
                    required: vec![true],
                    returns: None,
                },
                proc: "run_check".to_owned(),
                bound: BTreeMap::from([("by".to_owned(), Val::Int(2))]),
            }],
        });
        vec![
            Val::Int(i64::MIN),
            float.clone(),
            Val::Bool(true),
            text(),
            Val::Duration(90 * 60_000),
            Val::List(vec![Val::Nil, text(), Val::List(Vec::new())]),
            Val::Map(BTreeMap::from([("k".to_owned(), float)])),
            Val::Member(Box::new(MemberVal {
                name: "Failed".to_owned(),
                values: vec![Val::Str("red".to_owned()), Val::Int(101)],
            })),
            Val::Result(Box::new(CallResult {
                code: 0,
                stdout: "out\n".to_owned(),
                stderr: String::new(),
                error: None,
                duration_ms: 12,
            })),
            Val::Error(Box::new(
                CallError::new("boom".to_owned()).with_int("line", 3),
            )),
            Val::Ok(Box::new(Val::Int(1))),
            Val::Err(Box::new(Val::Str("no".to_owned()))),
            Val::Handle(Box::new(Handle {
                id: "6abb0488".to_owned(),
                key: "ENG-7".to_owned(),
                fields: BTreeMap::from([
                    ("title".to_owned(), Some(Val::Str("Zoë ✓".to_owned()))),
                    ("due".to_owned(), None),
                ]),
                plugin: "@acme/kanban".to_owned(),
                ty: "Card".to_owned(),
            })),
            Val::Def(DefRef {
                kind: afkd_lang::ast::DefKind::Agent,
                identity: "reviewer".to_owned(),
            }),
            Val::Made(Arc::clone(&made)),
            Val::Instance(Box::new(Instance {
                schema: "deploy.Target".to_owned(),
                identity: "deploy.staging".to_owned(),
                fields: Entries::first_wins(vec![
                    ("port".to_owned(), Value::Int(22)),
                    ("host".to_owned(), Value::Str("a.example".to_owned())),
                ]),
                slots: BTreeMap::from([("on_done".to_owned(), "staging::on_done".to_owned())]),
            })),
            Val::Session(Box::new(Session {
                agent: "writer".to_owned(),
                key: "run/session-1".to_owned(),
                made: Some(made),
            })),
            Val::Daemon(Box::new(Daemon::new(
                "orion:7000".to_owned(),
                Some("hunter2".to_owned()),
            ))),
            Val::Time(Box::new(Time {
                mono: None,
                unix: 1_700_000_000,
                text: Some("2023-11-14T22:13:20+00:00".to_owned()),
            })),
            Val::Proc("deploy.ship".to_owned()),
            Val::Bound(Box::new(BoundVal {
                proc: "notify".to_owned(),
                values: BTreeMap::from([("via".to_owned(), Val::Str("pager".to_owned()))]),
            })),
            Val::Composed(Box::new(ComposedVal {
                first: Val::Proc("a".to_owned()),
                then: Val::Proc("b".to_owned()),
            })),
            Val::Unit,
            Val::Nil,
            Val::Values(vec![Val::Int(1), Val::Str("two".to_owned())]),
        ]
    }

    #[test]
    fn every_val_variant_round_trips_through_serde_json_equal() {
        let fixtures = fixtures();
        let places: Vec<usize> = fixtures.iter().map(place).collect();
        assert_eq!(places, (0..VARIANTS).collect::<Vec<_>>());
        for val in fixtures {
            let text = serde_json::to_string(&val).unwrap();
            let read: Val = serde_json::from_str(&text).unwrap();
            assert_eq!(read, val, "{text}");
            assert_eq!(format!("{read:?}"), format!("{val:?}"), "{text}");
        }
    }

    #[test]
    fn a_monotonic_reading_is_rebuilt_exactly_against_the_same_now() {
        use super::mono_age::{age, rebuilt};

        let now = Instant::now();
        let before = now.checked_sub(Duration::from_millis(5_250)).unwrap();
        let after = now + Duration::from_nanos(7_000_000_013);
        for mono in [before, now, after] {
            assert_eq!(rebuilt(age(mono, now), now), Some(mono));
        }
    }

    #[test]
    fn a_time_read_five_seconds_ago_comes_back_no_earlier_and_no_later_than_now() {
        let mono = Instant::now().checked_sub(Duration::from_secs(5)).unwrap();
        let time = Time {
            mono: Some(mono),
            unix: 1_700_000_000,
            text: Some("2023-11-14T22:13:20+00:00".to_owned()),
        };
        let text = serde_json::to_string(&time).unwrap();
        let read: Time = serde_json::from_str(&text).unwrap();
        let received = Instant::now();
        assert_eq!((read.unix, &read.text), (time.unix, &time.text));
        let rebuilt = read.mono.expect("the reading travels");
        assert!(rebuilt >= mono, "no earlier than the original");
        assert!(rebuilt <= received, "no later than now");
    }

    #[test]
    fn a_time_made_at_load_lowers_with_its_text_and_no_monotonic_reading() {
        let read = Value::Time {
            unix: 0,
            text: Some("1970-01-01T05:30:00+05:30".to_owned()),
        };
        let Val::Time(time) = Val::from_value(&read) else {
            panic!("a load-time time lowers to a time");
        };
        assert_eq!(time.mono, None, "no clock was read at load");
        assert_eq!(time.unix, 0);
        assert_eq!(time.text.as_deref(), Some("1970-01-01T05:30:00+05:30"));
        // A time a plugin sent, or one made with no zone, has none.
        let sent = Value::Time {
            unix: 60,
            text: None,
        };
        let Val::Time(time) = Val::from_value(&sent) else {
            panic!("a sent time lowers to a time");
        };
        assert_eq!((time.mono, time.unix, time.text), (None, 60, None));
        // Sent back out as data, the text stays with the second.
        assert_eq!(Val::from_value(&read).data(HandleAs::Sent), Some(read));
    }

    #[test]
    fn a_fault_names_a_text_value_by_its_type_str() {
        let text = Val::Str("Zoë — 日本 ✓".to_owned());
        assert_eq!(text.describe(), "a str");
        assert_eq!(
            unary(UnaryOp::Neg, &text),
            Err("operator - does not apply to a str".to_owned())
        );
        assert_eq!(
            binary(BinaryOp::Sub, &Val::Int(3), &text),
            Err("operator - does not apply to an int and a str".to_owned())
        );
    }

    #[test]
    fn binary_refuses_two_lists_whatever_their_items() {
        let proc = |name: &str| Val::Proc(name.to_owned());
        let bound = Val::Bound(Box::new(BoundVal {
            proc: "notify".to_owned(),
            values: BTreeMap::from([("via".to_owned(), Val::Str("pager — 日本".to_owned()))]),
        }));
        let check = Val::Map(BTreeMap::from([
            ("name".to_owned(), Val::Str("b".to_owned())),
            ("step".to_owned(), proc("shout")),
        ]));
        let handle = Val::Handle(Box::new(Handle {
            id: "6abb0488".to_owned(),
            key: "ENG-7".to_owned(),
            fields: BTreeMap::from([("title".to_owned(), Some(Val::Str("Zoë ✓".to_owned())))]),
            plugin: "@acme/kanban".to_owned(),
            ty: "Card".to_owned(),
        }));
        let lhs = Val::List(vec![proc("retry")]);
        let rhs = Val::List(vec![bound.clone(), check.clone(), handle.clone()]);
        let refused = Err("operator + does not apply to a list and a list".to_owned());
        assert_eq!(binary(BinaryOp::Add, &lhs, &rhs), refused);
        let empty = Val::List(Vec::new());
        assert_eq!(binary(BinaryOp::Add, &empty, &lhs), refused);
        assert_eq!(
            binary(
                BinaryOp::Add,
                &Val::List(vec![Val::Int(1)]),
                &Val::List(texts(&["日本"]))
            ),
            refused
        );
        assert_eq!(
            binary(BinaryOp::Add, &lhs, &Val::Str("retry".to_owned())),
            Err("operator + does not apply to a list and a str".to_owned())
        );
        assert_eq!(
            binary(BinaryOp::Sub, &lhs, &lhs),
            Err("operator - does not apply to a list and a list".to_owned())
        );
        // `+` joins no strings either (§3.2).
        assert_eq!(
            binary(
                BinaryOp::Add,
                &Val::Str("/srv/日本".to_owned()),
                &Val::Str("/api 🦀\n".to_owned())
            ),
            Err("operator + does not apply to a str and a str".to_owned())
        );
    }

    #[test]
    fn sorted_orders_strings_byte_wise_and_numbers_by_value() {
        let words = texts(&["Émile", "apple", "Zebra", "日本", "", "apple"]);
        assert_eq!(
            sorted(words),
            Ok(texts(&["", "Zebra", "apple", "apple", "Émile", "日本"]))
        );
        let ints = [3, i64::MAX, -1, i64::MIN, 0].map(Val::Int).to_vec();
        assert_eq!(
            sorted(ints),
            Ok([i64::MIN, -1, 0, 3, i64::MAX].map(Val::Int).to_vec())
        );
        let zeros = sorted(floats(&[2.5, -0.0, 0.0, -1.5])).unwrap();
        assert_eq!(shown(&zeros), ["-1.5", "-0.0", "0.0", "2.5"]);
        let zeros = sorted(floats(&[0.0, -0.0])).unwrap();
        assert_eq!(shown(&zeros), ["0.0", "-0.0"]);
        assert_eq!(sorted(Vec::new()), Ok(Vec::new()));
    }

    #[test]
    fn sorted_refuses_a_list_it_cannot_order() {
        let refused = Err("sort takes a list of strings, ints or floats".to_owned());
        assert_eq!(sorted(vec![Val::Int(1), Val::Str("1".to_owned())]), refused);
        assert_eq!(sorted(vec![Val::Bool(true)]), refused);
        assert_eq!(sorted(vec![Val::Nil, Val::Nil]), refused);
    }

    #[test]
    fn sorted_by_orders_items_by_their_keys_and_keeps_ties_in_order() {
        let items = texts(&["web — 日本", "api", "web docs", "cli"]);
        let keys = [9, 3, 9, -1].map(Val::Int).to_vec();
        assert_eq!(
            sorted_by(items, keys),
            Ok(texts(&["cli", "api", "web — 日本", "web docs"]))
        );
        assert_eq!(sorted_by(Vec::new(), Vec::new()), Ok(Vec::new()));
        let refused = Err("fn.sort_by's keys are strings, ints or floats".to_owned());
        let mixed = vec![Val::Int(1), Val::Str("1".to_owned())];
        assert_eq!(sorted_by(texts(&["a", "b"]), mixed), refused);
        assert_eq!(sorted_by(texts(&["a"]), vec![Val::Bool(true)]), refused);
    }

    /// A handle `plugin` hands out under type `ty`, as `id` and `key`, titled `title`.
    fn item(plugin: &str, ty: &str, id: &str, key: &str, title: &str) -> Val {
        Val::Handle(Box::new(Handle {
            id: id.to_owned(),
            key: key.to_owned(),
            fields: BTreeMap::from([("title".to_owned(), Some(Val::Str(title.to_owned())))]),
            plugin: plugin.to_owned(),
            ty: ty.to_owned(),
        }))
    }

    #[test]
    fn two_handles_are_one_item_when_plugin_type_and_key_agree() {
        let claimed = item(
            "@acme/kanban",
            "Card",
            "c-7",
            "kanban:c-7",
            "Fix the login page",
        );
        // Read again after a change: another title, and an id the plugin re-minted.
        let again = item(
            "@acme/kanban",
            "Card",
            "c-7b",
            "kanban:c-7",
            "Fixed — 看板 ✓",
        );
        let eq = |l: &Val, r: &Val| binary(BinaryOp::Eq, l, r);
        let ne = |l: &Val, r: &Val| binary(BinaryOp::Ne, l, r);
        assert_eq!(eq(&claimed, &again), Ok(Val::Bool(true)));
        assert_eq!(ne(&claimed, &again), Ok(Val::Bool(false)));
        assert!(contains(std::slice::from_ref(&claimed), &again));
        let list = |v: &Val| Val::List(vec![v.clone()]);
        assert_eq!(eq(&list(&claimed), &list(&again)), Ok(Val::Bool(true)));
        let map = |v: &Val| Val::Map(BTreeMap::from([("card".to_owned(), v.clone())]));
        assert_eq!(eq(&map(&claimed), &map(&again)), Ok(Val::Bool(true)));
        // A result is no data, so `==` takes the other path, by value, and agrees.
        let ok = |v: &Val| Val::Ok(Box::new(v.clone()));
        assert_eq!(eq(&ok(&claimed), &ok(&again)), Ok(Val::Bool(true)));
        assert_eq!(unique(vec![claimed.clone(), again.clone()]).len(), 1);

        // One id under two keys, one key of two plugins, one key of two types: two items.
        let rekeyed = item(
            "@acme/kanban",
            "Card",
            "c-7",
            "kanban:c-8",
            "Fix the login page",
        );
        let other_plugin = item(
            "@test/kanban",
            "Card",
            "c-7",
            "kanban:c-7",
            "Fix the login page",
        );
        let other_type = item(
            "@acme/kanban",
            "Task",
            "c-7",
            "kanban:c-7",
            "Fix the login page",
        );
        for other in [rekeyed, other_plugin, other_type] {
            assert_eq!(eq(&claimed, &other), Ok(Val::Bool(false)), "{other:?}");
            assert_eq!(ne(&claimed, &other), Ok(Val::Bool(true)), "{other:?}");
            assert!(
                !contains(std::slice::from_ref(&claimed), &other),
                "{other:?}"
            );
            assert_eq!(
                eq(&ok(&claimed), &ok(&other)),
                Ok(Val::Bool(false)),
                "{other:?}"
            );
            assert_eq!(unique(vec![claimed.clone(), other]).len(), 2);
        }
    }

    #[test]
    fn a_handle_types_name_is_spelled_as_a_noun() {
        assert_eq!(noun("Card"), "card");
        assert_eq!(noun("Pull_Request"), "pull request");
        assert_eq!(noun("Item"), "item");
    }

    fn written(val: &Val) -> String {
        val.written(&Mask::default())
    }

    #[test]
    fn written_scalars_are_afk_literals() {
        assert_eq!(written(&Val::Int(-7)), "-7");
        assert_eq!(written(&floats(&[0.5])[0]), "0.5");
        assert_eq!(written(&Val::Bool(true)), "true");
        assert_eq!(written(&Val::Nil), "nil");
        assert_eq!(written(&Val::Duration(90 * 60_000)), "90m");
        assert_eq!(written(&Val::Duration(1500)), "1500ms");
        assert_eq!(written(&Val::Str("origin".to_owned())), "\"origin\"");
    }

    #[test]
    fn written_strings_escape_what_a_literal_escapes() {
        let text = |s: &str| written(&Val::Str(s.to_owned()));
        assert_eq!(text("say \"hi\""), r#""say \"hi\"""#);
        assert_eq!(text(r"C:\tmp"), r#""C:\\tmp""#);
        assert_eq!(text("a\nb\tc"), r#""a\nb\tc""#);
        assert_eq!(text("#{x} # {y}"), "\"##{x} # {y}\"");
    }

    #[test]
    fn written_unicode_and_wide_text_are_kept_whole() {
        let text = |s: &str| written(&Val::Str(s.to_owned()));
        assert_eq!(text("Zoë — 日本語 ✓ 🔌"), "\"Zoë — 日本語 ✓ 🔌\"");
        let wide = "あ".repeat(300);
        assert_eq!(text(&wide), format!("\"{wide}\""));
    }

    #[test]
    fn written_lists_nest_and_elide_the_maps_inside() {
        assert_eq!(written(&Val::List(Vec::new())), "[ ]");
        let nested = Val::List(vec![
            Val::Int(1),
            Val::List(texts(&["a", "日本"])),
            Val::List(Vec::new()),
        ]);
        assert_eq!(written(&nested), "[ 1, [ \"a\", \"日本\" ], [ ] ]");
        let header = Val::Map(BTreeMap::from([(
            "Authorization".to_owned(),
            Val::Str("Bearer s3cret".to_owned()),
        )]));
        let mixed = Val::List(vec![Val::Int(1), header.clone(), Val::Nil]);
        assert_eq!(written(&mixed), "[ 1, {…}, nil ]");
        assert_eq!(written(&header), "{…}");
        assert!(!written(&mixed).contains("s3cret"));
    }

    #[test]
    fn written_members_results_and_procs_use_their_written_names() {
        let member = Val::Member(Box::new(MemberVal {
            name: "Failed".to_owned(),
            values: vec![Val::Str("red".to_owned()), Val::Int(101)],
        }));
        assert_eq!(written(&member), "Failed(\"red\", 101)");
        assert_eq!(written(&Val::Ok(Box::new(Val::Int(1)))), "Ok(1)");
        assert_eq!(
            written(&Val::Err(Box::new(Val::Str("no".to_owned())))),
            "Err(\"no\")"
        );
        assert_eq!(written(&Val::Proc("add::ag#2".to_owned())), "ag");
        assert_eq!(written(&Val::Proc("shared.tidy".to_owned())), "shared.tidy");
        let bound = Val::Bound(Box::new(BoundVal {
            proc: "notify".to_owned(),
            values: BTreeMap::from([("via".to_owned(), Val::Str("pager".to_owned()))]),
        }));
        assert_eq!(written(&bound), "notify");
        let def = Val::Def(DefRef {
            kind: afkd_lang::ast::DefKind::Agent,
            identity: "reviewer".to_owned(),
        });
        assert_eq!(written(&def), "reviewer");
    }

    #[test]
    fn written_values_that_hold_fields_are_elided() {
        let error = Val::Error(Box::new(CallError::new("boom".to_owned())));
        assert_eq!(written(&error), "{…}");
        let result = Val::Result(Box::new(CallResult {
            code: 0,
            stdout: "out".to_owned(),
            stderr: String::new(),
            error: None,
            duration_ms: 1,
        }));
        assert_eq!(written(&result), "{…}");
        assert_eq!(written(&item("@a/b", "Card", "1", "k", "t")), "{…}");
    }

    #[test]
    fn written_masks_a_secret_before_escaping_it() {
        let mask = Mask::default();
        mask.add("pa\"ss\nword");
        let secret = Val::Str("pa\"ss\nword".to_owned());
        assert_eq!(secret.written(&mask), "\"***\"");
        let inside = Val::Str("token pa\"ss\nword!".to_owned());
        assert_eq!(inside.written(&mask), "\"token ***!\"");
        let listed = Val::List(vec![secret, Val::Int(1)]);
        assert_eq!(listed.written(&mask), "[ \"***\", 1 ]");
    }

    #[test]
    fn unique_keeps_the_first_of_each() {
        let words = texts(&["b", "a", "b", "", "日本", "a", ""]);
        assert_eq!(unique(words), texts(&["b", "a", "", "日本"]));
        let ints = [2, -2, 2, 0, -2].map(Val::Int).to_vec();
        assert_eq!(unique(ints), [2, -2, 0].map(Val::Int).to_vec());
        // `-0.0 == 0.0`, so the zero seen first is kept.
        let zeros = unique(floats(&[0.0, -0.0, 1.0, 1.0]));
        assert_eq!(shown(&zeros), ["0.0", "1.0"]);
        let zeros = unique(floats(&[-0.0, 0.0]));
        assert_eq!(shown(&zeros), ["-0.0"]);
        let lists = vec![
            Val::List(texts(&["x"])),
            Val::List(Vec::new()),
            Val::List(texts(&["x"])),
        ];
        assert_eq!(
            unique(lists),
            [Val::List(texts(&["x"])), Val::List(Vec::new())]
        );
        let optional = vec![Val::Nil, Val::Str("a".to_owned()), Val::Nil];
        assert_eq!(unique(optional), [Val::Nil, Val::Str("a".to_owned())]);
        assert_eq!(unique(Vec::new()), Vec::new());
    }
}
