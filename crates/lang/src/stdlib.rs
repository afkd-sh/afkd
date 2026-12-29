//! The signatures of reference §14: the prelude and the std namespaces' functions, as the
//! checker binds calls against them. A std function that can fail returns its result or
//! its package's error, and the only faults it raises are the run-time faults its section
//! lists, such as `int`'s range and `math.min` of an empty list (§4.13). Every optional
//! parameter writes its default in its signature, as a proc's does. The table also carries
//! each function's one-line description and its defaults' values, which the site's lexicon
//! of the standard library is generated from ([`std_lexicon`]).

pub use lexicon::std_lexicon;

use std::collections::HashMap;
use std::sync::LazyLock;

use crate::agent::{self, AgentDecl};
use crate::types::{AgentKind, ErrorOf, ParamTy, Presence, ProcSig, SigParam, Signature, Type};

pub(crate) mod docs;
mod lexicon;

/// A type a std signature names, in a form a `static` can hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StdTy {
    Int,
    Float,
    Bool,
    Str,
    Duration,
    /// `time.Time`
    Time,
    /// `time.Weekday`
    Weekday,
    /// `map[str, str]`
    Env,
    Queue,
    /// `afkd.Priority`
    Priority,
    /// A daemon call's service: its identity as a string, or `self`.
    ServiceName,
    /// A daemon call's lane: its identity as a string.
    LaneName,
    /// `afkd.Daemon`
    Daemon,
    /// `afkd.Daemon?`
    OptDaemon,
    /// `nil`: the value of a result that gives nothing (§5.4), what an [`effect`] returns.
    Nil,
    /// `str?`
    OptStr,
    /// `bool?`
    OptBool,
    /// `int?`
    OptInt,
    /// `list[str]`
    StrList,
    /// `list[list[str]]`
    StrListList,
    /// `list[map[str, str]]`
    StrMapList,
    /// `net.Http_Response`
    HttpResponse,
    /// `fs.Stat`
    FsStat,
    ProcessResult,
    Scope,
    /// An agent of the package's kind.
    Agent,
    /// A session with an agent of the package's kind: each call on it names its own reply
    /// type.
    Session,
    /// A list, map or string.
    Sized,
    /// A map of any key and value type.
    AnyMap,
    /// A key of the call's map, of its key type.
    Key,
    /// A list of any item type.
    AnyList,
    /// One item of the list the call's `AnyList` parameter takes.
    Item,
    /// A list of strings, ints or floats.
    Ordered,
    /// A list whose items compare with `==`.
    ComparableList,
    /// `map[K, V]`: the map `map.delete` removes a key from (§14.25), a `mut` argument.
    Entries,
    /// `K`: the key `map.delete` removes (§14.25), typed as the map's key type.
    Removed,
    /// The type of the call's list: `list[T]`, whatever the item type is.
    Same,
    /// A list of the value type of the call's map.
    Values,
    /// A list of the key type of the call's map.
    Keys,
    /// `!`: `fail`'s, which never returns.
    Never,
    /// `sh`'s command, a `str`; a list is `exec`'s.
    Command,
    /// `exec`'s command: a `list[str]`, the program and its arguments.
    Argv,
    /// An int or a float. As a return, the int or float the call's `Number` argument is,
    /// or the item type of its `Numbers` argument.
    Number,
    /// A `list[int]` or a `list[float]`.
    Numbers,
    /// A value of the type the call's brackets name (§3.7): `json.decode[T]`'s `T`.
    Decoded,
    /// A value that is JSON data (§7.4): `json.encode`'s `value`.
    JsonData,
    /// A proc named directly, whose parameters the call sets by name: `fn.partial`'s `p`.
    Proc,
    /// A proc value of the call's `Proc` argument, less the parameters the call sets.
    Bound,
    /// `list[T]`: the list a `list` function takes (§14.24), whose item type is the call's
    /// `T`.
    Items,
    /// `T`: the item `list.push` adds (§14.24), typed as the list's item type.
    Added,
    /// `list[T]`: the second list `list.concat` joins (§14.24), typed as the first.
    Joined,
    /// A proc a `list` function or `fn.compose` takes, of the shape its parameter writes
    /// (§14.24, §14.21).
    Takes(Shape),
    /// `list[U]`: `list.map`'s, of what its proc returns.
    Mapped,
    /// `T?`: `list.find`'s, one item of the call's list or `nil`.
    Found,
    /// `T`: a value of any type, `inspect`'s `x` (§3.8).
    Value,
    /// `proc(x: A) -> C`: `fn.compose`'s, from its first proc's parameter to its second's
    /// return.
    Composed,
    /// `result[T, E]`: a result of any value and error type, `ok`'s `r` (§3.5) and
    /// `result.is_ok`'s and `result.is_err`'s (§14.26).
    Fallible,
    /// `T?`: `ok`'s, the `Ok` value of the call's result, or `nil`.
    OkValue,
    /// A value of any enum: `str.from_enum`'s `x` (§14.19).
    Enum,
    /// `result[str, afkd.Process_Error]`: the answer `test.fake_sh` gives a command (§14.28),
    /// whose `Err` takes a brace literal of the error's fields.
    FakeAnswer,
    /// `result[net.Http_Response, net.Http_Error]`: the answer `test.fake_http` gives a URL
    /// (§14.28), whose `Ok` and `Err` take a brace literal of their fields.
    FakeHttpAnswer,
}

impl StdTy {
    /// What a parameter of the type takes, in a function of `agent`'s package if any.
    fn param(self, agent: Option<&'static AgentDecl>) -> ParamTy {
        match self {
            Self::Takes(_) => ParamTy::Higher,
            Self::Sized => ParamTy::Sized,
            Self::AnyMap | Self::Entries => ParamTy::AnyMap,
            Self::Key | Self::Removed => ParamTy::Key,
            Self::AnyList | Self::Items => ParamTy::AnyList,
            Self::Item => ParamTy::Item,
            Self::Added => ParamTy::Added,
            Self::Joined => ParamTy::Joined,
            Self::Ordered => ParamTy::Ordered,
            Self::ComparableList => ParamTy::ComparableList,
            Self::Command => ParamTy::Command,
            Self::Argv => ParamTy::Argv,
            Self::Number => ParamTy::Number,
            Self::Numbers => ParamTy::Numbers,
            Self::JsonData => ParamTy::JsonData,
            Self::ServiceName => ParamTy::ServiceName,
            Self::LaneName => ParamTy::LaneName,
            Self::Fallible => ParamTy::AnyResult,
            Self::Enum => ParamTy::Enum,
            ty => ParamTy::Is(ty.ty(agent)),
        }
    }

    /// The type, in a function of `agent`'s package if any: an [`Agent`](Self::Agent) or a
    /// [`Session`](Self::Session) is of that package's kind.
    fn ty(self, agent: Option<&'static AgentDecl>) -> Type {
        let declared = |made: fn(AgentKind) -> Type| {
            agent.map_or(Type::Unknown, |decl| made(AgentKind::Declared(decl)))
        };
        match self {
            Self::Int => Type::Int,
            Self::Float => Type::Float,
            Self::Bool => Type::Bool,
            // A service or lane is named by its string.
            Self::Str | Self::ServiceName | Self::LaneName => Type::String,
            Self::Duration => Type::Duration,
            Self::Time => Type::Time,
            Self::Weekday => Type::weekday(),
            Self::Env => Type::Map(Box::new(Type::String), Box::new(Type::String)),
            Self::Queue => Type::Queue,
            Self::Priority => Type::priority(),
            Self::Daemon => Type::Daemon,
            Self::OptDaemon => Type::optional(Type::Daemon),
            Self::Nil => Type::Nil,
            Self::OptStr => Type::optional(Type::String),
            Self::OptBool => Type::optional(Type::Bool),
            Self::OptInt => Type::optional(Type::Int),
            Self::StrList => Type::List(Box::new(Type::String)),
            Self::StrListList => Type::List(Box::new(Type::List(Box::new(Type::String)))),
            Self::StrMapList => Type::List(Box::new(Type::Map(
                Box::new(Type::String),
                Box::new(Type::String),
            ))),
            Self::HttpResponse => Type::HttpResponse,
            Self::FsStat => Type::FsStat,
            Self::ProcessResult => Type::ProcessResult,
            Self::Scope => Type::Scope,
            Self::Agent => declared(Type::Agent),
            Self::Session => declared(Type::Session),
            Self::Never => Type::Never,
            Self::FakeAnswer => Type::Result(
                Box::new(Type::String),
                Box::new(Type::Error(ErrorOf::Process)),
            ),
            Self::FakeHttpAnswer => Type::Result(
                Box::new(Type::HttpResponse),
                Box::new(Type::Error(ErrorOf::Http)),
            ),
            Self::Sized
            | Self::AnyMap
            | Self::Key
            | Self::AnyList
            | Self::Item
            | Self::Ordered
            | Self::ComparableList
            | Self::Entries
            | Self::Removed
            | Self::Same
            | Self::Values
            | Self::Keys
            | Self::Command
            | Self::Argv
            | Self::Number
            | Self::Numbers
            | Self::Decoded
            | Self::JsonData
            | Self::Proc
            | Self::Bound
            | Self::Items
            | Self::Added
            | Self::Joined
            | Self::Takes(_)
            | Self::Mapped
            | Self::Found
            | Self::Value
            | Self::Composed
            | Self::Fallible
            | Self::OkValue
            | Self::Enum => Type::Unknown,
        }
    }

    /// The type a signature writes for a `list` or `map` function's, or `fn.compose`'s, list,
    /// map, item, key, return or proc (§14.24, §14.25, §14.21), in its letters: `list[T]`,
    /// `map[K, V]`, `T`, `K`, `proc(x: T) -> U`; `None` for any other type.
    fn higher_written(self) -> Option<&'static str> {
        Some(match self {
            Self::Items | Self::Joined => "list[T]",
            Self::Entries => "map[K, V]",
            Self::Removed => "K",
            Self::Added | Self::Value => "T",
            Self::Takes(shape) => shape.written(),
            Self::Mapped => "list[U]",
            Self::Found | Self::OkValue => "T?",
            Self::Fallible => "result[T, E]",
            Self::Composed => "proc(x: A) -> C",
            _ => return None,
        })
    }
}

/// The proc a `list` function or `fn.compose` takes (§14.24, §14.21), by the shape its
/// parameter writes, whose letters the call's list and procs fill in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shape {
    /// `proc(x: T) -> U`: `list.map`'s `f`, of any one return.
    Each,
    /// `proc(x: T) -> bool`: `list.filter`'s `keep`, and `list.any`'s, `list.all`'s and
    /// `list.find`'s `test`.
    Test,
    /// `proc(x: T) -> K`: `list.sort_by`'s `key`, whose return `sort` orders.
    Key,
    /// `proc(x: A) -> B`: `fn.compose`'s `f`, of one parameter and one return.
    First,
    /// `proc(y: B) -> C`: `fn.compose`'s `g`, which takes what `f` returns.
    Then,
}

impl Shape {
    /// The proc type its parameter writes, in its letters.
    pub(crate) fn written(self) -> &'static str {
        match self {
            Self::Each => "proc(x: T) -> U",
            Self::Test => "proc(x: T) -> bool",
            Self::Key => "proc(x: T) -> K",
            Self::First => "proc(x: A) -> B",
            Self::Then => "proc(y: B) -> C",
        }
    }
}

/// The error a std function gives when it fails (§5.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StdError {
    /// The `Error` of the std package bound as the name: `fs` for `fs.Error`.
    Of(&'static str),
    /// `afkd.Daemon_Error`, what a call of the running daemon gives.
    Daemon,
    /// `afkd.Process_Error`, what a call that runs a program gives (§5.4).
    Process,
    /// `net.Http_Error`, why an http call got no answer (§14.17).
    Http,
}

impl StdError {
    /// Its type: `fs.Error`, `afkd.Daemon_Error`.
    fn ty(self) -> Type {
        Type::Error(match self {
            Self::Of(ns) => ErrorOf::Std(ns),
            Self::Daemon => ErrorOf::Daemon,
            Self::Process => ErrorOf::Process,
            Self::Http => ErrorOf::Http,
        })
    }
}

/// One parameter of a std function.
#[derive(Debug)]
struct StdParam {
    name: &'static str,
    ty: StdTy,
    /// Whether the call's argument is the caller's variable, passed with `mut` (§3.7).
    mutable: bool,
    named_only: bool,
    /// Its default as the language writes it, `10m`, `"failed"`, `nil`; `None` when a call
    /// must pass it.
    default: Option<&'static str>,
    /// What it is, for the lexicon (§14); a defaulted one names its default in backticks.
    description: &'static str,
}

impl StdParam {
    /// This parameter with `text` as its description.
    #[must_use]
    const fn described(self, text: &'static str) -> Self {
        Self {
            description: text,
            ..self
        }
    }
}

/// A prelude or std function (§14).
#[derive(Debug, Clone, Copy)]
pub(crate) struct StdFn {
    /// Its namespace; `None` for the prelude.
    pub(crate) ns: Option<&'static str>,
    /// Its name.
    pub(crate) name: &'static str,
    /// The declared agent kind whose package it is in: an agent package's `session`.
    agent: Option<&'static AgentDecl>,
    params: &'static [StdParam],
    ret: Option<StdTy>,
    /// What it does, in one line, as the reference's §14 words it.
    description: &'static str,
    /// What it returns, in words; empty until described.
    returns: &'static str,
    /// What its error reports when it fails, without the error's type, which the lexicon
    /// prints from [`StdError::ty`]; empty for a function that cannot fail.
    error_messages: &'static str,
    /// The faults it can fail the run with (§4.13), where `<fn>` stands for its qualified
    /// name; [`StdFn::fault_messages`] fills it in.
    faults: &'static [&'static str],
    /// The error it returns in a `result[T, E]` when it fails (§5.4, §7.9): `fs.Error` for
    /// `fs.read_file`'s `result[str, fs.Error]`.
    pub(crate) error: Option<StdError>,
    /// Whether it is also a value of a proc type (§8.1, §14.9): `int.to_str`.
    pub(crate) value: bool,
    /// Whether a call at load runs it (§5.2): it computes from its arguments alone, or reads
    /// what the loading machine gives (`env.get`, `os.platform`, `os.hostname`).
    pub(crate) at_load: bool,
}

impl StdFn {
    /// Its name as a call writes it: `fs.read_file`, `sh`.
    fn qualified(&self) -> String {
        match self.ns {
            Some(ns) => format!("{ns}.{}", self.name),
            None => self.name.to_owned(),
        }
    }

    /// Its faults, with `<fn>` filled in as its qualified name.
    fn fault_messages(&self) -> Vec<String> {
        let name = self.qualified();
        self.faults
            .iter()
            .map(|fault| fault.replace("<fn>", &name))
            .collect()
    }

    /// This function with `text` as what it returns.
    #[must_use]
    const fn giving(self, text: &'static str) -> Self {
        Self {
            returns: text,
            ..self
        }
    }

    /// This function with `text` as what its error reports.
    #[must_use]
    const fn failing_with(self, text: &'static str) -> Self {
        Self {
            error_messages: text,
            ..self
        }
    }

    /// This function with `faults` as the faults it can fail the run with.
    #[must_use]
    const fn faulting(self, faults: &'static [&'static str]) -> Self {
        Self { faults, ..self }
    }

    /// The signature a call binds against, with the text `afk doc` prints for it.
    pub(crate) fn signature(&self) -> Signature {
        Signature {
            written: Some(lexicon::written(self)),
            ..self.bare_signature()
        }
    }

    /// The return types: the `ret`, with the `error` it can fail with as a `result`.
    pub(crate) fn rets(&self) -> Vec<Type> {
        self.ret
            .map(|ret| ret.ty(self.agent))
            .map(|ret| match self.error {
                Some(error) => Type::Result(Box::new(ret), Box::new(error.ty())),
                None => ret,
            })
            .into_iter()
            .collect()
    }

    /// The signature a call binds against, without the text `afk doc` prints for it.
    fn bare_signature(&self) -> Signature {
        let params = self
            .params
            .iter()
            .map(|p| SigParam {
                name: p.name.to_owned(),
                ty: p.ty.param(self.agent),
                mutable: p.mutable,
                named_only: p.named_only,
                presence: if p.default.is_some() {
                    Presence::Default
                } else {
                    Presence::Required
                },
                at: None,
                ty_at: None,
            })
            .collect();
        Signature {
            params,
            rets: self.rets(),
            at: None,
            other: None,
            vars: Vec::new(),
            written: None,
        }
    }

    /// Its type as a value (§8.1), `proc(n: int) -> str` for `int.to_str`; `None` for a
    /// function that is not a value.
    #[must_use]
    pub(crate) fn proc_sig(&self) -> Option<ProcSig> {
        if !self.value {
            return None;
        }
        let sig = self.signature();
        Some(ProcSig {
            params: sig.params.iter().map(SigParam::proc_param).collect(),
            rets: sig.rets,
        })
    }

    /// The type a call gives when its list, map or string argument is `collection`, for a
    /// function whose return type is taken from it: `list.sort`, `list.reverse`,
    /// `list.slice`, `list.unique`, `map.keys` and `map.values`. `None` for every other,
    /// whose signature fixes its type.
    #[must_use]
    pub(crate) fn ret_from(&self, collection: &Type) -> Option<Type> {
        match self.ret? {
            StdTy::Same => Some(match collection {
                Type::Never => Type::Unknown,
                ty => ty.clone(),
            }),
            StdTy::Keys => Some(Type::List(Box::new(match collection {
                Type::Map(key, _) => (**key).clone(),
                _ => Type::Unknown,
            }))),
            StdTy::Values => Some(Type::List(Box::new(match collection {
                Type::Map(_, value) => (**value).clone(),
                _ => Type::Unknown,
            }))),
            StdTy::OkValue => Some(match collection {
                Type::Result(value, _) => Type::optional((**value).clone()),
                _ => Type::Unknown,
            }),
            _ => None,
        }
    }

    /// Whether it gives the value a result holds, as the prelude's `ok(r)` does.
    pub(crate) fn reads_ok_value(&self) -> bool {
        matches!(self.ret, Some(StdTy::OkValue))
    }

    /// Whether it takes a type in brackets before its arguments (§3.7) and returns a value
    /// of it: `json.decode[T](text)` (§14.10).
    pub(crate) fn takes_a_type(&self) -> bool {
        matches!(self.ret, Some(StdTy::Decoded))
    }

    /// Whether it takes a value that must be JSON data (§7.4): `json.encode` (§14.10).
    pub(crate) fn takes_json_data(&self) -> bool {
        self.params.iter().any(|p| matches!(p.ty, StdTy::JsonData))
    }

    /// Whether it gives a proc value of the proc it is passed, less the parameters it sets:
    /// `fn.partial` (§6.6).
    pub(crate) fn binds_a_proc(&self) -> bool {
        matches!(self.ret, Some(StdTy::Bound))
    }

    /// Whether it gives a proc value that runs two procs one after the other: `fn.compose`
    /// (§14.21).
    pub(crate) fn composes_procs(&self) -> bool {
        matches!(self.ret, Some(StdTy::Composed))
    }

    /// Whether it returns the int or float its number argument is, or its list of numbers
    /// holds: `math.abs`, `math.min`, `math.max` and `math.sum` (§14.15).
    pub(crate) fn returns_its_number(&self) -> bool {
        matches!(self.ret, Some(StdTy::Number))
    }

    /// Whether it is for tests only (§14.28): a `test` function, which a test block's body
    /// calls and nothing else may.
    pub(crate) fn only_for_tests(&self) -> bool {
        self.ns == Some(TEST)
    }

    /// Whether a faked test's `test.fake_http` fakes answer it (§19.6): `net.http_get`,
    /// `net.http_post` and `net.http_request`.
    pub(crate) fn answered_by_http_fakes(&self) -> bool {
        self.ns == Some("net") && matches!(self.name, "http_get" | "http_post" | "http_request")
    }

    /// Whether a faked test's file system answers it (§19.6): every `fs` function but the
    /// withables, `fs.temp_dir` and `fs.lock`, and `path.abs` and `path.home`.
    pub(crate) fn answered_by_fake_fs(&self) -> bool {
        match self.ns {
            Some("fs") => !matches!(self.ret, Some(StdTy::Scope)),
            Some("path") => matches!(self.name, "abs" | "home"),
            _ => false,
        }
    }

    /// Whether it draws a random value (§14.20), which is only known at run time.
    pub(crate) fn is_random(&self) -> bool {
        self.ns == Some(RND)
    }

    /// Whether it takes a proc whose shape its call's arguments fill in, or gives a proc value
    /// of such a shape: the `list` functions that call a proc on each item (§14.24) and
    /// `fn.compose` and `fn.partial` (§14.21).
    pub(crate) fn higher(&self) -> bool {
        self.takes().next().is_some() || matches!(self.ret, Some(StdTy::Bound | StdTy::Composed))
    }

    /// Whether it calls the proc it is passed: every higher function but `fn.compose` and
    /// `fn.partial`, which only give a proc value (§14.24).
    pub(crate) fn calls_its_proc(&self) -> bool {
        self.higher() && !matches!(self.ret, Some(StdTy::Composed | StdTy::Bound))
    }

    /// Each of its parameters that takes a proc (§14.24), by its index among its signature's
    /// parameters, with the shape it writes; none for a function that takes no such proc.
    pub(crate) fn takes(&self) -> impl Iterator<Item = (usize, Shape)> + '_ {
        self.params
            .iter()
            .enumerate()
            .filter_map(|(index, p)| match p.ty {
                StdTy::Takes(shape) => Some((index, shape)),
                _ => None,
            })
    }
}

/// A positional parameter a call must pass.
const fn pos(name: &'static str, ty: StdTy) -> StdParam {
    StdParam {
        name,
        ty,
        mutable: false,
        named_only: false,
        default: None,
        description: "",
    }
}

/// A positional parameter a call passes with `mut`, so the function changes the caller's
/// variable (§3.7).
const fn mut_pos(name: &'static str, ty: StdTy) -> StdParam {
    StdParam {
        mutable: true,
        ..pos(name, ty)
    }
}

/// A positional parameter whose default `value` its signature writes.
const fn default(name: &'static str, ty: StdTy, value: &'static str) -> StdParam {
    StdParam {
        default: Some(value),
        ..pos(name, ty)
    }
}

/// A named-only parameter a call must pass.
const fn named(name: &'static str, ty: StdTy) -> StdParam {
    StdParam {
        named_only: true,
        ..pos(name, ty)
    }
}

/// A named-only parameter whose default `value` its signature writes.
const fn named_default(name: &'static str, ty: StdTy, value: &'static str) -> StdParam {
    StdParam {
        named_only: true,
        ..default(name, ty, value)
    }
}

/// `afkd.start/stop/restart/run`'s parameters: the service, then `wait`, which defaults to
/// `false`, `timeout`, which defaults to 10m (§14.3), and [`DAEMON`].
const SERVICE_ACTION: &[StdParam] = &[
    pos("s", StdTy::ServiceName).described(
        "The service's name as a string, its identity as the CLI prints it, or `self`. The \
         plain name reaches the service and every live copy of it, and `\"develop.1\"` one copy.",
    ),
    named_default("wait", StdTy::Bool, "false").described(
        "Whether to wait for the action to complete before returning, `false` by default: the \
         call sends the action and returns `Ok()` at once. `wait=true` on the running service \
         is an error.",
    ),
    named_default("timeout", StdTy::Duration, "10m").described(
        "How long a wait lasts, `10m` by default. It bounds the wait and nothing else: the \
         action is sent first and still goes ahead when the wait times out. A call that does \
         not wait takes none.",
    ),
    DAEMON,
];

/// The failures of the calls built on [`SERVICE_ACTION`] that fail the run (§14.6).
const SERVICE_FAULTS: &[&str] = &[
    "<fn> cannot wait on the running service",
    "<fn>'s timeout cannot be negative",
];

/// What the error of a call built on [`SERVICE_ACTION`] reports (§14.6).
const SERVICE_ERRORS: &str = "Why the action failed: a wait that timed out, with `message` \
     `timed out after 10m` in the timeout's own spelling, a daemon that is quitting \
     (`the daemon is shutting down`), or, over an endpoint, one that is unreachable, refuses \
     the password, has no service by the name or does not answer.";

/// The last parameter of every daemon call: the daemon it reaches, `nil` for the local one
/// over its control socket (§14.3, §14.4).
const DAEMON: StdParam = named_default("daemon", StdTy::OptDaemon, "nil").described(
    "The daemon the call reaches, from `afkd.connect`; `nil` by default, the daemon the code \
     runs on or a script's local daemon.",
);

/// The last parameter of every git function but `clone`: the checkout it acts on, `nil` for
/// the current directory's, a relative path resolved against the current directory (§14.5).
const REPO: StdParam = named_default("repo", StdTy::OptStr, "nil").described(
    "The checkout the call acts on, `nil` by default, the current directory's; a relative \
     path is resolved against the current directory.",
);

/// A std function that acts and gives nothing back, which can fail: its call is a
/// `result[nil, E]`, `Ok()` when it worked and `Err` of `error` when it did not (§5.4).
const fn effect(
    ns: Option<&'static str>,
    name: &'static str,
    params: &'static [StdParam],
    error: StdError,
    description: &'static str,
) -> StdFn {
    StdFn {
        error: Some(error),
        returns: "`Ok()` when it is done",
        ..fun(ns, name, params, Some(StdTy::Nil), description)
    }
}

const fn fun(
    ns: Option<&'static str>,
    name: &'static str,
    params: &'static [StdParam],
    ret: Option<StdTy>,
    description: &'static str,
) -> StdFn {
    StdFn {
        ns,
        name,
        agent: None,
        params,
        ret,
        description,
        returns: "",
        error_messages: "",
        faults: &[],
        error: None,
        value: false,
        at_load: false,
    }
}

/// `f`, run by a call at load too (§5.2).
const fn loads(f: StdFn) -> StdFn {
    StdFn { at_load: true, ..f }
}

/// A place's level on a lane, `Normal` unless it says otherwise (§9.2).
const PRIORITY: StdParam = named_default("priority", StdTy::Priority, "Normal")
    .described("The place's level on the lane, `Normal` by default.");

/// A place's share of a lane within its level, 1 unless it says otherwise (§9.2).
const WEIGHT: StdParam = named_default("weight", StdTy::Int, "1")
    .described("The place's share of the lane within its level, `1` by default.");

/// What a service's `queue heavy(…)` binds its arguments against: the prelude `queue`'s
/// place, without the lane, which the call's callee names (§9.2).
pub(crate) fn queue_place() -> Signature {
    fun(None, "queue", &[PRIORITY, WEIGHT], None, "").bare_signature()
}

/// A pattern call's first parameters: the text it reads, then the named pattern (§14.14).
const RE_READ: &[StdParam] = &[
    pos("s", StdTy::Str).described("The text to search."),
    named("pattern", StdTy::Str).described(
        "The regular expression, in the syntax of Rust's `regex` crate; it matches in time \
         linear in the length of `s`, and has no backreferences or look-around.",
    ),
];

/// A csv decode's parameters: the text, then the named separator, a comma by default
/// (§14.16).
const CSV_DECODE: &[StdParam] = &[
    pos("text", StdTy::Str).described(
        "The CSV text, as RFC 4180 writes it; text over 16 MiB is refused before it is read.",
    ),
    named_default("sep", StdTy::Str, "\",\"").described(
        "The separator between fields, `\",\"` by default: one character other than `\"`, \
         `\\r` and `\\n`.",
    ),
];

/// An http call's `headers` (§14.17).
const HTTP_HEADERS: StdParam = named_default("headers", StdTy::Env, "{ }").described(
    "The request headers, `{ }` by default; sent as given. The `User-Agent` is \
     `afkd/<version>` unless a header sets one, and a `content-type` header replaces the one \
     the body implies.",
);

/// An http call's `timeout` (§14.17).
const HTTP_TIMEOUT: StdParam = named_default("timeout", StdTy::Duration, "30s").described(
    "How long the whole call may take, redirects and the body included, `30s` by default; \
     `0s` gets no answer at all.",
);

/// What an http call returns (§14.17).
const HTTP_RETURNS: &str = "`Ok` of the `net.Http_Response`, whatever its status: a 404 or a 500 \
     is a response, and the caller reads its `status`.";

/// What an http call's error reports (§14.17).
const HTTP_ERRORS: &str = "Why no answer came: the request could not be sent, the host is not \
     in a jail's network list, a redirect failed or more than 10 were followed, or the body \
     is over 16 MiB. It holds no response.";

/// The failure of an http call (§14.17).
const HTTP_FAULTS: &[&str] = &["<fn>'s timeout cannot be negative"];

/// The failure of a csv call whose separator is made at run time (§14.16).
const CSV_FAULTS: &[&str] = &[
    "<fn>: invalid separator \"<sep>\": the separator is one character other than a quote or \
     a line break",
];

/// The proc an agent package makes a conversation with (§9.5).
pub(crate) const SESSION: &str = "session";

/// An agent package's [`SESSION`] (§9.5), as [`agent_fn`] gives it to a declared kind.
const SESSION_FN: StdFn = fun(
    None,
    SESSION,
    &[
        pos("agent", StdTy::Agent).described("The agent of the package's kind to converse with."),
        named_default("key", StdTy::OptStr, "nil").described(
            "The key that names the conversation, `nil` by default, which makes a new one; a \
             key resumes the conversation made under it. A key must not be empty.",
        ),
    ],
    Some(StdTy::Session),
    "makes or resumes a conversation with an agent of the package's kind (§7.5)",
)
.giving("A session with the agent, each of whose turns names its reply type at the call.")
.faulting(&["<fn>: the key is empty"]);

/// The name the checker recognises as meaning [`SESSION`], an error whose hint writes `session`.
pub(crate) const SESSION_OPEN: &str = "session_open";

/// The std package that draws random values (§14.20), whose every value is only known at run
/// time.
const RND: &str = "rnd";

/// The std package of the functions that work on procs: `compose` and `partial` (§14.21).
const FN: &str = "fn";

/// The std package of the functions of lists (§14.24).
const LIST: &str = "list";

/// The std package of the functions of maps (§14.25).
const MAP: &str = "map";

/// The std package that says whether a result is an `Ok` or an `Err` (§14.26).
const RESULT: &str = "result";

/// The std package of the functions only a test calls (§14.28).
const TEST: &str = "test";

/// A `list` function's list and the proc it calls on each item, of `shape`, named `proc`.
const fn over_items(proc: &'static str, shape: Shape, does: &'static str) -> [StdParam; 2] {
    [
        pos("xs", StdTy::Items).described("The list whose items the proc is called on."),
        pos(proc, StdTy::Takes(shape)).described(does),
    ]
}

/// `list.map`'s parameters.
const MAPS: [StdParam; 2] = over_items(
    "f",
    Shape::Each,
    "The proc each item is passed through; it returns one value, whatever its type.",
);

/// `list.filter`'s parameters.
const KEEPS: [StdParam; 2] = over_items(
    "keep",
    Shape::Test,
    "The proc that says whether an item stays; it returns a `bool`.",
);

/// `list.any`'s, `list.all`'s and `list.find`'s parameters.
const TESTS: [StdParam; 2] = over_items(
    "test",
    Shape::Test,
    "The proc each item is tested with; it returns a `bool`.",
);

/// `list.sort_by`'s parameters.
const KEYS: [StdParam; 2] = over_items(
    "key",
    Shape::Key,
    "The proc that gives an item's key, a `str`, an `int` or a `float`, which orders the \
     items as `list.sort` orders a list.",
);

/// `fn.compose`'s parameters.
const COMPOSES: [StdParam; 2] = [
    pos("f", StdTy::Takes(Shape::First))
        .described("The proc that runs first, of one parameter and one return."),
    pos("g", StdTy::Takes(Shape::Then))
        .described("The proc that runs second, on what `f` returned."),
];

/// The failure of a function that calls the proc it is passed (§14.24).
const PROC_FAULTS: &[&str] = &["<the reason the proc fails with>"];

/// Every prelude and std function.
static FUNCTIONS: &[StdFn] = &[
    // §14.1
    StdFn {
        error: Some(StdError::Process),
        ..fun(
            None,
            "sh",
            &[
                pos("cmd", StdTy::Command).described(
                    "The command string, which goes to `/bin/sh -c` as written, so pipes, \
                     `&&`, redirects, globs and `$VARS` work; a `#{…}` in it is ordinary \
                     interpolation and is not quoted.",
                ),
                named_default("timeout", StdTy::Duration, "10m").described(
                    "How long the command may run, `10m` by default. When it runs out the \
                     process group gets SIGTERM, then SIGKILL 10 seconds later, and all else \
                     the command started is stopped with it. A detached command takes none.",
                ),
                named_default("detached", StdTy::Bool, "false").described(
                    "Whether to return as soon as the command is spawned, `false` by default; \
                     the command is never awaited, its output is empty and it is left running. \
                     Otherwise all it starts is stopped when it ends, times out or is \
                     cancelled, and more output is waited for up to 2 seconds after its own \
                     process ends. In a script, or under a daemon that cannot make systemd \
                     scopes, only its process group is stopped.",
                ),
                named_default("capture", StdTy::Bool, "true").described(
                    "Whether to capture the output, `true` by default; `false` streams it to \
                     the run's log only and leaves `stdout` and `stderr` empty.",
                ),
                named_default("cwd", StdTy::Str, "\".\"").described(
                    "The directory the command runs in, `\".\"` by default, resolved against \
                     the current directory.",
                ),
                named_default("env", StdTy::Env, "{ }").described(
                    "Variables to overlay on those already in effect for this call only, `{ }` \
                     by default.",
                ),
            ],
            Some(StdTy::ProcessResult),
            "runs `cmd` in the shell, which reads a `#{…}` in it as shell text, and `afk lint` \
             warns at each (§16.4)",
        )
        .giving(
            "`Ok` of an `afkd.Process_Result` when the command exits 0; `Ok` as soon as it is \
             spawned when it is detached.",
        )
        .failing_with(
            "The command did not exit 0, or could not be spawned, or timed out: its `code`, \
             `message` and `stderr` say how, `127` for a missing program and `-1` for a \
             timeout.",
        )
        .faulting(&["<fn>'s timeout cannot be negative"])
    },
    StdFn {
        error: Some(StdError::Process),
        ..fun(
            None,
            "exec",
            &[
                pos("argv", StdTy::Argv).described(
                    "The program and its arguments: `argv[0]` is looked up on the `PATH`, and \
                     each further item reaches it as exactly one argument, with no shell \
                     reading it.",
                ),
                named_default("timeout", StdTy::Duration, "10m").described(
                    "How long the program may run, `10m` by default. When it runs out the \
                     process group gets SIGTERM, then SIGKILL 10 seconds later, and all else \
                     the program started is stopped with it. A detached program takes none.",
                ),
                named_default("detached", StdTy::Bool, "false").described(
                    "Whether to return as soon as the program is spawned, `false` by default; \
                     it is never awaited, its output is empty and it is left running. \
                     Otherwise all it starts is stopped when it ends, times out or is \
                     cancelled, and more output is waited for up to 2 seconds after its own \
                     process ends. In a script, or under a daemon that cannot make systemd \
                     scopes, only its process group is stopped.",
                ),
                named_default("capture", StdTy::Bool, "true").described(
                    "Whether to capture the output, `true` by default; `false` streams it to \
                     the run's log only and leaves `stdout` and `stderr` empty.",
                ),
                named_default("cwd", StdTy::Str, "\".\"").described(
                    "The directory the program runs in, `\".\"` by default, resolved against \
                     the current directory.",
                ),
                named_default("env", StdTy::Env, "{ }").described(
                    "Variables to overlay on those already in effect for this call only, `{ }` \
                     by default.",
                ),
            ],
            Some(StdTy::ProcessResult),
            "runs `argv[0]` with each further item as one argument, and no shell",
        )
        .giving(
            "`Ok` of an `afkd.Process_Result` when the program exits 0; `Ok` as soon as it is \
             spawned when it is detached.",
        )
        .failing_with(
            "The program did not exit 0, or could not be spawned, or timed out: its `code`, \
             `message` and `stderr` say how, `127` for a missing program and `-1` for a \
             timeout.",
        )
        .faulting(&[
            "<fn>'s command list is empty",
            "<fn>'s timeout cannot be negative",
        ])
    },
    fun(
        None,
        "queue",
        &[
            pos("q", StdTy::Queue).described("The lane whose place the block runs on."),
            PRIORITY,
            WEIGHT,
        ],
        Some(StdTy::Scope),
        "a withable: runs its block on one place of lane `q`, at its `priority=` and \
         `weight=` (§9.4)",
    )
    .giving("An `afkd.Scope`, valid only directly after `with`."),
    fun(
        None,
        "unqueue",
        &[pos("q", StdTy::Queue).described("The lane whose place the run gives back.")],
        Some(StdTy::Scope),
        "a withable: gives back the run's place on lane `q` for its block, and takes it again \
         after (§9.4)",
    )
    .giving("An `afkd.Scope`, valid only directly after `with`."),
    loads(
        fun(
            None,
            "len",
            &[pos("x", StdTy::Sized)
                .described("The list, map or string to measure.")],
            Some(StdTy::Int),
            "the items of a list, the entries of a map, the characters of a string (§2.2)",
        )
        .giving("The number of items, entries or characters, as an `int`."),
    ),
    loads(
        fun(
            None,
            "int",
            &[pos("x", StdTy::Float).described("The float to convert.")],
            Some(StdTy::Int),
            "drops the fraction, rounding toward zero (§2.2)",
        )
        .giving("`x` without its fraction, as an `int`.")
        .faulting(&["int: <x> is outside the 64-bit integer range"]),
    ),
    loads(
        fun(
            None,
            "float",
            &[pos("x", StdTy::Int).described("The int to convert.")],
            Some(StdTy::Float),
            "the nearest double, which is `x` exactly up to 2⁵³",
        )
        .giving("The `float` nearest to `x`."),
    ),
    loads(
        fun(
            None,
            "fail",
            &[default("reason", StdTy::Str, "\"failed\"").described(
                "Why the run fails, `\"failed\"` by default; it is the reason the run ends \
                 with.",
            )],
            Some(StdTy::Never),
            "ends the run with a fault (§4.9); it never returns",
        )
        .giving("Never returns: it ends the run with `reason` as its fault."),
    ),
    fun(
        None,
        "inspect",
        &[
            pos("x", StdTy::Value).described("The value to check, of any type."),
            named_default("want", StdTy::OptStr, "nil").described(
                "The source text `x` must be written as, `nil` by default; `afk test \
                 --update` writes it.",
            ),
        ],
        None,
        "in a test, fails it unless `x` written as source is `want`; `afk test --update` writes \
         `want` (§3.8)",
    )
    .giving("Nothing: it is a statement only."),
    loads(
        fun(
            None,
            "ok",
            &[pos("r", StdTy::Fallible).described("The result to read.")],
            Some(StdTy::OkValue),
            "the `Ok` value of `r`, or `nil` on `Err` (§3.5)",
        )
        .giving("The `Ok` value of `r` as an optional, or `nil` when `r` is an `Err`."),
    ),
    // §14.2
    StdFn {
        error: Some(StdError::Of("fs")),
        ..fun(
            Some("fs"),
            "read_file",
            &[pos("path", StdTy::Str)
                .described("The file to read, relative to the current directory.")],
            Some(StdTy::Str),
            "the file's text; or the error of why it could not be read",
        )
        .giving("`Ok` of the file's text.")
        .failing_with(
            "Why the file could not be read: `no such file`, `permission denied`, `is a \
             directory`, `not UTF-8 text`, or the host's own text.",
        )
    },
    effect(
        Some("fs"),
        "write_file",
        &[
            pos("path", StdTy::Str)
                .described("The file to write, relative to the current directory."),
            pos("text", StdTy::Str).described("The text to write, as UTF-8."),
        ],
        StdError::Of("fs"),
        "writes `text` as the file's whole content",
    )
    .failing_with(
        "Why the file could not be written: `no such directory`, `permission denied`, `is a \
         directory`, or the host's text. A missing parent is never created.",
    ),
    fun(
        Some("fs"),
        "is_file",
        &[pos("path", StdTy::Str).described("The path to test.")],
        Some(StdTy::Bool),
        "whether a regular file is there",
    )
    .giving("`true` when a regular file is at `path`."),
    fun(
        Some("fs"),
        "is_dir",
        &[pos("path", StdTy::Str).described("The path to test.")],
        Some(StdTy::Bool),
        "whether a directory is there",
    )
    .giving("`true` when a directory is at `path`."),
    fun(
        Some("fs"),
        "exists",
        &[pos("path", StdTy::Str).described("The path to test.")],
        Some(StdTy::Bool),
        "whether anything is there",
    )
    .giving("`true` when anything is at `path`."),
    effect(
        Some("fs"),
        "make_dir",
        &[
            pos("path", StdTy::Str).described("The directory to create."),
            named_default("parents", StdTy::Bool, "false").described(
                "Whether to create the missing parents and accept a directory that exists \
                 already, `false` by default.",
            ),
        ],
        StdError::Of("fs"),
        "creates a directory; `parents=true` creates its missing parents and accepts one that \
         exists",
    )
    .failing_with(
        "What stopped it: `directory not found: <path>`, `not a directory: <path>`, `could \
         not create <path>: <reason>`; without `parents`, a directory that exists already or \
         a missing parent.",
    ),
    effect(
        Some("fs"),
        "remove_file",
        &[
            pos("path", StdTy::Str).described("The file to delete."),
            named_default("force", StdTy::Bool, "false").described(
                "Whether a missing file is accepted, `false` by default; a removal that fails \
                 on a file that is there is still an error.",
            ),
        ],
        StdError::Of("fs"),
        "deletes a file; `force=true` accepts one that is missing",
    )
    .failing_with(
        "What stopped it: `file not found: <path>`, `not a file: <path>`, or `could not \
         delete <path>: <reason>`.",
    ),
    effect(
        Some("fs"),
        "remove_dir",
        &[
            pos("path", StdTy::Str).described("The directory to delete."),
            named_default("recursive", StdTy::Bool, "false").described(
                "Whether to delete a tree and not only an empty directory, `false` by default.",
            ),
            named_default("force", StdTy::Bool, "false").described(
                "Whether a missing directory is accepted, `false` by default; a removal that \
                 fails on a directory that is there is still an error.",
            ),
        ],
        StdError::Of("fs"),
        "deletes an empty directory; `recursive=true` deletes a tree, `force=true` accepts one \
         that is missing",
    )
    .failing_with(
        "What stopped it: `directory not found: <path>`, `not a directory: <path>`, or `could \
         not delete <path>: <reason>`.",
    ),
    StdFn {
        error: Some(StdError::Of("fs")),
        ..fun(
            Some("fs"),
            "list_dir",
            &[pos("path", StdTy::Str).described("The directory to list.")],
            Some(StdTy::StrList),
            "the names in the directory, sorted; or the error of why it could not be read",
        )
        .giving(
            "`Ok` of every name in the directory but `.` and `..`, hidden ones too, sorted \
             byte-wise.",
        )
        .failing_with(
            "Why the directory could not be read: `no such directory`, `not a directory`, \
             `permission denied`, `a name in it is not UTF-8`, or the host's text.",
        )
    },
    StdFn {
        error: Some(StdError::Of("fs")),
        ..fun(
            Some("fs"),
            "glob",
            &[pos("pattern", StdTy::Str).described(
                "The pattern, split on `/`: `*` matches any run of characters within one name, \
                 `?` one character, and `**`, a whole name, zero or more directories. None \
                 matches a name that starts with `.` unless the pattern's name does too.",
            )],
            Some(StdTy::StrList),
            "the paths `pattern`'s `*`, `?` and `**` match, sorted; or the error of why the \
             pattern is wrong",
        )
        .giving(
            "`Ok` of the matching paths, sorted byte-wise and each once, relative for a \
             relative pattern; `Ok([ ])` when nothing matches.",
        )
        .failing_with(
            "Why the pattern is wrong: `the pattern is empty`, or `** must be a whole name \
             between separators`; its `path` is the pattern.",
        )
    },
    effect(
        Some("fs"),
        "copy",
        &[
            pos("from", StdTy::Str).described("The file or directory to copy."),
            pos("to", StdTy::Str).described(
                "The copy itself, never a directory to copy into; a directory copy needs a \
                 `to` that does not exist.",
            ),
        ],
        StdError::Of("fs"),
        "copies a file, or a directory whole, to `to`",
    )
    .failing_with(
        "Why it failed, with the `path` of the side that failed: `no such file`, `no such \
         directory`, `already exists`, `is a directory`, `cannot copy a directory into \
         itself`, `from and to are the same file`, `permission denied`, or the host's text.",
    ),
    effect(
        Some("fs"),
        "move",
        &[
            pos("from", StdTy::Str).described("The file or directory to move."),
            pos("to", StdTy::Str).described(
                "Where it goes: a file at `to` is replaced, a directory at `to` never is.",
            ),
        ],
        StdError::Of("fs"),
        "moves a file or a directory to `to`",
    )
    .failing_with(
        "Why it failed, with the `path` of the side that failed: `no such file`, `no such \
         directory`, `already exists`, `is a directory`, `cannot move a directory into \
         itself`, `permission denied`, or the host's text.",
    ),
    effect(
        Some("fs"),
        "append_file",
        &[
            pos("path", StdTy::Str)
                .described("The file to add to; a missing file is created."),
            pos("text", StdTy::Str).described("The text to add at the file's end, as UTF-8."),
        ],
        StdError::Of("fs"),
        "adds `text` at the file's end, creating a missing file",
    )
    .failing_with(
        "Why the text could not be added, as for `fs.write_file`: `no such directory`, \
         `permission denied`, `is a directory`, or the host's text.",
    ),
    StdFn {
        error: Some(StdError::Of("fs")),
        ..fun(
            Some("fs"),
            "stat",
            &[pos("path", StdTy::Str)
                .described("The entry to read, which a link is not followed to.")],
            Some(StdTy::FsStat),
            "the entry's size, modified and changed times and kind; or the error of why it could not be read",
        )
        .giving("`Ok` of an `fs.Stat` of the entry itself.")
        .failing_with(
            "Why there is no entry to describe, as for `fs.read_file`: `no such file` among them.",
        )
    },
    // §14.13
    StdFn {
        error: Some(StdError::Of("fs")),
        ..fun(
            Some("fs"),
            "sha256",
            &[pos("path", StdTy::Str).described("The file to hash.")],
            Some(StdTy::Str),
            "the SHA-256 of the file's bytes; or the error of why it could not be read",
        )
        .giving("`Ok` of the file's SHA-256 as 64 lowercase hex digits.")
        .failing_with("Why the file could not be read, as for `fs.read_file`.")
    },
    effect(
        Some("fs"),
        "symlink",
        &[
            pos("target", StdTy::Str).described(
                "What the link points at, written as given, so a relative target is relative \
                 to the link's own directory.",
            ),
            pos("link", StdTy::Str).described(
                "The link to make; a link already there is replaced, and any other entry \
                 there is an error.",
            ),
        ],
        StdError::Of("fs"),
        "makes `link` a symbolic link to `target`, replacing a link already there",
    )
    .failing_with(
        "Why the link could not be made, with `link` as its `path`: `already exists` for an \
         entry that is not a link, or the host's text.",
    ),
    fun(
        Some("fs"),
        "temp_dir",
        &[],
        Some(StdTy::Scope),
        "a withable: runs its block in a new directory, removed after it",
    )
    .giving(
        "An `afkd.Scope`, valid only directly after `with`: the block runs in a new \
         `temp-<n>` directory under the run's scratch dir.",
    )
    .faulting(&["<fn>: could not create <dir>: <reason>"]),
    fun(
        Some("fs"),
        "lock",
        &[pos("path", StdTy::Str).described(
            "The lock file, created if missing and never truncated; every process that locks \
             the same file waits for it.",
        )],
        Some(StdTy::Scope),
        "a withable: holds an exclusive lock on the file `path` for its block",
    )
    .giving("An `afkd.Scope`, valid only directly after `with`: the block holds the lock.")
    .faulting(&[
        "<fn>: could not open <path>: <reason>",
        "stopped while waiting on lock <path>",
    ]),
    // §14.3
    effect(
        Some("afkd"),
        "start",
        SERVICE_ACTION,
        StdError::Daemon,
        "starts service `s`; completes when it is started",
    )
    .failing_with(SERVICE_ERRORS)
    .faulting(SERVICE_FAULTS),
    effect(
        Some("afkd"),
        "stop",
        SERVICE_ACTION,
        StdError::Daemon,
        "stops service `s`; completes when it is drained and its `on_stop` is done",
    )
    .failing_with(SERVICE_ERRORS)
    .faulting(SERVICE_FAULTS),
    effect(
        Some("afkd"),
        "restart",
        SERVICE_ACTION,
        StdError::Daemon,
        "restarts service `s`; completes when it is started again",
    )
    .failing_with(SERVICE_ERRORS)
    .faulting(SERVICE_FAULTS),
    effect(
        Some("afkd"),
        "run",
        SERVICE_ACTION,
        StdError::Daemon,
        "delivers a run of service `s`; completes when the run is delivered, not finished",
    )
    .failing_with(SERVICE_ERRORS)
    .faulting(SERVICE_FAULTS),
    // §14.4
    effect(
        Some("afkd"),
        "reload",
        &[DAEMON],
        StdError::Daemon,
        "re-reads the config and applies it between runs",
    )
    .failing_with(
        "Why the reload was not asked for: the daemon is quitting, or, over an endpoint, it \
         is unreachable, refuses the password or does not answer.",
    ),
    effect(
        Some("afkd"),
        "quit",
        &[DAEMON],
        StdError::Daemon,
        "quits afkd, which exits 0 for its process manager to start it again",
    )
    .failing_with(
        "Why the quit was not asked for: over an endpoint, the daemon is unreachable, refuses \
         the password or does not answer.",
    ),
    fun(
        Some("afkd"),
        "is_stopping",
        &[],
        Some(StdTy::Bool),
        "whether a stop, a restart or a quit is draining the run",
    )
    .giving(
        "`true` once a stop, a restart or a quit drains the run it is called in, and `false` \
         until then.",
    ),
    StdFn {
        error: Some(StdError::Daemon),
        ..fun(
            Some("afkd"),
            "get_capacity",
            &[
                pos("q", StdTy::LaneName).described(
                    "The lane's name as a string, its identity as for a service, matched as \
                     `afk queue` matches one, case aside.",
                ),
                DAEMON,
            ],
            Some(StdTy::Int),
            "reads lane `q`'s capacity as it is now (§9.3)",
        )
        .giving(
            "`Ok` of the capacity the lane has now: the declared one, or the one last set \
             until a reload or a restart restores it.",
        )
        .failing_with(
            "Why the lane could not be read: its `service` is `\"\"`, and over an endpoint \
             the daemon may be unreachable, refuse the password or not answer.",
        )
    },
    effect(
        Some("afkd"),
        "set_capacity",
        &[
            pos("q", StdTy::LaneName).described(
                "The lane's name as a string, its identity as for a service, matched as \
                 `afk queue` matches one, case aside.",
            ),
            pos("capacity", StdTy::Int).described(
                "The new capacity, 0 to 32; one outside it is a load error when known at load \
                 and the call's error otherwise.",
            ),
            DAEMON,
        ],
        StdError::Daemon,
        "sets lane `q`'s capacity, 0 to 32, in memory (§9.3)",
    )
    .failing_with(
        "Why the capacity was not set: `capacity must be 0 to 32, not <n>`, or over an \
         endpoint the daemon is unreachable, refuses the password or does not answer.",
    ),
    effect(
        Some("afkd"),
        "reset_capacity",
        &[
            pos("q", StdTy::LaneName).described(
                "The lane's name as a string, its identity as for a service, matched as \
                 `afk queue` matches one, case aside.",
            ),
            DAEMON,
        ],
        StdError::Daemon,
        "restores lane `q`'s declared capacity",
    )
    .failing_with(
        "Why the capacity was not restored: over an endpoint, the daemon is unreachable, \
         refuses the password or does not answer.",
    ),
    fun(
        Some("afkd"),
        "connect",
        &[
            pos("endpoint", StdTy::Str).described(
                "The daemon's address as `host[:port]`, a host name or an IP address, port \
                 8788 unless written; an IPv6 address carrying a port is in brackets.",
            ),
            named_default("password", StdTy::OptStr, "nil").described(
                "The password the daemon's endpoint is gated with, `nil` by default, which \
                 dials with none.",
            ),
        ],
        Some(StdTy::Daemon),
        "names the daemon at `endpoint`, `host[:port]`, which each call made with it dials",
    )
    .giving(
        "An `afkd.Daemon` naming the daemon. It dials nothing and never fails: a call made \
         with it dials, and a host that is down is that call's error.",
    ),
    // §14.5
    StdFn {
        error: Some(StdError::Process),
        ..fun(
            Some("git"),
            "fetch",
            &[
                pos("remote", StdTy::Str).described("The remote to fetch from."),
                pos("ref", StdTy::Str).described("The ref to fetch."),
                REPO,
            ],
            Some(StdTy::ProcessResult),
            "`git fetch <remote> <ref>`",
        )
        .giving("`Ok` of an `afkd.Process_Result` when git exits 0.")
        .failing_with(
            "How the fetch did not work: git's `code`, `message` and `stderr`, as for `sh`; a \
             `repo` that is no checkout gives git's own message.",
        )
    },
    StdFn {
        error: Some(StdError::Of("git")),
        ..fun(
            Some("git"),
            "is_merged",
            &[
                pos("commit", StdTy::Str).described("The commit to look for."),
                named("into", StdTy::Str)
                    .described("The revision `commit` must be an ancestor of; it is required."),
                REPO,
            ],
            Some(StdTy::Bool),
            "whether `commit` is an ancestor of `into`",
        )
        .giving(
            "`Ok(true)` when `commit` is reachable from `into`, and `Ok(false)` when it is \
             not.",
        )
        .failing_with(
            "How git ended: `exit status <n>: <git's message>`, as for an unknown revision or \
             outside a repository.",
        )
    },
    fun(
        Some("git"),
        "worktree",
        &[
            pos("rev", StdTy::Str).described(
                "The revision the worktree is cut from; the block's current directory is the \
                 worktree.",
            ),
            REPO,
        ],
        Some(StdTy::Scope),
        "a withable: a throwaway worktree cut from `rev`",
    )
    .giving(
        "An `afkd.Scope`, valid only directly after `with`: the block runs in a worktree \
         that is removed, with its branch, however the block ends.",
    )
    .faulting(&[
        "could not create worktree from '<rev>': the run is inside the worktree <dir> of the \
         same repository; a parallel branch can cut one of its own",
        "could not create worktree from '<rev>': <git's message>",
    ]),
    StdFn {
        error: Some(StdError::Of("git")),
        ..fun(
            Some("git"),
            "rev_parse",
            &[
                pos("rev", StdTy::Str)
                    .described("The revision to name, such as a branch, `HEAD~1` or a tag."),
                REPO,
            ],
            Some(StdTy::Str),
            "the full hash of the object `rev` names; or the error of why git names none",
        )
        .giving("`Ok` of the full hash of the object `rev` names.")
        .failing_with(
            "How git ended: `exit status 128: fatal: Not a valid object name <rev>` for a \
             revision that names none, or git's own message.",
        )
    },
    StdFn {
        error: Some(StdError::Of("git")),
        ..fun(
            Some("git"),
            "current_branch",
            &[REPO],
            Some(StdTy::OptStr),
            "the branch `HEAD` is on, `nil` on a detached head; or the error of why git cannot \
             tell",
        )
        .giving(
            "`Ok` of the branch `HEAD` is on, without its `refs/heads/`, or `Ok(nil)` on a \
             detached head.",
        )
        .failing_with(
            "How git ended, as for `git.rev_parse`: outside a repository, or with git missing.",
        )
    },
    StdFn {
        error: Some(StdError::Of("git")),
        ..fun(
            Some("git"),
            "is_clean",
            &[REPO],
            Some(StdTy::Bool),
            "whether nothing is staged, unstaged or untracked; or the error of why git cannot \
             tell",
        )
        .giving(
            "`Ok(true)` when `git status --porcelain` lists nothing; an ignored file does not \
             count.",
        )
        .failing_with(
            "How git ended, as for `git.rev_parse`: outside a repository, or with git missing.",
        )
    },
    StdFn {
        error: Some(StdError::Of("git")),
        ..fun(
            Some("git"),
            "changed_files",
            &[
                pos("from", StdTy::Str).described("The commit to compare from."),
                named_default("to", StdTy::Str, "\"HEAD\"")
                    .described("The commit to compare to, `\"HEAD\"` by default."),
                REPO,
            ],
            Some(StdTy::StrList),
            "the paths that differ between `from` and `to`; or the error of why git cannot \
             compare them",
        )
        .giving(
            "`Ok` of every path that differs between the two, in git's order and relative to \
             the repository's top; a rename lists both paths and a deleted file is listed.",
        )
        .failing_with(
            "How git ended, as for `git.rev_parse`: an unknown revision, or outside a repository.",
        )
    },
    effect(
        Some("git"),
        "checkout",
        &[
            pos("rev", StdTy::Str).described(
                "The branch or revision to check out; a branch only a remote has is created \
                 to track it.",
            ),
            REPO,
        ],
        StdError::Of("git"),
        "checks out `rev`: its branch, or a detached head at it",
    )
    .failing_with("How git ended, as for `git.rev_parse`, with git's own message."),
    effect(
        Some("git"),
        "reset",
        &[
            pos("rev", StdTy::Str).described("The revision to move the current branch to."),
            named_default("hard", StdTy::Bool, "false").described(
                "Whether to reset the working tree too, `false` by default, which leaves it.",
            ),
            REPO,
        ],
        StdError::Of("git"),
        "moves the current branch and the index to `rev`; `hard=true` the working tree too",
    )
    .failing_with("How git ended, as for `git.rev_parse`, with git's own message."),
    effect(
        Some("git"),
        "rebase",
        &[
            pos("onto", StdTy::Str)
                .described("The revision to replay the current branch's commits onto."),
            REPO,
        ],
        StdError::Of("git"),
        "replays the current branch's commits onto `onto`; a rebase that stops is aborted",
    )
    .failing_with(
        "How git ended, with git's own message; a rebase that stopped, as on a conflict, was \
         aborted first, and one already in progress is refused.",
    ),
    effect(
        Some("git"),
        "add",
        &[
            pos("paths", StdTy::StrList).described(
                "The paths to stage, a removed file's removal included; `[ \".\" ]` stages \
                 everything under the current directory and an empty list stages nothing.",
            ),
            REPO,
        ],
        StdError::Of("git"),
        "stages `paths`, their removals included",
    )
    .failing_with("How git ended, as for `git.rev_parse`, with git's own message."),
    effect(
        Some("git"),
        "commit",
        &[
            pos("message", StdTy::Str).described("The commit message."),
            REPO,
        ],
        StdError::Of("git"),
        "commits what is staged with `message`",
    )
    .failing_with(
        "How git ended, with git's own message; nothing staged is an error, `exit status 1: \
         On branch main` and the rest of git's status.",
    ),
    effect(
        Some("git"),
        "push",
        &[
            pos("remote", StdTy::Str).described("The remote to push to."),
            pos("ref", StdTy::Str).described(
                "What to push, one word that may be a refspec such as `\"HEAD:refs/heads/main\"`.",
            ),
            named_default("force", StdTy::Bool, "false").described(
                "Whether to overwrite what is there, `false` by default; `true` pushes with \
                 `--force`.",
            ),
            REPO,
        ],
        StdError::Of("git"),
        "pushes `ref` to `remote`; `force=true` overwrites what is there",
    )
    .failing_with("How git ended, with git's own message, such as a refused push."),
    effect(
        Some("git"),
        "clone",
        &[
            pos("url", StdTy::Str).described("The repository to clone."),
            pos("dir", StdTy::Str).described(
                "The directory to clone into, relative to the current directory; it must be \
                 missing or empty.",
            ),
        ],
        StdError::Of("git"),
        "clones `url` into the new directory `dir`",
    )
    .failing_with("How git ended, with git's own message."),
    // §14.6
    loads(
        fun(
            Some("env"),
            "get",
            &[pos("name", StdTy::Str).described("The name of the environment variable to read.")],
            Some(StdTy::OptStr),
            "the daemon's variable `name`; `nil` when it is unset, `\"\"` when it is empty",
        )
        .giving(
            "The variable's value, `\"\"` when it is empty and `nil` when it is unset. A jailed \
             block reads the jail's environment.",
        )
        .faulting(&["the environment variable <name> is not valid unicode"]),
    ),
    fun(
        Some("env"),
        "vars",
        &[pos("vars", StdTy::Env).described(
            "The variables to overlay, by name; an inner overlay wins over an outer one.",
        )],
        Some(StdTy::Scope),
        "a withable: overlays `vars` on the child processes' environment for its block",
    )
    .giving(
        "An `afkd.Scope`, valid only directly after `with`: the commands and agents of the \
         block see the overlay, which leaving the block removes.",
    ),
    // §14.8
    fun(
        Some("time"),
        "sleep",
        &[pos("d", StdTy::Duration).described(
            "How long to wait; a stop of the service or a drain of the daemon wakes it at \
             once, which is not a fault.",
        )],
        None,
        "waits `d`; a statement only",
    )
    .giving("Nothing: it is a statement only.")
    .faulting(&["<fn>'s duration cannot be negative"]),
    fun(
        Some("time"),
        "now",
        &[],
        Some(StdTy::Time),
        "reads the clock",
    )
    .giving("The current moment as a `time.Time`, holding a monotonic reading."),
    fun(
        Some("time"),
        "since",
        &[pos("t", StdTy::Time).described("The moment to measure from.")],
        Some(StdTy::Duration),
        "how long ago `t` was read",
    )
    .giving(
        "The time elapsed since `t`, rounded half up to the millisecond and never negative.",
    ),
    loads(
        fun(
            Some("time"),
            "to_unix",
            &[pos("t", StdTy::Time).described("The moment to convert.")],
            Some(StdTy::Int),
            "the whole seconds from 1970-01-01T00:00:00 UTC to `t`",
        )
        .giving("The whole seconds from 1970-01-01T00:00:00 UTC to `t`, as an `int`."),
    ),
    loads(
        fun(
            Some("time"),
            "from_unix",
            &[pos("seconds", StdTy::Int).described(
                "The whole seconds from 1970-01-01T00:00:00 UTC, -377705023201 to 253402207200.",
            )],
            Some(StdTy::Time),
            "the time `seconds` whole seconds from 1970-01-01T00:00:00 UTC",
        )
        .giving("The `time.Time` `seconds` after the Unix epoch, holding no monotonic reading.")
        .faulting(&["<fn>'s seconds must be -377705023201 to 253402207200, not <n>"]),
    ),
    fun(
        Some("time"),
        "today",
        &[],
        Some(StdTy::Time),
        "the first second of today's date in the daemon's zone, its midnight",
    )
    .giving(
        "The first second of today's date in the run's zone, its midnight, or where a change \
         of offset skips midnight the first second after it.",
    ),
    loads(
        fun(
            Some("time"),
            "add",
            &[
                pos("t", StdTy::Time).described("The moment to move."),
                pos("d", StdTy::Duration).described(
                    "How far to move it, back when negative; a day is `24h` of elapsed time.",
                ),
            ],
            Some(StdTy::Time),
            "`t` moved by `d`, back when `d` is negative",
        )
        .giving(
            "The `time.Time` `d` after `t`; its wall reading moves by `d`'s whole seconds, \
             rounded down.",
        )
        .faulting(&["<fn>'s result must be -377705023201 to 253402207200 seconds, not <n>"]),
    ),
    loads(
        fun(
            Some("time"),
            "weekday",
            &[pos("t", StdTy::Time).described("The moment to read.")],
            Some(StdTy::Weekday),
            "`t`'s day of the week in the daemon's zone, `Mon` to `Sun`",
        )
        .giving("The `time.Weekday` of `t` in the run's zone, Monday first."),
    ),
    loads(
        fun(
            Some("time"),
            "format",
            &[
                pos("t", StdTy::Time).described("The moment to write."),
                pos("layout", StdTy::Str).described(
                    "The strftime layout, as `date +FORMAT` writes it; any other character is \
                     written as it is, and a `%` that names no conversion too.",
                ),
            ],
            Some(StdTy::Str),
            "`t` written by the strftime `layout` in the daemon's zone",
        )
        .giving("The text of `t` in the run's zone as `layout` writes it; it cannot fail."),
    ),
    StdFn {
        error: Some(StdError::Of("time")),
        ..loads(
            fun(
                Some("time"),
                "parse",
                &[
                    pos("text", StdTy::Str).described(
                        "The text to read, with the whitespace around it trimmed; the whole of \
                         it must match `layout`.",
                    ),
                    pos("layout", StdTy::Str).described(
                        "The strftime layout the text is read by; it must give a date.",
                    ),
                ],
                Some(StdTy::Time),
                "the time `text` names when read by the strftime `layout`; or the error of why it \
                 names none",
            )
            .giving(
                "`Ok` of the `time.Time` the text names; a time of day left out is midnight, and \
                 fractions of a second are dropped.",
            )
            .failing_with(
                "Why the text names no time, as `message`: `cannot read \"<text>\" as \
                 \"<layout>\": <why>`, with the parser's own reason.",
            ),
        )
    },
    loads(
        fun(
            Some("time"),
            "to_str",
            &[pos("t", StdTy::Time).described("The moment to write.")],
            Some(StdTy::Str),
            "`t` as text: RFC 3339 in the run's zone, with whole seconds",
        )
        .giving("`t` as RFC 3339 in the run's zone with whole seconds, which cannot fail."),
    ),
    // §14.9
    StdFn {
        error: Some(StdError::Of("int")),
        ..loads(
            fun(
                Some("int"),
                "from_str",
                &[pos("s", StdTy::Str).described(
                    "The text to read, trimmed first: decimal ASCII digits with an optional \
                     sign and `_` between digits.",
                )],
                Some(StdTy::Int),
                "`s` as an `int`; or the error of why it is not one",
            )
            .giving("`Ok` of the whole number the text is.")
            .failing_with(
                "Why the text is not an `int`, as `message`: `not a number`, or `out of range` \
                 for one outside the 64-bit range.",
            ),
        )
    },
    StdFn {
        value: true,
        ..loads(
            fun(
                Some("int"),
                "to_str",
                &[pos("n", StdTy::Int).described("The number to write.")],
                Some(StdTy::Str),
                "`n` as text: its decimal digits, with a `-` before a negative one",
            )
            .giving("The text of `n`, which cannot fail."),
        )
    },
    StdFn {
        error: Some(StdError::Of("float")),
        ..loads(
            fun(
                Some("float"),
                "from_str",
                &[pos("s", StdTy::Str).described(
                    "The text to read, trimmed first: digits with an optional fraction and \
                     exponent; `nan`, `inf` and hex are not numbers.",
                )],
                Some(StdTy::Float),
                "`s` as a `float`; or the error of why it is not one",
            )
            .giving("`Ok` of the number the text is.")
            .failing_with(
                "Why the text is not a `float`, as `message`: `not a number`, or `out of range` \
                 for one too large for a double.",
            ),
        )
    },
    StdFn {
        value: true,
        ..loads(
            fun(
                Some("float"),
                "to_str",
                &[pos("x", StdTy::Float).described("The number to write.")],
                Some(StdTy::Str),
                "`x` as text: the shortest decimal that reads back as the same value, never \
                 with an exponent and always with a `.`: `2.0`, `0.92`, `1250.5`",
            )
            .giving("The text of `x`, which cannot fail."),
        )
    },
    StdFn {
        error: Some(StdError::Of("bool")),
        ..loads(
            fun(
                Some("bool"),
                "from_str",
                &[pos("s", StdTy::Str).described(
                    "The text to read, trimmed first; the whole of it must be `true` or \
                     `false`, spelled as the literals are.",
                )],
                Some(StdTy::Bool),
                "`s` as a `bool`; or the error of why it is not one",
            )
            .giving("`Ok` of the `bool` the text spells.")
            .failing_with("Why the text is not a `bool`, as `message`: `not a bool`."),
        )
    },
    StdFn {
        value: true,
        ..loads(
            fun(
                Some("bool"),
                "to_str",
                &[pos("b", StdTy::Bool).described("The flag to write.")],
                Some(StdTy::Str),
                "`b` as text: `true` or `false`",
            )
            .giving("`\"true\"` or `\"false\"`, which cannot fail."),
        )
    },
    loads(
        fun(
            Some("bool"),
            "parse_str",
            &[pos("s", StdTy::Str).described(
                "The text to read, trimmed first: `true`, `t`, `yes`, `y`, `on` or `1`, or \
                 `false`, `f`, `no`, `n`, `off` or `0`, in any ASCII case.",
            )],
            Some(StdTy::OptBool),
            "`s` read as a flag, such as `yes` or `OFF`; `nil` when it is not one",
        )
        .giving("The flag the text writes, or `nil` when it holds none."),
    ),
    // §14.27
    loads(
        fun(
            Some("duration"),
            "to_str",
            &[pos("d", StdTy::Duration).described("The duration to write.")],
            Some(StdTy::Str),
            "`d` as text, in at most its two largest units",
        )
        .giving("The text of `d`, which cannot fail."),
    ),
    // §14.10
    StdFn {
        error: Some(StdError::Of("json")),
        ..loads(
            fun(
                Some("json"),
                "decode",
                &[pos("text", StdTy::Str).described(
                    "One JSON value (RFC 8259) with only whitespace around it, at most 16 MiB \
                     and nested at most 128 levels deep.",
                )],
                Some(StdTy::Decoded),
                "the whole of `text` as a value of type `T`; or the error of where it falls short \
                 of `T`",
            )
            .giving(
                "`Ok` of the value as a `T`, the type written in brackets; `Ok(nil)` for a \
                 `null` where `T` is optional.",
            )
            .failing_with(
                "Where the text falls short of `T`: its `path` is the place, such as \
                 `items[0].id`, and its `message` says why, such as `[1].reason is missing, \
                 not a string` or `invalid JSON: …`.",
            ),
        )
    },
    loads(
        fun(
            Some("json"),
            "encode",
            &[
                pos("value", StdTy::JsonData).described(
                    "The value to write, JSON data: a `str`, `int`, `float`, `bool`, an enum, a \
                     struct, or a `list`, `map` or optional of them.",
                ),
                named_default("indent", StdTy::Bool, "false").described(
                    "Whether to write two spaces per level and one member or item per line, \
                     `false` by default, which writes no whitespace at all.",
                ),
            ],
            Some(StdTy::Str),
            "the JSON text of `value`, with no whitespace, or with `indent` two spaces per level \
             and one member or item per line",
        )
        .giving("The JSON text of `value`, which cannot fail and ends with no newline."),
    ),
    // §14.11
    fun(
        Some("io"),
        "read_line",
        &[default("prompt", StdTy::Str, "\"\"").described(
            "The text shown on stderr first, as it is and with no newline added; `\"\"` by \
             default, which writes nothing.",
        )],
        Some(StdTy::OptStr),
        "shows `prompt`, then reads one line the user types; `nil` at the end of input",
    )
    .giving(
        "The line typed, without its line end; `nil` at the end of input, and at once in a \
         service run, which has no user.",
    ),
    fun(
        Some("io"),
        "print",
        &[pos("text", StdTy::Str).described("The text to write, as it is.")],
        None,
        "writes `text` to stdout as it is",
    )
    .giving("Nothing: it is a statement only."),
    fun(
        Some("io"),
        "println",
        &[default("text", StdTy::Str, "\"\"").described(
            "The text to write before the newline, `\"\"` by default, which writes an empty \
             line.",
        )],
        None,
        "writes `text` and a newline to stdout",
    )
    .giving("Nothing: it is a statement only."),
    fun(
        Some("io"),
        "eprintln",
        &[default("text", StdTy::Str, "\"\"").described(
            "The text to write before the newline, `\"\"` by default, which writes an empty \
             line.",
        )],
        None,
        "writes `text` and a newline to stderr",
    )
    .giving("Nothing: it is a statement only."),
    // §14.12
    loads(
        fun(
            Some("os"),
            "platform",
            &[],
            Some(StdTy::Str),
            "the system afkd was built for: `\"linux\"`, `\"macos\"` or `\"windows\"`",
        )
        .giving("`\"linux\"`, `\"macos\"` or `\"windows\"`."),
    ),
    loads(
        fun(
            Some("os"),
            "hostname",
            &[],
            Some(StdTy::Str),
            "the machine's name",
        )
        .giving("The machine's name."),
    ),
    fun(
        Some("os"),
        "which",
        &[pos("name", StdTy::Str).described("The program to look for on the `PATH`.")],
        Some(StdTy::OptStr),
        "the path of program `name` on `PATH`; `nil` when it is not there",
    )
    .giving("The path of the program, or `nil` when it is not on the `PATH`."),
    // §14.14
    StdFn {
        error: Some(StdError::Of("re")),
        ..loads(
            fun(
                Some("re"),
                "match",
                RE_READ,
                Some(StdTy::Bool),
                "whether `pattern` matches anywhere in `s`; or the error of why the pattern is \
                 invalid",
            )
            .giving(
                "`Ok(true)` when the pattern matches anywhere in `s`; `^` and `$` anchor it to \
                 the start and the end.",
            )
            .failing_with(
                "Why the pattern is invalid, as `message`: `invalid pattern \"<pattern>\" at \
                 character <n>: <what>`, or `the pattern compiles past the 10 MiB size limit`.",
            ),
        )
    },
    StdFn {
        error: Some(StdError::Of("re")),
        ..loads(
            fun(
                Some("re"),
                "find_all",
                RE_READ,
                Some(StdTy::StrList),
                "every match in `s`, or its first group's text when the pattern has a group; or \
                 the error of why the pattern is invalid",
            )
            .giving(
                "`Ok` of each whole match from left to right, or each match's group 1 when the \
                 pattern has a capturing group, `\"\"` where the group took no part.",
            )
            .failing_with(
                "Why the pattern is invalid, as `message`: `invalid pattern \"<pattern>\" at \
                 character <n>: <what>`, or `the pattern compiles past the 10 MiB size limit`.",
            ),
        )
    },
    StdFn {
        error: Some(StdError::Of("re")),
        ..loads(
            fun(
                Some("re"),
                "replace",
                &[
                    pos("s", StdTy::Str).described("The text to search."),
                    named("pattern", StdTy::Str).described(
                        "The regular expression, in the syntax of Rust's `regex` crate, with no \
                         backreferences or look-around.",
                    ),
                    named("replacement", StdTy::Str).described(
                        "What each match is replaced by: `$1` and `${1}` write group 1's text, \
                         `$name` that of the group `(?P<name>…)` names, and `$$` a `$`.",
                    ),
                ],
                Some(StdTy::Str),
                "`s` with every match replaced, `$1` naming a group; or the error of why the \
                 pattern is invalid",
            )
            .giving("`Ok` of `s` with every match replaced.")
            .failing_with(
                "Why the pattern is invalid, as `message`: `invalid pattern \"<pattern>\" at \
                 character <n>: <what>`, or `the pattern compiles past the 10 MiB size limit`.",
            ),
        )
    },
    // §14.15
    loads(
        fun(
            Some("math"),
            "round",
            &[
                pos("x", StdTy::Float).described("The number to round."),
                named_default("places", StdTy::Int, "0").described(
                    "How many decimals to keep, `0` by default; it cannot be negative.",
                ),
            ],
            Some(StdTy::Float),
            "`x` rounded half away from zero to `places` decimals",
        )
        .giving("`x` rounded half away from zero to `places` decimals, as a `float`.")
        .faulting(&["<fn>: places cannot be negative, found <n>"]),
    ),
    loads(
        fun(
            Some("math"),
            "floor",
            &[pos("x", StdTy::Float).described("The number to round down.")],
            Some(StdTy::Float),
            "the greatest whole number not above `x`",
        )
        .giving("The greatest whole number not above `x`, as a `float`."),
    ),
    loads(
        fun(
            Some("math"),
            "ceil",
            &[pos("x", StdTy::Float).described("The number to round up.")],
            Some(StdTy::Float),
            "the least whole number not below `x`",
        )
        .giving("The least whole number not below `x`, as a `float`."),
    ),
    loads(
        fun(
            Some("math"),
            "abs",
            &[pos("x", StdTy::Number).described("An `int` or a `float`.")],
            Some(StdTy::Number),
            "`x` without its sign, an `int` for an `int` and a `float` for a `float`",
        )
        .giving("`x` without its sign: an `int` for an `int` and a `float` for a `float`.")
        .faulting(&["<fn>: integer overflow"]),
    ),
    loads(
        fun(
            Some("math"),
            "pow",
            &[
                pos("x", StdTy::Float).described("The base."),
                pos("y", StdTy::Float).described("The exponent."),
            ],
            Some(StdTy::Float),
            "`x` to the power `y`",
        )
        .giving("`x` to the power `y`, as a `float`.")
        .faulting(&[
            "<fn>: <x> to the power <y> is not a real number",
            "<fn>: float overflow",
            "<fn>: division by zero",
        ]),
    ),
    loads(
        fun(
            Some("math"),
            "min",
            &[pos("xs", StdTy::Numbers).described("A `list[int]` or a `list[float]`.")],
            Some(StdTy::Number),
            "the least item of a `list[int]` or a `list[float]`, the first of equals",
        )
        .giving("The least item, an `int` for a `list[int]` and a `float` for a `list[float]`.")
        .faulting(&["<fn>: the list is empty"]),
    ),
    loads(
        fun(
            Some("math"),
            "max",
            &[pos("xs", StdTy::Numbers).described("A `list[int]` or a `list[float]`.")],
            Some(StdTy::Number),
            "the greatest item of a `list[int]` or a `list[float]`, the first of equals",
        )
        .giving("The greatest item, an `int` for a `list[int]` and a `float` for a `list[float]`.")
        .faulting(&["<fn>: the list is empty"]),
    ),
    loads(
        fun(
            Some("math"),
            "sum",
            &[pos("xs", StdTy::Numbers).described("A `list[int]` or a `list[float]`.")],
            Some(StdTy::Number),
            "the items of a `list[int]` or a `list[float]` added from left to right; `0` or `0.0` \
             when it is empty",
        )
        .giving(
            "The total, an `int` for a `list[int]` and a `float` for a `list[float]`; `0` or \
             `0.0` for an empty list.",
        )
        .faulting(&["<fn>: integer overflow", "<fn>: float overflow"]),
    ),
    // §14.16
    StdFn {
        error: Some(StdError::Of("csv")),
        ..loads(
            fun(
                Some("csv"),
                "decode",
                CSV_DECODE,
                Some(StdTy::StrMapList),
                "each row after the header as a map from the header's names to its fields; or the \
                 error of where the text is not CSV",
            )
            .giving(
                "`Ok` of one map per row after the header, from the header's names to the row's \
                 fields; empty text or a header alone gives `Ok([])`.",
            )
            .failing_with(
                "Where the text is not CSV: its `line` and `column`, counted from 1, say where \
                 the first fault starts, and its `message` says where and what.",
            )
            .faulting(CSV_FAULTS),
        )
    },
    StdFn {
        error: Some(StdError::Of("csv")),
        ..loads(
            fun(
                Some("csv"),
                "decode_rows",
                CSV_DECODE,
                Some(StdTy::StrListList),
                "every row as its fields, the first row included; or the error of where the text \
                 is not CSV",
            )
            .giving(
                "`Ok` of every row as a list of its fields, the first row included; empty text \
                 gives `Ok([])`.",
            )
            .failing_with(
                "Where the text is not CSV: its `line` and `column`, counted from 1, say where \
                 the first fault starts, and its `message` says where and what.",
            )
            .faulting(CSV_FAULTS),
        )
    },
    loads(
        fun(
            Some("csv"),
            "encode",
            &[
                pos("rows", StdTy::StrListList)
                    .described("The rows to write, each a list of its fields."),
                named_default("sep", StdTy::Str, "\",\"").described(
                    "The separator between fields, `\",\"` by default: one character other \
                     than `\"`, `\\r` and `\\n`.",
                ),
            ],
            Some(StdTy::Str),
            "the rows as CSV text, each ending in `\\n`, a field quoted where it holds the \
             separator, a `\"`, a `\\r` or a `\\n`",
        )
        .giving("The CSV text, each row ending in `\\n`; it cannot fail.")
        .faulting(CSV_FAULTS),
    ),
    // §14.17
    StdFn {
        error: Some(StdError::Http),
        ..fun(
            Some("net"),
            "http_get",
            &[
                pos("url", StdTy::Str).described(
                    "The URL, sent as written with each space and each byte past ASCII \
                     percent-encoded.",
                ),
                HTTP_HEADERS,
                HTTP_TIMEOUT,
            ],
            Some(StdTy::HttpResponse),
            "the response to a `GET` of `url`; or the error of why no answer came",
        )
        .giving(HTTP_RETURNS)
        .failing_with(HTTP_ERRORS)
        .faulting(HTTP_FAULTS)
    },
    StdFn {
        error: Some(StdError::Http),
        ..fun(
            Some("net"),
            "http_post",
            &[
                pos("url", StdTy::Str).described(
                    "The URL, sent as written with each space and each byte past ASCII \
                     percent-encoded.",
                ),
                pos("body", StdTy::Str).described(
                    "The body, always sent; it goes out as `application/json` when it parses \
                     as one JSON value and as `text/plain; charset=utf-8` otherwise.",
                ),
                HTTP_HEADERS,
                HTTP_TIMEOUT,
            ],
            Some(StdTy::HttpResponse),
            "the response to a `POST` of `body` to `url`, sent as JSON when it parses as JSON; \
             or the error of why no answer came",
        )
        .giving(HTTP_RETURNS)
        .failing_with(HTTP_ERRORS)
        .faulting(HTTP_FAULTS)
    },
    StdFn {
        error: Some(StdError::Http),
        ..fun(
            Some("net"),
            "http_request",
            &[
                pos("method", StdTy::Str).described(
                    "The HTTP method, upper-cased before it is sent; any method is sent, \
                     `PURGE` and `REPORT` too.",
                ),
                pos("url", StdTy::Str).described(
                    "The URL, sent as written with each space and each byte past ASCII \
                     percent-encoded.",
                ),
                named_default("body", StdTy::Str, "\"\"").described(
                    "The body, `\"\"` by default, which sends no body and no content type.",
                ),
                HTTP_HEADERS,
                HTTP_TIMEOUT,
            ],
            Some(StdTy::HttpResponse),
            "the response to a request of any `method` to `url`; or the error of why no answer \
             came",
        )
        .giving(HTTP_RETURNS)
        .failing_with(HTTP_ERRORS)
        .faulting(HTTP_FAULTS)
    },
    // §14.18
    loads(
        fun(
            Some("path"),
            "join",
            &[pos("parts", StdTy::StrList).described("The parts to join.")],
            Some(StdTy::Str),
            "`parts` joined by one separator each, empty parts dropped and no separator doubled \
             where two parts meet",
        )
        .giving("The joined path."),
    ),
    loads(
        fun(
            Some("path"),
            "base",
            &[pos("p", StdTy::Str).described("The path to read.")],
            Some(StdTy::Str),
            "the last name in `p`, trailing separators ignored",
        )
        .giving("The last name in `p`."),
    ),
    loads(
        fun(
            Some("path"),
            "dir",
            &[pos("p", StdTy::Str).described("The path to read.")],
            Some(StdTy::Str),
            "`p` without its last name; `\".\"` when it has no directory",
        )
        .giving("`p` without its last name, or `\".\"` when it has no directory."),
    ),
    loads(
        fun(
            Some("path"),
            "ext",
            &[pos("p", StdTy::Str).described("The path to read.")],
            Some(StdTy::Str),
            "the last name's extension from its last `.`, or `\"\"`",
        )
        .giving("The last name's extension from its last `.`, or `\"\"` when it has none."),
    ),
    fun(
        Some("path"),
        "abs",
        &[pos("p", StdTy::Str).described("The path to make absolute.")],
        Some(StdTy::Str),
        "`p` joined onto the current directory, or `p` when it is absolute",
    )
    .giving("`p` joined onto the current directory, or `p` itself when it is absolute."),
    fun(
        Some("path"),
        "home",
        &[],
        Some(StdTy::OptStr),
        "the daemon's home directory; `nil` when it is unset or empty",
    )
    .giving("The daemon's home directory, or `nil` when it is unset or empty."),
    // §14.19
    loads(
        fun(
            Some("str"),
            "split",
            &[
                pos("s", StdTy::Str).described("The text to cut."),
                pos("sep", StdTy::Str).described(
                    "What to cut at, dropped from the result; `\"\"` cuts it into its \
                     characters.",
                ),
            ],
            Some(StdTy::StrList),
            "`s` cut at every `sep`, which is dropped; its characters when `sep` is `\"\"`",
        )
        .giving("The pieces of `s` between the occurrences of `sep`."),
    ),
    loads(
        fun(
            Some("str"),
            "join",
            &[
                pos("xs", StdTy::StrList).described("The strings to join."),
                pos("sep", StdTy::Str).described("What goes between each two strings."),
            ],
            Some(StdTy::Str),
            "the strings of `xs` with `sep` between each two",
        )
        .giving("The strings of `xs` with `sep` between each two."),
    ),
    loads(
        fun(
            Some("str"),
            "lines",
            &[pos("s", StdTy::Str).described("The text to cut into lines.")],
            Some(StdTy::StrList),
            "the lines of `s`, each without its `\\n` or `\\r\\n`; no empty last line after a final \
             line end",
        )
        .giving(
            "The lines of `s`, each without its line end and with no empty last line after a \
             final one.",
        ),
    ),
    loads(
        fun(
            Some("str"),
            "trim",
            &[pos("s", StdTy::Str).described("The text to trim.")],
            Some(StdTy::Str),
            "`s` without the whitespace at either end",
        )
        .giving("`s` without the whitespace at either end."),
    ),
    loads(
        fun(
            Some("str"),
            "trim_start",
            &[pos("s", StdTy::Str).described("The text to trim.")],
            Some(StdTy::Str),
            "`s` without the whitespace at its start",
        )
        .giving("`s` without the whitespace at its start."),
    ),
    loads(
        fun(
            Some("str"),
            "trim_end",
            &[pos("s", StdTy::Str).described("The text to trim.")],
            Some(StdTy::Str),
            "`s` without the whitespace at its end",
        )
        .giving("`s` without the whitespace at its end."),
    ),
    loads(
        fun(
            Some("str"),
            "replace",
            &[
                pos("s", StdTy::Str).described("The text to change."),
                pos("old", StdTy::Str).described("What to replace, wherever it occurs."),
                pos("new", StdTy::Str).described("What each occurrence becomes."),
            ],
            Some(StdTy::Str),
            "`s` with every `old` replaced by `new`, left to right",
        )
        .giving("`s` with every `old` replaced by `new`, left to right."),
    ),
    loads(
        fun(
            Some("str"),
            "contains",
            &[
                pos("s", StdTy::Str).described("The text to search."),
                pos("sub", StdTy::Str).described("The text to look for."),
            ],
            Some(StdTy::Bool),
            "whether `sub` occurs in `s`",
        )
        .giving("`true` when `sub` occurs in `s`."),
    ),
    loads(
        fun(
            Some("str"),
            "starts_with",
            &[
                pos("s", StdTy::Str).described("The text to test."),
                pos("prefix", StdTy::Str).described("The text it may begin with."),
            ],
            Some(StdTy::Bool),
            "whether `s` begins with `prefix`",
        )
        .giving("`true` when `s` begins with `prefix`."),
    ),
    loads(
        fun(
            Some("str"),
            "ends_with",
            &[
                pos("s", StdTy::Str).described("The text to test."),
                pos("suffix", StdTy::Str).described("The text it may end with."),
            ],
            Some(StdTy::Bool),
            "whether `s` ends with `suffix`",
        )
        .giving("`true` when `s` ends with `suffix`."),
    ),
    loads(
        fun(
            Some("str"),
            "lower",
            &[pos("s", StdTy::Str).described("The text to change.")],
            Some(StdTy::Str),
            "`s` in lower case, by Unicode's case mapping",
        )
        .giving("`s` in lower case, by Unicode's case mapping."),
    ),
    loads(
        fun(
            Some("str"),
            "upper",
            &[pos("s", StdTy::Str).described("The text to change.")],
            Some(StdTy::Str),
            "`s` in upper case, by Unicode's case mapping",
        )
        .giving("`s` in upper case, by Unicode's case mapping."),
    ),
    loads(
        fun(
            Some("str"),
            "slice",
            &[
                pos("s", StdTy::Str).described("The text to cut from."),
                pos("from", StdTy::Int).described("The index of the first character to keep."),
                named_default("to", StdTy::OptInt, "nil").described(
                    "The index to stop before, `nil` by default, which keeps the rest; both are \
                     clamped to the length.",
                ),
            ],
            Some(StdTy::Str),
            "the characters of `s` from `from` up to `to`, clamped to its length",
        )
        .giving("The characters of `s` from `from` up to `to`."),
    ),
    // §14.13
    loads(
        fun(
            Some("str"),
            "sha256",
            &[pos("text", StdTy::Str).described("The text to hash, as its UTF-8 bytes.")],
            Some(StdTy::Str),
            "the SHA-256 of `text`'s UTF-8 bytes, as 64 lowercase hex digits",
        )
        .giving("The SHA-256 of `text` as 64 lowercase hex digits."),
    ),
    loads(
        fun(
            Some("str"),
            "from_enum",
            &[pos("x", StdTy::Enum).described(
                "A value of any enum: a user's, afkd's or a plugin's, as a member that carries \
                 values too.",
            )],
            Some(StdTy::Str),
            "the name of `x`'s member as declared, without the values it carries",
        )
        .giving("The name of `x`'s member as declared, without the values it carries."),
    ),
    // §14.20
    fun(
        Some(RND),
        "int",
        &[
            pos("from", StdTy::Int).described("The least number that may be drawn."),
            pos("to", StdTy::Int)
                .described("The bound, which is never drawn; it must be above `from`."),
        ],
        Some(StdTy::Int),
        "a whole number from `from` up to but not including `to`; a `to` at or below `from` \
         fails the run",
    )
    .giving(
        "A whole number from `from` up to but not including `to`, each as likely as any \
         other.",
    )
    .faulting(&[
        "<fn>: to <to> is not above from <from>",
        "<fn>: the random source failed: <why>",
    ]),
    fun(
        Some(RND),
        "float",
        &[],
        Some(StdTy::Float),
        "a number from `0.0` up to but not including `1.0`",
    )
    .giving("A number from `0.0` up to but not including `1.0`.")
    .faulting(&["<fn>: the random source failed: <why>"]),
    fun(
        Some(RND),
        "uuid_v4",
        &[],
        Some(StdTy::Str),
        "a random version 4 UUID, lowercase and hyphenated",
    )
    .giving("A random version 4 UUID, 36 lowercase characters in hyphenated groups.")
    .faulting(&["<fn>: the random source failed: <why>"]),
    // §14.21
    loads(
        fun(
            Some(FN),
            "compose",
            &COMPOSES,
            Some(StdTy::Composed),
            "a proc value that runs `f`, then `g` on its result",
        )
        .giving("A proc value that runs `f`, then `g` on what `f` returned; it calls nothing now."),
    ),
    loads(
        fun(
            Some(FN),
            "partial",
            &[pos("p", StdTy::Proc).described(
                "The proc, named directly; every other argument sets one of its parameters by \
                 name.",
            )],
            Some(StdTy::Bound),
            "a proc value of `p` with each parameter written after it set to a copy of its value (§6.6)",
        )
        .giving(
            "A proc value of the parameters `p` has left, with each one written set to a copy \
             of its value; it calls nothing now.",
        ),
    ),
    // §14.24
    fun(
        Some(LIST),
        "push",
        &[
            mut_pos("xs", StdTy::Items)
                .described("The caller's list, passed with `mut`, which the call changes."),
            pos("x", StdTy::Added).described("The item to add, of the list's item type."),
        ],
        None,
        "adds `x` at the end of the caller's `xs`, as a `mut` argument changes it (§3.7)",
    )
    .giving("Nothing: it changes the caller's `xs` and is a statement only."),
    loads(
        fun(
            Some(LIST),
            "concat",
            &[
                pos("a", StdTy::Items).described("The list whose items come first."),
                pos("b", StdTy::Joined).described("The list whose items come after."),
            ],
            Some(StdTy::Same),
            "a new list of the items of `a`, then those of `b`; both are left as they were",
        )
        .giving("A new list of the items of `a`, then those of `b`."),
    ),
    loads(
        fun(
            Some(LIST),
            "contains",
            &[
                pos("xs", StdTy::AnyList).described("The list to search."),
                pos("x", StdTy::Item).described("The item to look for, compared with `==`."),
            ],
            Some(StdTy::Bool),
            "whether an item of list `xs` equals `x` (§3.3)",
        )
        .giving("`true` when an item of `xs` equals `x`."),
    ),
    loads(
        fun(
            Some(LIST),
            "sort",
            &[pos("xs", StdTy::Ordered)
                .described("A list of strings, ints or floats.")],
            Some(StdTy::Same),
            "the strings of `xs` in byte-wise order, or its numbers from least to greatest (§3.3)",
        )
        .giving(
            "A new list of the items in order, strings byte-wise and numbers from least to \
             greatest.",
        ),
    ),
    loads(
        fun(
            Some(LIST),
            "reverse",
            &[pos("xs", StdTy::AnyList).described("The list to reverse.")],
            Some(StdTy::Same),
            "the items of `xs`, last first",
        )
        .giving("A new list of the items of `xs`, last first."),
    ),
    loads(
        fun(
            Some(LIST),
            "unique",
            &[pos("xs", StdTy::ComparableList)
                .described("A list whose items compare with `==`.")],
            Some(StdTy::Same),
            "the items of `xs` without repeats, the first of each kept in order (§3.3)",
        )
        .giving("A new list of the items without repeats, the first of each kept in order."),
    ),
    loads(
        fun(
            Some(LIST),
            "slice",
            &[
                pos("xs", StdTy::AnyList).described("The list to cut from."),
                pos("from", StdTy::Int).described("The index of the first item to keep."),
                named_default("to", StdTy::OptInt, "nil").described(
                    "The index to stop before, `nil` by default, which keeps the rest; both are \
                     clamped to the length.",
                ),
            ],
            Some(StdTy::Same),
            "the items of `xs` from `from` up to `to`, clamped to its length",
        )
        .giving("A new list of the items from `from` up to `to`."),
    ),
    loads(
        fun(
            Some(LIST),
            "map",
            &MAPS,
            Some(StdTy::Mapped),
            "each item of `xs` through `f`, in order",
        )
        .giving("A new list of what `f` returned for each item, in order; `xs` is left as it was.")
        .faulting(PROC_FAULTS),
    ),
    loads(
        fun(
            Some(LIST),
            "filter",
            &KEEPS,
            Some(StdTy::Same),
            "the items of `xs` that `keep` returns `true` for, in order",
        )
        .giving("A new list of the items `keep` returned `true` for, in order.")
        .faulting(PROC_FAULTS),
    ),
    loads(
        fun(
            Some(LIST),
            "any",
            &TESTS,
            Some(StdTy::Bool),
            "whether some item of `xs` passes `test`; `false` for an empty list",
        )
        .giving(
            "`true` when some item passes, stopping at the first that does; `false` for an \
             empty list.",
        )
        .faulting(PROC_FAULTS),
    ),
    loads(
        fun(
            Some(LIST),
            "all",
            &TESTS,
            Some(StdTy::Bool),
            "whether every item of `xs` passes `test`; `true` for an empty list",
        )
        .giving(
            "`true` when every item passes, stopping at the first that does not; `true` for an \
             empty list.",
        )
        .faulting(PROC_FAULTS),
    ),
    loads(
        fun(
            Some(LIST),
            "find",
            &TESTS,
            Some(StdTy::Found),
            "the first item of `xs` that passes `test`, or `nil`",
        )
        .giving("The first item that passes, stopping there, or `nil` when none does.")
        .faulting(PROC_FAULTS),
    ),
    loads(
        fun(
            Some(LIST),
            "sort_by",
            &KEYS,
            Some(StdTy::Same),
            "the items of `xs` in the order `list.sort` gives their keys, equal keys keeping their \
             order",
        )
        .giving(
            "A new list of the items ordered by their keys, `key` called once for each item; \
             items with equal keys keep their order.",
        )
        .faulting(PROC_FAULTS),
    ),
    // §14.25
    loads(
        fun(
            Some(MAP),
            "keys",
            &[pos("m", StdTy::AnyMap).described("The map to read.")],
            Some(StdTy::Keys),
            "the keys of map `m` in byte-wise order",
        )
        .giving("A list of the keys of `m` in byte-wise order."),
    ),
    loads(
        fun(
            Some(MAP),
            "values",
            &[pos("m", StdTy::AnyMap).described("The map to read.")],
            Some(StdTy::Values),
            "the values of map `m`, in the order of its keys",
        )
        .giving("A list of the values of `m`, in the order of its keys."),
    ),
    loads(
        fun(
            Some(MAP),
            "has_key",
            &[
                pos("m", StdTy::AnyMap).described("The map to search."),
                pos("key", StdTy::Key).described("The key to look for."),
            ],
            Some(StdTy::Bool),
            "whether map `m` holds `key` (§3.3)",
        )
        .giving("`true` when `m` holds `key`."),
    ),
    fun(
        Some(MAP),
        "delete",
        &[
            mut_pos("m", StdTy::Entries)
                .described("The caller's map, passed with `mut`, which the call changes."),
            pos("key", StdTy::Removed).described("The key to remove."),
        ],
        None,
        "removes `key` from the caller's `m`, as a `mut` argument changes it (§4.4); a statement \
         only",
    )
    .giving("Nothing: it changes the caller's `m` and is a statement only."),
    // §14.26
    loads(
        fun(
            Some(RESULT),
            "is_ok",
            &[pos("r", StdTy::Fallible).described("The result to test.")],
            Some(StdTy::Bool),
            "whether `r` is an `Ok`",
        )
        .giving("`true` when `r` is an `Ok`."),
    ),
    loads(
        fun(
            Some(RESULT),
            "is_err",
            &[pos("r", StdTy::Fallible).described("The result to test.")],
            Some(StdTy::Bool),
            "whether `r` is an `Err`",
        )
        .giving("`true` when `r` is an `Err`."),
    ),
    // §14.28
    fun(
        Some(TEST),
        "fake_sh",
        &[
            pos("command", StdTy::Str).described(
                "The command the fake answers: text in which `*` matches any text, `/` and \
                 spaces included, and every other character stands for itself. The whole \
                 command must match.",
            ),
            pos("answer", StdTy::FakeAnswer).described(
                "What the command gives: `Ok(\"text\")`, whose `stdout` is the text, or \
                 `Err({ code: 2, message: \"…\" })`, whose `code` is `1` by default, `message` \
                 `exit status <code>`, and `stdout` and `stderr` empty.",
            ),
        ],
        None,
        "in a test, answers every `sh`, `exec` and `$` line whose command matches `command`, \
         and runs nothing (§19.6)",
    )
    .giving("Nothing: it is a statement only."),
    fun(
        Some(TEST),
        "fake_http",
        &[
            pos("url", StdTy::Str).described(
                "The URL the fake answers: text in which `*` matches any text, `/` and spaces \
                 included, and every other character stands for itself. The whole URL must \
                 match, whatever the call's method.",
            ),
            pos("answer", StdTy::FakeHttpAnswer).described(
                "What the URL gives: `Ok({ status: 200, body: \"…\" })`, whose `headers` are \
                 `{ }` by default, or `Err({ message: \"…\" })`.",
            ),
        ],
        None,
        "in a test, answers every `net.http_get`, `net.http_post` and `net.http_request` whose \
         URL matches `url`, and sends nothing (§19.6)",
    )
    .giving("Nothing: it is a statement only."),
    fun(
        Some(TEST),
        "fake_fs",
        &[pos("files", StdTy::Env).described(
            "The files to write, by path: each key is a path, relative to `/`, the test's \
             current directory, and each value the file's text. They are written in the \
             keys' byte-wise order, each with the directories above it that are missing.",
        )],
        None,
        "in a test, sets files into the test's own in-memory file system, which every `fs` \
         call but `fs.temp_dir` and `fs.lock`, and `path.abs` and `path.home`, read and write \
         instead of the disk (§19.6)",
    )
    .giving("Nothing: it is a statement only."),
];

/// Members no namespace has that the checker recognises as meaning another: each is the
/// no-member error whose hint writes the member it means, `(namespace, member, meant)`.
const RENAMED: &[(&str, &str, &str)] = &[
    ("fs", "read", "read_file"),
    ("afkd", "set_slots", "set_capacity"),
    ("afkd", "reset_slots", "reset_capacity"),
];

/// Function `name` of std namespace `ns`, or of the prelude when `ns` is `None`, of
/// `afkd`'s, `std`'s and `svc`'s packages; [`find`] reads the agent packages' too.
pub(crate) fn lookup(ns: Option<&str>, name: &str) -> Option<&'static StdFn> {
    BY_NAME.get(name)?.iter().copied().find(|f| f.ns == ns)
}

/// [`FUNCTIONS`] by name, each name's functions in the order the table lists them, so
/// [`lookup`] reads a few and not the whole table at every call.
static BY_NAME: LazyLock<HashMap<&'static str, Vec<&'static StdFn>>> = LazyLock::new(|| {
    let mut by_name: HashMap<&'static str, Vec<&'static StdFn>> = HashMap::new();
    for f in FUNCTIONS {
        by_name.entry(f.name).or_default().push(f);
    }
    by_name
});

/// Function `name` of the `ai` package of `decl` (§9.5).
pub(crate) fn agent_fn(decl: &'static AgentDecl, name: &str) -> Option<StdFn> {
    (decl.session && name == SESSION).then_some(StdFn {
        ns: Some(&decl.kind),
        agent: Some(decl),
        ..SESSION_FN
    })
}

/// The functions of the `ai` package of `decl`, in the order its section lists them.
pub(crate) fn agent_fns(decl: &'static AgentDecl) -> Vec<StdFn> {
    agent_fn(decl, SESSION).into_iter().collect()
}

/// Function `name` of std namespace `ns`, or of the prelude when `ns` is `None`, of any
/// package: [`lookup`]'s, then those of the agent packages of `agents`.
pub(crate) fn find(ns: Option<&str>, name: &str, agents: &'static [AgentDecl]) -> Option<StdFn> {
    if let Some(f) = lookup(ns, name) {
        return Some(*f);
    }
    agent::find(agents, ns?).and_then(|decl| agent_fn(decl, name))
}

/// The `session` function of std namespace `ns` when `name` is `session_open`, which the
/// checker recognises as meaning it (§9.5), `agents` declaring the agent packages.
pub(crate) fn session_of(ns: &str, name: &str, agents: &'static [AgentDecl]) -> Option<StdFn> {
    if name == SESSION_OPEN {
        find(Some(ns), SESSION, agents)
    } else {
        None
    }
}

/// The member of std namespace `ns` that `name`, a member it lacks, means, when the checker
/// recognises it.
pub(crate) fn renamed(ns: &str, name: &str) -> Option<&'static str> {
    RENAMED
        .iter()
        .find(|&&(renamed_ns, old, _)| renamed_ns == ns && old == name)
        .map(|&(_, _, new)| new)
}

/// The members of std namespace `ns`, for a did-you-mean, `agents` declaring the agent
/// packages.
pub(crate) fn members(ns: &str, agents: &'static [AgentDecl]) -> Vec<&'static str> {
    let own = agent::find(agents, ns).map_or_default(agent_fns);
    (FUNCTIONS.iter().filter(|f| f.ns == Some(ns)))
        .chain(&own)
        .map(|f| f.name)
        .collect()
}

/// The functions `with` enters a scope of (§15), each as a call is written:
/// `queue(…)`, `env.vars(…)`.
pub(crate) fn withables() -> Vec<String> {
    FUNCTIONS
        .iter()
        .filter(|f| matches!(f.ret, Some(StdTy::Scope)))
        .map(|f| match f.ns {
            Some(ns) => format!("{ns}.{}(…)", f.name),
            None => format!("{}(…)", f.name),
        })
        .collect()
}

/// The std packages named after a type, whose calls `afk fmt` writes as `|>` steps (§3.8):
/// `str`, `int`, `float`, `bool`, `duration`, `list`, `map`, `result` and `time`.
pub(crate) const TYPE_PACKAGES: [&str; 9] = [
    "str", "int", "float", "bool", "duration", LIST, MAP, RESULT, "time",
];

/// The signature types that declare the own type of type package `ns`, and those that
/// declare its optional; `None` for any other package.
fn own_types(ns: &str) -> Option<(&'static [StdTy], &'static [StdTy])> {
    Some(match ns {
        "str" => (&[StdTy::Str], &[StdTy::OptStr]),
        "int" => (&[StdTy::Int], &[StdTy::OptInt]),
        "float" => (&[StdTy::Float], &[]),
        "bool" => (&[StdTy::Bool], &[StdTy::OptBool]),
        "duration" => (&[StdTy::Duration], &[]),
        "time" => (&[StdTy::Time], &[]),
        LIST => (
            &[
                StdTy::Items,
                StdTy::AnyList,
                StdTy::Ordered,
                StdTy::ComparableList,
            ],
            &[],
        ),
        MAP => (&[StdTy::AnyMap, StdTy::Entries], &[]),
        RESULT => (&[StdTy::Fallible], &[]),
        _ => return None,
    })
}

/// Whether `afk fmt` writes a call of `ns.name`, a prelude function's when `ns` is `None`,
/// as a `|>` step, its first argument written before it (§3.8): a call on its own type's
/// value, `str.trim(s)` as `s |> str.trim`. It is read off the declared signature alone, so
/// fmt needs no type check:
///
/// - the call is into a type package (`str`, `int`, `float`, `bool`, `duration`, `list`,
///   `map`, `result` or `time`) and its first parameter is declared as the package's own
///   type, `str.trim`'s `str` or `list.map`'s `list[T]`; or
/// - its first parameter is a `str` and it returns the package's type, a `result` of it (its
///   `ret` with an `error`) or an optional of it. These are the `str` parsers: `int.from_str`,
///   `float.from_str`, `bool.from_str`, `bool.parse_str` and `time.parse`, which read a text
///   into the package's type and are written `text |> int.from_str`; or
/// - it is a prelude function whose first parameter is a result, which is `ok`.
///
/// A call whose first parameter is another type stays a call: `str.join`'s `list[str]`,
/// `str.from_enum`'s enum, `time.sleep`'s duration, `time.from_unix`'s int, a call with no
/// parameter such as `time.now`, and every call of a package that is not named after a type.
pub(crate) fn pipes_first(ns: Option<&str>, name: &str) -> bool {
    let Some(f) = lookup(ns, name) else {
        return false;
    };
    let Some(first) = f.params.first().map(|param| param.ty) else {
        return false;
    };
    let Some(ns) = ns else {
        return first == StdTy::Fallible;
    };
    let Some((own, optional)) = own_types(ns) else {
        return false;
    };
    own.contains(&first)
        || (first == StdTy::Str
            && f.ret
                .is_some_and(|ret| own.contains(&ret) || optional.contains(&ret)))
}

/// The std namespaces holding a function `name`, for a did-you-mean, `agents` declaring the
/// agent packages, which come last.
pub(crate) fn namespaces_of(name: &str, agents: &'static [AgentDecl]) -> Vec<&'static str> {
    let own = agents.iter().filter_map(|decl| agent_fn(decl, name));
    (FUNCTIONS.iter().copied())
        .chain(own)
        .filter(|f| f.name == name)
        .filter_map(|f| f.ns)
        .collect()
}

/// The namespace a did-you-mean names alone for a function several namespaces hold, where a
/// bare call means one: `sha256(…)` hashes a text, as other languages' `sha256` does, so it is
/// `str.sha256`, not `fs.sha256`, which takes a path (§14.13); and `push(…)` adds an item to
/// a list, so it is `list.push`, not `git.push` (§14.24).
const MEANT: [(&str, &str); 2] = [("sha256", "str"), ("push", "list")];

/// The namespace [`MEANT`] gives function `name`, for a did-you-mean.
pub(crate) fn meant_namespace(name: &str) -> Option<&'static str> {
    MEANT
        .iter()
        .find(|(fun, _)| *fun == name)
        .map(|(_, ns)| *ns)
}

/// What `os.platform()` gives (§14.12): the system afkd was built for, `"linux"`, `"macos"`
/// or `"windows"`. A proc a constant calls at load and a run both read it here, so the two
/// cannot disagree.
#[must_use]
pub fn os_platform() -> &'static str {
    std::env::consts::OS
}

/// The std functions a call at load runs (§5.2), each by its namespace, `None` for the
/// prelude, and its name, in the order the reference lists them.
#[cfg(any(test, feature = "testutil"))]
#[must_use]
pub fn std_at_load() -> Vec<(Option<&'static str>, &'static str)> {
    FUNCTIONS
        .iter()
        .filter(|f| f.at_load)
        .map(|f| (f.ns, f.name))
        .collect()
}

/// Every std function, each by its namespace, `None` for the prelude, and its name, in the
/// order the reference lists them.
#[cfg(any(test, feature = "testutil"))]
#[must_use]
pub fn std_functions() -> Vec<(Option<&'static str>, &'static str)> {
    FUNCTIONS.iter().map(|f| (f.ns, f.name)).collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::types::EnumType;

    /// `result[value, <ns>.Error]`: what a std call of package `ns` that can fail returns.
    fn result(value: Type, ns: &'static str) -> Type {
        Type::Result(Box::new(value), Box::new(Type::Error(ErrorOf::Std(ns))))
    }

    #[test]
    fn a_fault_fills_in_the_qualified_name_of_its_function() {
        let get = fun(Some("net"), "http_get", &[], None, "gets")
            .faulting(&["<fn>'s timeout cannot be negative"]);
        assert_eq!(
            get.fault_messages(),
            ["net.http_get's timeout cannot be negative"]
        );
        let agents = agent::fixture();
        for kind in ["claude", "codex"] {
            let session = find(Some(kind), SESSION, agents).unwrap();
            assert_eq!(
                session.fault_messages(),
                [format!("{kind}.session: the key is empty")]
            );
            assert_eq!(session.qualified(), format!("{kind}.session"));
        }
        // Other placeholders stay as the reference writes them.
        let lock = lookup(Some("fs"), "lock").unwrap();
        assert_eq!(
            lock.fault_messages(),
            [
                "fs.lock: could not open <path>: <reason>",
                "stopped while waiting on lock <path>"
            ]
        );
    }

    #[test]
    fn rnd_names_its_faults() {
        let faults = |name| lookup(Some("rnd"), name).unwrap().fault_messages();
        assert_eq!(
            faults("int"),
            [
                "rnd.int: to <to> is not above from <from>",
                "rnd.int: the random source failed: <why>"
            ]
        );
        assert_eq!(
            faults("float"),
            ["rnd.float: the random source failed: <why>"]
        );
        assert_eq!(
            faults("uuid_v4"),
            ["rnd.uuid_v4: the random source failed: <why>"]
        );
    }

    #[test]
    fn described_sets_only_the_description() {
        let p = pos("path", StdTy::Str);
        assert_eq!(p.description, "");
        let q = p.described("The file.");
        assert_eq!(q.description, "The file.");
        assert_eq!(
            (q.name, q.mutable, q.named_only, q.default),
            ("path", false, false, None)
        );
        let d = named_default("timeout", StdTy::Duration, "10m").described("`10m`");
        assert_eq!((d.named_only, d.default), (true, Some("10m")));
        let f = fun(None, "len", &[], None, "counts");
        assert_eq!((f.returns, f.error_messages, f.faults), ("", "", &[][..]));
        let f = f.giving("a number").failing_with("never");
        assert_eq!((f.returns, f.error_messages), ("a number", "never"));
        assert_eq!(f.description, "counts");
        assert_eq!(
            effect(None, "x", &[], StdError::Daemon, "does").returns,
            "`Ok()` when it is done"
        );
    }

    #[test]
    fn service_actions_and_exec_name_their_faults() {
        for verb in ["start", "stop", "restart", "run"] {
            let f = lookup(Some("afkd"), verb).unwrap();
            assert_eq!(
                f.fault_messages(),
                [
                    format!("afkd.{verb} cannot wait on the running service"),
                    format!("afkd.{verb}'s timeout cannot be negative"),
                ]
            );
        }
        assert_eq!(
            lookup(None, "exec").unwrap().fault_messages(),
            [
                "exec's command list is empty",
                "exec's timeout cannot be negative"
            ]
        );
        assert_eq!(
            lookup(None, "sh").unwrap().fault_messages(),
            ["sh's timeout cannot be negative"]
        );
        assert_eq!(
            lookup(Some("list"), "map").unwrap().fault_messages(),
            ["<the reason the proc fails with>"]
        );
        assert_eq!(
            lookup(None, "fail").unwrap().fault_messages(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn sh_writes_a_10m_named_only_timeout() {
        let sh = lookup(None, "sh").unwrap().signature();
        let timeout = sh.params.iter().find(|p| p.name == "timeout").unwrap();
        assert!(timeout.named_only);
        assert_eq!(timeout.presence, Presence::Default);
        assert_eq!(sh.rets, [Type::process()]);
        assert!(!sh.params[0].named_only);
        assert!(matches!(sh.params[0].ty, ParamTy::Command));
        let exec = lookup(None, "exec").unwrap().signature();
        let timeout = exec.params.iter().find(|p| p.name == "timeout").unwrap();
        assert!(timeout.named_only);
        assert_eq!(timeout.presence, Presence::Default);
        assert_eq!(exec.rets, [Type::process()]);
        assert!(!exec.params[0].named_only);
        assert!(matches!(exec.params[0].ty, ParamTy::Argv));
    }

    /// A parameter as `(name, type, named-only, presence)`.
    fn shape(p: &SigParam) -> (&str, Option<&Type>, bool, Presence) {
        let ty = match &p.ty {
            ParamTy::Is(ty) => Some(ty),
            _ => None,
        };
        (p.name.as_str(), ty, p.named_only, p.presence)
    }

    #[test]
    fn queue_takes_its_lane_then_a_named_priority_and_weight() {
        let queue = lookup(None, "queue").unwrap().signature();
        let shapes: Vec<_> = queue.params.iter().map(shape).collect();
        let priority = Type::priority();
        assert_eq!(
            shapes,
            [
                ("q", Some(&Type::Queue), false, Presence::Required),
                ("priority", Some(&priority), true, Presence::Default),
                ("weight", Some(&Type::Int), true, Presence::Default),
            ]
        );
        assert_eq!(queue.rets, [Type::Scope]);
        // A service's `queue heavy(…)` binds the same place, without the lane.
        let place = queue_place();
        let place: Vec<_> = place.params.iter().map(shape).collect();
        assert_eq!(place, shapes[1..]);
    }

    #[test]
    fn service_actions_and_session_write_their_defaults() {
        let daemon = Type::optional(Type::Daemon);
        for verb in ["start", "stop", "restart", "run"] {
            let sig = lookup(Some("afkd"), verb).unwrap().signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(
                shapes[1..],
                [
                    ("wait", Some(&Type::Bool), true, Presence::Default),
                    ("timeout", Some(&Type::Duration), true, Presence::Default),
                    ("daemon", Some(&daemon), true, Presence::Default),
                ],
                "afkd.{verb}"
            );
        }
        // Every daemon call takes the daemon it reaches last, the local one by default.
        for call in [
            "reload",
            "quit",
            "get_capacity",
            "set_capacity",
            "reset_capacity",
        ] {
            let sig = lookup(Some("afkd"), call).unwrap().signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(
                shapes.last(),
                Some(&("daemon", Some(&daemon), true, Presence::Default)),
                "afkd.{call}"
            );
        }
        let connect = lookup(Some("afkd"), "connect").unwrap().signature();
        let shapes: Vec<_> = connect.params.iter().map(shape).collect();
        assert_eq!(
            shapes,
            [
                ("endpoint", Some(&Type::String), false, Presence::Required),
                (
                    "password",
                    Some(&Type::optional(Type::String)),
                    true,
                    Presence::Default
                ),
            ]
        );
        assert_eq!(connect.rets, [Type::Daemon]);
        let agents = agent::fixture();
        for kind in ["claude", "codex"] {
            let sig = find(Some(kind), SESSION, agents).unwrap().signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(
                shapes[1..],
                [(
                    "key",
                    Some(&Type::optional(Type::String)),
                    true,
                    Presence::Default
                )],
                "{kind}.session's key is named-only"
            );
            let own = Type::Agent(AgentKind::Declared(agent::find(agents, kind).unwrap()));
            assert!(
                matches!(&sig.params[0].ty, ParamTy::Is(ty) if *ty == own),
                "{kind}.session takes an agent of its own kind"
            );
            assert_eq!(
                sig.rets,
                [Type::Session(AgentKind::Declared(
                    agent::find(agents, kind).unwrap()
                ))],
                "{kind}.session makes a plain session"
            );
            assert_eq!(
                session_of(kind, SESSION_OPEN, agents).map(|f| (f.ns, f.name)),
                Some((Some(kind), SESSION))
            );
            assert!(
                find(Some(kind), SESSION_OPEN, agents).is_none(),
                "session_open is no function of the package"
            );
        }
        for kind in ["claude", "codex"] {
            assert!(
                find(Some(kind), SESSION, &[]).is_none(),
                "{kind} has no session where the load declares no such kind"
            );
        }
    }

    #[test]
    fn fail_takes_one_positional_reason_with_a_default_and_never_returns() {
        let fail = lookup(None, "fail").unwrap().signature();
        assert_eq!(fail.params.len(), 1);
        assert_eq!(fail.params[0].name, "reason");
        assert!(!fail.params[0].named_only);
        assert_eq!(fail.params[0].presence, Presence::Default);
        assert_eq!(fail.rets, [Type::Never]);
        assert_eq!(namespaces_of("fail", agent::fixture()), Vec::<&str>::new());
    }

    #[test]
    fn inspect_takes_any_value_and_a_named_want_and_does_not_run_at_load() {
        let inspect = lookup(None, "inspect").unwrap();
        let sig = inspect.signature();
        assert_eq!(sig.params.len(), 2);
        assert_eq!(sig.params[0].name, "x");
        assert!(!sig.params[0].named_only);
        assert_eq!(sig.params[0].presence, Presence::Required);
        assert!(matches!(sig.params[0].ty, ParamTy::Is(Type::Unknown)));
        assert_eq!(sig.params[1].name, "want");
        assert!(sig.params[1].named_only);
        assert_eq!(sig.params[1].presence, Presence::Default);
        assert!(
            matches!(&sig.params[1].ty, ParamTy::Is(ty) if *ty == Type::optional(Type::String))
        );
        assert_eq!(sig.rets, Vec::<Type>::new());
        assert!(!inspect.at_load);
    }

    #[test]
    fn list_functions_return_the_type_of_their_collection() {
        let ret =
            |ns, name, collection: &Type| lookup(Some(ns), name).unwrap().ret_from(collection);
        let ints = Type::List(Box::new(Type::Int));
        for name in ["sort", "reverse", "unique", "slice"] {
            assert_eq!(ret("list", name, &ints), Some(ints.clone()), "{name}");
        }
        // `str.slice` gives a `str`, whatever its argument is, as its signature fixes it.
        assert_eq!(ret("str", "slice", &Type::String), None);
        assert_eq!(
            lookup(Some("str"), "slice").unwrap().signature().rets,
            [Type::String]
        );
        assert_eq!(ret("list", "sort", &Type::Never), Some(Type::Unknown));
        // `keys` gives the map's key type, an enum included, and `values` its value type.
        let target = Type::Enum(Arc::new(EnumType {
            name: Some(("main".into(), "Target".into())),
            local: None,
            members: vec!["staging".into(), "production".into()],
            carries: false,
        }));
        let by_target = Type::Map(Box::new(target.clone()), Box::new(Type::Float));
        assert_eq!(
            ret("map", "keys", &by_target),
            Some(Type::List(Box::new(target)))
        );
        assert_eq!(
            ret("map", "values", &by_target),
            Some(Type::List(Box::new(Type::Float)))
        );
        let by_name = Type::Map(Box::new(Type::String), Box::new(Type::Float));
        assert_eq!(
            ret("map", "keys", &by_name),
            Some(Type::List(Box::new(Type::String)))
        );
        // An argument that is no map, already reported, gives a list of no known type.
        for name in ["keys", "values"] {
            assert_eq!(
                ret("map", name, &Type::Int),
                Some(Type::List(Box::new(Type::Unknown))),
                "{name}"
            );
        }
        assert_eq!(lookup(None, "len").unwrap().ret_from(&ints), None);
        // `ok` gives the `Ok` type as an optional, which an optional `Ok` type flattens.
        let found = Type::Result(Box::new(Type::Int), Box::new(Type::String));
        let ok = lookup(None, "ok").unwrap();
        assert_eq!(ok.ret_from(&found), Some(Type::optional(Type::Int)));
        let maybe = Type::Result(
            Box::new(Type::optional(Type::String)),
            Box::new(Type::String),
        );
        assert_eq!(ok.ret_from(&maybe), Some(Type::optional(Type::String)));
        assert_eq!(ok.ret_from(&Type::Int), Some(Type::Unknown));
        let slice = lookup(Some("list"), "slice").unwrap().signature();
        let to = &slice.params[2];
        assert_eq!((to.name.as_str(), to.named_only), ("to", true));
        assert_eq!(to.presence, Presence::Default);
    }

    #[test]
    fn namespaces_list_their_members() {
        assert_eq!(
            members("afkd", agent::fixture()),
            [
                "start",
                "stop",
                "restart",
                "run",
                "reload",
                "quit",
                "is_stopping",
                "get_capacity",
                "set_capacity",
                "reset_capacity",
                "connect"
            ]
        );
        assert!(lookup(Some("afkd"), "set_slots").is_none());
        assert_eq!(renamed("afkd", "set_slots"), Some("set_capacity"));
        assert!(!members("afkd", agent::fixture()).contains(&"set_slots"));
        assert_eq!(renamed("afkd", "reset_slots"), Some("reset_capacity"));
        assert!(lookup(Some("afkd"), "reset_slots").is_none());
        assert_eq!(
            members("git", agent::fixture()),
            [
                "fetch",
                "is_merged",
                "worktree",
                "rev_parse",
                "current_branch",
                "is_clean",
                "changed_files",
                "checkout",
                "reset",
                "rebase",
                "add",
                "commit",
                "push",
                "clone"
            ]
        );
        assert_eq!(namespaces_of("add", agent::fixture()), ["git", "time"]);
        assert_eq!(members("env", agent::fixture()), ["get", "vars"]);
        assert_eq!(
            members("time", agent::fixture()),
            [
                "sleep",
                "now",
                "since",
                "to_unix",
                "from_unix",
                "today",
                "add",
                "weekday",
                "format",
                "parse",
                "to_str"
            ]
        );
        assert!(lookup(None, "sleep").is_none());
        assert!(lookup(Some("time"), "unix").is_none());
        assert!(lookup(None, "now").is_none());
        assert_eq!(namespaces_of("sleep", agent::fixture()), ["time"]);
        assert_eq!(members("int", agent::fixture()), ["from_str", "to_str"]);
        assert_eq!(members("float", agent::fixture()), ["from_str", "to_str"]);
        assert_eq!(
            members("bool", agent::fixture()),
            ["from_str", "to_str", "parse_str"]
        );
        assert_eq!(members("duration", agent::fixture()), ["to_str"]);
        assert!(lookup(None, "from_str").is_none());
        assert_eq!(members("json", agent::fixture()), ["decode", "encode"]);
        assert!(lookup(None, "decode").is_none());
        assert_eq!(namespaces_of("decode", agent::fixture()), ["json", "csv"]);
        assert_eq!(
            members("io", agent::fixture()),
            ["read_line", "print", "println", "eprintln"]
        );
        for name in ["read_line", "print", "println", "eprintln"] {
            assert!(lookup(None, name).is_none(), "{name}");
            assert_eq!(namespaces_of(name, agent::fixture()), ["io"], "{name}");
        }
        assert_eq!(
            members("os", agent::fixture()),
            ["platform", "hostname", "which"]
        );
        for name in ["platform", "hostname", "which"] {
            assert!(lookup(None, name).is_none(), "{name}");
            assert_eq!(namespaces_of(name, agent::fixture()), ["os"], "{name}");
        }
        assert_eq!(
            members("re", agent::fixture()),
            ["match", "find_all", "replace"]
        );
        for name in ["match", "find_all", "replace"] {
            assert!(lookup(None, name).is_none(), "{name}");
            assert!(
                namespaces_of(name, agent::fixture()).contains(&"re"),
                "{name}"
            );
        }
        for name in ["match", "find_all"] {
            assert_eq!(namespaces_of(name, agent::fixture()), ["re"], "{name}");
        }
        let math = ["round", "floor", "ceil", "abs", "pow", "min", "max", "sum"];
        assert_eq!(members("math", agent::fixture()), math);
        for name in math {
            assert!(lookup(None, name).is_none(), "{name}");
            assert!(
                namespaces_of(name, agent::fixture()).contains(&"math"),
                "{name}"
            );
        }
        for name in math.into_iter().filter(|name| *name != "abs") {
            assert_eq!(namespaces_of(name, agent::fixture()), ["math"], "{name}");
        }
        assert_eq!(
            members("csv", agent::fixture()),
            ["decode", "decode_rows", "encode"]
        );
        for name in ["decode", "decode_rows", "encode"] {
            assert!(lookup(None, name).is_none(), "{name}");
            assert!(
                namespaces_of(name, agent::fixture()).contains(&"csv"),
                "{name}"
            );
        }
        assert_eq!(namespaces_of("decode_rows", agent::fixture()), ["csv"]);
        assert_eq!(namespaces_of("encode", agent::fixture()), ["json", "csv"]);
        assert_eq!(
            members("path", agent::fixture()),
            ["join", "base", "dir", "ext", "abs", "home"]
        );
        for name in ["join", "base", "dir", "ext", "home"] {
            assert!(lookup(None, name).is_none(), "{name}");
        }
        for name in ["base", "dir", "ext", "home"] {
            assert_eq!(namespaces_of(name, agent::fixture()), ["path"], "{name}");
        }
        assert_eq!(namespaces_of("abs", agent::fixture()), ["math", "path"]);
        let text = [
            "split",
            "join",
            "lines",
            "trim",
            "trim_start",
            "trim_end",
            "replace",
            "contains",
            "starts_with",
            "ends_with",
            "lower",
            "upper",
            "slice",
            "sha256",
            "from_enum",
        ];
        assert_eq!(members("str", agent::fixture()), text);
        for name in text {
            assert!(lookup(None, name).is_none(), "{name}");
        }
        for name in text
            .into_iter()
            .filter(|name| !["join", "replace", "sha256", "contains", "slice"].contains(name))
        {
            assert_eq!(namespaces_of(name, agent::fixture()), ["str"], "{name}");
        }
        assert_eq!(namespaces_of("join", agent::fixture()), ["path", "str"]);
        assert_eq!(namespaces_of("replace", agent::fixture()), ["re", "str"]);
        // Both hash, but a bare `sha256(…)` means the text's.
        assert_eq!(namespaces_of("sha256", agent::fixture()), ["fs", "str"]);
        assert_eq!(meant_namespace("sha256"), Some("str"));
        assert_eq!(meant_namespace("join"), None);
        assert_eq!(
            members("net", agent::fixture()),
            ["http_get", "http_post", "http_request"]
        );
        for name in ["http_get", "http_post", "http_request"] {
            assert!(lookup(None, name).is_none(), "{name}");
            assert_eq!(namespaces_of(name, agent::fixture()), ["net"], "{name}");
        }
        assert_eq!(namespaces_of("get", agent::fixture()), ["env"]);
        assert_eq!(members("svc", agent::fixture()), Vec::<&str>::new());
        assert_eq!(members("queue", agent::fixture()), Vec::<&str>::new());
        assert_eq!(members("daemon", agent::fixture()), Vec::<&str>::new());
        assert_eq!(members("core", agent::fixture()), Vec::<&str>::new());
        assert_eq!(namespaces_of("reload", agent::fixture()), ["afkd"]);
        assert_eq!(namespaces_of("run", agent::fixture()), ["afkd"]);
        assert_eq!(namespaces_of("set_capacity", agent::fixture()), ["afkd"]);
        assert_eq!(
            namespaces_of("session", agent::fixture()),
            ["claude", "codex"]
        );
        assert_eq!(members("claude", agent::fixture()), ["session"]);
        assert!(
            session_of("fs", SESSION_OPEN, agent::fixture()).is_none(),
            "fs has no session"
        );
        assert_eq!(namespaces_of("sh", agent::fixture()), Vec::<&str>::new());
        assert!(lookup(Some("fs"), "sh").is_none());
        let is_merged = lookup(Some("git"), "is_merged").unwrap().signature();
        assert_eq!(is_merged.params[1].presence, Presence::Required);
        assert!(is_merged.params[1].named_only);
        assert_eq!(is_merged.rets, [result(Type::Bool, "git")]);
    }

    #[test]
    fn fs_lists_copies_and_locks_by_path() {
        // The reads return a result holding an `fs.Error`, as `fs.read_file` does; the writes
        // a result of `nil` and an `fs.Error`, and the withables a scope (§14.2).
        let fs_error = result(Type::Nil, "fs");
        let names = Type::List(Box::new(Type::String));
        let string = |name| (name, Some(&Type::String), false, Presence::Required);
        for (name, params, rets) in [
            (
                "list_dir",
                vec![string("path")],
                vec![result(names.clone(), "fs")],
            ),
            (
                "glob",
                vec![string("pattern")],
                vec![result(names.clone(), "fs")],
            ),
            (
                "copy",
                vec![string("from"), string("to")],
                vec![fs_error.clone()],
            ),
            (
                "move",
                vec![string("from"), string("to")],
                vec![fs_error.clone()],
            ),
            (
                "append_file",
                vec![string("path"), string("text")],
                vec![fs_error.clone()],
            ),
            (
                "stat",
                vec![string("path")],
                vec![result(Type::FsStat, "fs")],
            ),
            (
                "sha256",
                vec![string("path")],
                vec![result(Type::String, "fs")],
            ),
            (
                "symlink",
                vec![string("target"), string("link")],
                vec![fs_error.clone()],
            ),
            ("temp_dir", vec![], vec![Type::Scope]),
            ("lock", vec![string("path")], vec![Type::Scope]),
        ] {
            let sig = lookup(Some("fs"), name).unwrap().signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(shapes, params, "fs.{name}");
            assert_eq!(sig.rets, rets, "fs.{name}");
        }
        assert_eq!(
            members("fs", agent::fixture()),
            [
                "read_file",
                "write_file",
                "is_file",
                "is_dir",
                "exists",
                "make_dir",
                "remove_file",
                "remove_dir",
                "list_dir",
                "glob",
                "copy",
                "move",
                "append_file",
                "stat",
                "sha256",
                "symlink",
                "temp_dir",
                "lock"
            ]
        );
        for name in [
            "glob",
            "copy",
            "move",
            "append_file",
            "symlink",
            "temp_dir",
            "lock",
        ] {
            assert!(lookup(None, name).is_none(), "{name}");
            assert_eq!(namespaces_of(name, agent::fixture()), ["fs"], "{name}");
        }
        let with: Vec<String> = withables();
        assert!(
            with.contains(&"fs.temp_dir(…)".to_owned()) && with.contains(&"fs.lock(…)".to_owned()),
            "{with:?}"
        );
    }

    #[test]
    fn fs_read_file_returns_a_result() {
        let read = lookup(Some("fs"), "read_file").unwrap().signature();
        assert_eq!(read.rets, [result(Type::String, "fs")]);
        let fs_error = result(Type::Nil, "fs");
        let write = lookup(Some("fs"), "write_file").unwrap().signature();
        assert_eq!(write.rets, std::slice::from_ref(&fs_error));
        for (param, name) in write.params.iter().zip(["path", "text"]) {
            assert_eq!(param.name, name);
            assert!(matches!(param.ty, ParamTy::Is(Type::String)), "{param:?}");
            assert_eq!(param.presence, Presence::Required);
            assert!(!param.named_only);
        }
        assert_eq!(write.params.len(), 2);
        let remove_dir = lookup(Some("fs"), "remove_dir").unwrap().signature();
        assert_eq!(remove_dir.rets, std::slice::from_ref(&fs_error));
        let reload = lookup(Some("afkd"), "reload").unwrap().signature();
        assert_eq!(
            reload.rets,
            [Type::Result(
                Box::new(Type::Nil),
                Box::new(Type::Error(ErrorOf::Daemon))
            )]
        );
        assert_eq!(reload.rets[0].to_string(), "result[nil, afkd.Daemon_Error]");
        // The calls that give a value; those that give nothing are `effect`s.
        let erring: Vec<_> = FUNCTIONS
            .iter()
            .filter(|f| !matches!(f.ret, Some(StdTy::Nil)))
            .filter_map(|f| Some((f.ns, f.name, f.error?)))
            .collect();
        assert_eq!(
            erring,
            [
                (None, "sh", StdError::Process),
                (None, "exec", StdError::Process),
                (Some("fs"), "read_file", StdError::Of("fs")),
                (Some("fs"), "list_dir", StdError::Of("fs")),
                (Some("fs"), "glob", StdError::Of("fs")),
                (Some("fs"), "stat", StdError::Of("fs")),
                (Some("fs"), "sha256", StdError::Of("fs")),
                (Some("afkd"), "get_capacity", StdError::Daemon),
                (Some("git"), "fetch", StdError::Process),
                (Some("git"), "is_merged", StdError::Of("git")),
                (Some("git"), "rev_parse", StdError::Of("git")),
                (Some("git"), "current_branch", StdError::Of("git")),
                (Some("git"), "is_clean", StdError::Of("git")),
                (Some("git"), "changed_files", StdError::Of("git")),
                (Some("time"), "parse", StdError::Of("time")),
                (Some("int"), "from_str", StdError::Of("int")),
                (Some("float"), "from_str", StdError::Of("float")),
                (Some("bool"), "from_str", StdError::Of("bool")),
                (Some("json"), "decode", StdError::Of("json")),
                (Some("re"), "match", StdError::Of("re")),
                (Some("re"), "find_all", StdError::Of("re")),
                (Some("re"), "replace", StdError::Of("re")),
                (Some("csv"), "decode", StdError::Of("csv")),
                (Some("csv"), "decode_rows", StdError::Of("csv")),
                (Some("net"), "http_get", StdError::Http),
                (Some("net"), "http_post", StdError::Http),
                (Some("net"), "http_request", StdError::Http)
            ]
        );
        assert!(lookup(Some("fs"), "read").is_none());
        assert_eq!(renamed("fs", "read"), Some("read_file"));
        assert_eq!(renamed("fs", "read_file"), None);
        assert!(lookup(None, "read").is_none());
        assert!(!members("fs", agent::fixture()).contains(&"read"));
    }

    #[test]
    fn every_call_that_can_fail_returns_a_result() {
        // No std call returns a bare `E?` or a process result whose failure is a field
        // (§5.4): one that gives nothing gives `result[nil, E]`, and one that runs a program
        // `result[afkd.Process_Result, afkd.Process_Error]`.
        for f in FUNCTIONS {
            let sig = f.signature();
            let call = format!("{}.{}", f.ns.unwrap_or("prelude"), f.name);
            for ret in &sig.rets {
                assert!(
                    !matches!(ret.non_nil(), Type::Error(_) | Type::ProcessResult),
                    "{call} returns its failure outside a result: {ret}"
                );
            }
        }
        for (ns, name) in [(None, "sh"), (None, "exec"), (Some("git"), "fetch")] {
            let sig = lookup(ns, name).unwrap().signature();
            assert_eq!(
                sig.rets[0].to_string(),
                "result[afkd.Process_Result, afkd.Process_Error]",
                "{name}"
            );
        }
        let effects: Vec<_> = FUNCTIONS
            .iter()
            .filter(|f| matches!(f.ret, Some(StdTy::Nil)))
            .map(|f| {
                let ret = &f.signature().rets[0];
                (
                    format!("{}.{}", f.ns.unwrap_or_default(), f.name),
                    ret.to_string(),
                )
            })
            .collect();
        let gives = |error: &str| format!("result[nil, {error}]");
        let mut want: Vec<_> = [
            "write_file",
            "make_dir",
            "remove_file",
            "remove_dir",
            "copy",
            "move",
            "append_file",
            "symlink",
        ]
        .map(|name| (format!("fs.{name}"), gives("fs.Error")))
        .to_vec();
        want.extend(
            [
                "start",
                "stop",
                "restart",
                "run",
                "reload",
                "quit",
                "set_capacity",
                "reset_capacity",
            ]
            .map(|name| (format!("afkd.{name}"), gives("afkd.Daemon_Error"))),
        );
        want.extend(
            [
                "checkout", "reset", "rebase", "add", "commit", "push", "clone",
            ]
            .map(|name| (format!("git.{name}"), gives("git.Error"))),
        );
        assert_eq!(effects, want);
    }

    #[test]
    fn daemon_get_capacity_returns_a_result_of_an_int() {
        let get = lookup(Some("afkd"), "get_capacity").unwrap().signature();
        assert_eq!(
            get.rets,
            [Type::Result(
                Box::new(Type::Int),
                Box::new(Type::Error(ErrorOf::Daemon))
            )]
        );
        assert_eq!(get.params.len(), 2);
        assert_eq!(get.params[0].name, "q");
        assert!(matches!(get.params[0].ty, ParamTy::LaneName), "{get:?}");
        assert_eq!(get.params[0].presence, Presence::Required);
        assert!(!get.params[0].named_only);
    }

    #[test]
    fn daemon_is_stopping_takes_nothing_and_gives_a_bool() {
        let stopping = lookup(Some("afkd"), "is_stopping").unwrap();
        let sig = stopping.signature();
        assert!(sig.params.is_empty(), "it takes no daemon: {sig:?}");
        assert_eq!(sig.rets, [Type::Bool]);
        assert!(stopping.error.is_none(), "reading the run cannot fail");
        assert!(!stopping.at_load, "a load has no run to read");
        assert!(!stopping.value, "it is no proc value");
    }

    #[test]
    fn env_get_takes_one_positional_name_and_returns_an_optional_string() {
        let get = lookup(Some("env"), "get").unwrap().signature();
        assert_eq!(get.rets, [Type::optional(Type::String)]);
        let [name] = get.params.as_slice() else {
            panic!("env.get takes one parameter: {:?}", get.params)
        };
        assert_eq!(name.name, "name");
        assert!(!name.named_only);
        assert_eq!(name.presence, Presence::Required);
        assert!(
            matches!(&name.ty, ParamTy::Is(Type::String)),
            "{:?}",
            name.ty
        );
        assert!(namespaces_of("get", agent::fixture()).contains(&"env"));
    }

    #[test]
    fn number_parses_return_a_result_of_a_number() {
        for (ns, ty) in [("int", Type::Int), ("float", Type::Float)] {
            let parse = lookup(Some(ns), "from_str").unwrap();
            assert_eq!(parse.error, Some(StdError::Of(ns)), "{ns}");
            let sig = parse.signature();
            assert_eq!(sig.rets, [result(ty.clone(), ns)], "{ns}");
            let [s] = sig.params.as_slice() else {
                panic!("{ns}.from_str takes one parameter: {:?}", sig.params)
            };
            assert_eq!(s.name, "s");
            assert!(!s.named_only);
            assert_eq!(s.presence, Presence::Required);
            assert!(
                matches!(&s.ty, ParamTy::Is(Type::String)),
                "{ns}: {:?}",
                s.ty
            );
            let to_str = lookup(Some(ns), "to_str").unwrap();
            assert_eq!(to_str.error, None, "{ns}.to_str cannot fail");
            let sig = to_str.signature();
            assert_eq!(sig.rets, [Type::String], "{ns}");
            let [n] = sig.params.as_slice() else {
                panic!("{ns}.to_str takes one parameter: {:?}", sig.params)
            };
            assert!(
                matches!(&n.ty, ParamTy::Is(t) if *t == ty),
                "{ns}: {:?}",
                n.ty
            );
        }
    }

    #[test]
    fn only_the_to_strs_are_values() {
        let values: Vec<String> = FUNCTIONS
            .iter()
            .filter_map(|f| {
                Some(format!(
                    "{}.{}: {}",
                    f.ns?,
                    f.name,
                    Type::Proc(f.proc_sig()?.into())
                ))
            })
            .collect();
        assert_eq!(
            values,
            [
                "int.to_str: proc(n: int) -> str",
                "float.to_str: proc(x: float) -> str",
                "bool.to_str: proc(b: bool) -> str"
            ],
            "the std functions that are also values"
        );
        assert!(
            FUNCTIONS.iter().all(|f| f.value == f.proc_sig().is_some()),
            "a function has a proc type exactly when it is a value"
        );
    }

    #[test]
    fn bool_parse_str_returns_an_optional_not_a_result() {
        let parse = lookup(Some("bool"), "parse_str").unwrap();
        assert_eq!(parse.error, None, "a flag that does not read is nil");
        assert_eq!(parse.signature().rets, [Type::optional(Type::Bool)]);
        assert_eq!(parse.proc_sig(), None, "bool.parse_str is no value");
        let from_str = lookup(Some("bool"), "from_str").unwrap();
        assert_eq!(from_str.signature().rets, [result(Type::Bool, "bool")]);
    }

    #[test]
    fn every_from_str_returns_a_result() {
        let parses: Vec<&StdFn> = FUNCTIONS.iter().filter(|f| f.name == "from_str").collect();
        assert!(
            parses.len() >= 3,
            "int, float and bool each have a from_str"
        );
        for parse in parses {
            let ns = parse.ns.unwrap_or("the prelude");
            assert!(parse.error.is_some(), "{ns}.from_str returns a result");
            let sig = parse.signature();
            let [Type::Result(ok, _)] = sig.rets.as_slice() else {
                panic!("{ns}.from_str returns one result: {:?}", sig.rets)
            };
            assert!(
                !matches!(**ok, Type::Optional(_)),
                "{ns}.from_str's value is never optional"
            );
        }
    }

    #[test]
    fn json_decode_takes_a_type_and_its_text() {
        let decode = lookup(Some("json"), "decode").unwrap();
        assert!(decode.takes_a_type());
        let sig = decode.signature();
        assert_eq!(sig.rets, [result(Type::Unknown, "json")]);
        let shapes: Vec<_> = sig.params.iter().map(shape).collect();
        assert_eq!(
            shapes,
            [("text", Some(&Type::String), false, Presence::Required),]
        );
        // No other function takes a type.
        let typed: Vec<_> = FUNCTIONS
            .iter()
            .filter(|f| f.takes_a_type())
            .map(|f| (f.ns, f.name))
            .collect();
        assert_eq!(typed, [(Some("json"), "decode")]);
    }

    #[test]
    fn json_encode_takes_json_data_and_a_named_indent() {
        let encode = lookup(Some("json"), "encode").unwrap();
        assert!(encode.takes_json_data());
        assert!(!encode.takes_a_type());
        assert!(encode.error.is_none());
        let sig = encode.signature();
        assert_eq!(sig.rets, [Type::String]);
        let shapes: Vec<_> = sig.params.iter().map(shape).collect();
        assert_eq!(
            shapes,
            [
                ("value", None, false, Presence::Required),
                ("indent", Some(&Type::Bool), true, Presence::Default),
            ]
        );
        assert!(matches!(sig.params[0].ty, ParamTy::JsonData));
        // No other function takes JSON data.
        let data: Vec<_> = FUNCTIONS
            .iter()
            .filter(|f| f.takes_json_data())
            .map(|f| (f.ns, f.name))
            .collect();
        assert_eq!(data, [(Some("json"), "encode")]);
    }

    #[test]
    fn rnd_draws_an_int_a_float_and_a_uuid_and_none_runs_at_load() {
        // §14.20: `int` takes its range, the other two nothing; none fails with an error,
        // and none runs at load, where a random value is not yet known.
        let int = |name: &'static str| (name, Some(&Type::Int), false, Presence::Required);
        for (name, params, rets) in [
            ("int", &[int("from"), int("to")][..], &[Type::Int][..]),
            ("float", &[][..], &[Type::Float][..]),
            ("uuid_v4", &[][..], &[Type::String][..]),
        ] {
            let drawn = lookup(Some("rnd"), name).unwrap();
            assert!(drawn.error.is_none(), "rnd.{name}");
            assert!(!drawn.at_load, "rnd.{name}");
            assert!(drawn.is_random(), "rnd.{name}");
            let sig = drawn.signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(shapes, params, "rnd.{name}");
            assert_eq!(sig.rets, rets, "rnd.{name}");
        }
        assert_eq!(
            members("rnd", agent::fixture()),
            ["int", "float", "uuid_v4"]
        );
        assert_eq!(namespaces_of("uuid_v4", agent::fixture()), ["rnd"]);
        assert!(!lookup(Some("time"), "now").unwrap().is_random());
    }

    #[test]
    fn list_holds_the_functions_that_call_a_proc_on_its_items() {
        // §14.24: each takes its list first and its proc after it, both positional, calls the
        // proc on the items, and runs at load.
        for (name, params) in [
            ("map", ["xs", "f"]),
            ("filter", ["xs", "keep"]),
            ("any", ["xs", "test"]),
            ("all", ["xs", "test"]),
            ("find", ["xs", "test"]),
            ("sort_by", ["xs", "key"]),
        ] {
            let f = lookup(Some("list"), name).unwrap();
            assert!(f.higher(), "list.{name}");
            assert!(f.calls_its_proc(), "list.{name}");
            assert!(f.at_load, "list.{name}");
            assert!(!f.value, "list.{name}");
            assert!(f.error.is_none(), "list.{name}");
            let sig = f.signature();
            let shapes: Vec<_> = sig
                .params
                .iter()
                .map(|p| (p.name.as_str(), p.named_only))
                .collect();
            assert_eq!(shapes, params.map(|p| (p, false)), "list.{name}");
            assert_eq!(namespaces_of(name, agent::fixture()), ["list"], "{name}");
        }
        let xs = &lookup(Some("list"), "map").unwrap().signature().params[0];
        assert!(matches!(xs.ty, ParamTy::AnyList));
        let any = lookup(Some("list"), "any").unwrap().signature();
        assert_eq!(any.rets, [Type::Bool]);
        assert!(!lookup(Some("list"), "sort").unwrap().higher());
        assert!(!lookup(Some("str"), "contains").unwrap().calls_its_proc());
    }

    #[test]
    fn fn_holds_compose_and_partial_alone() {
        // §14.21: both run at load and give a proc value; neither calls its proc.
        assert_eq!(members("fn", agent::fixture()), ["compose", "partial"]);
        for name in ["map", "filter", "any", "all", "find", "sort_by"] {
            assert!(lookup(Some("fn"), name).is_none(), "fn.{name}");
        }
        let compose = lookup(Some("fn"), "compose").unwrap();
        assert!(compose.higher(), "fn.compose");
        assert!(!compose.calls_its_proc(), "fn.compose calls nothing");
        assert!(compose.at_load, "fn.compose runs at load");
        let partial = lookup(Some("fn"), "partial").unwrap();
        assert!(partial.higher(), "fn.partial takes or gives a proc");
        assert!(partial.binds_a_proc(), "fn.partial gives a bound proc");
        assert!(partial.at_load, "fn.partial runs at load");
        assert!(!partial.calls_its_proc(), "fn.partial calls nothing");
        assert!(!partial.value, "fn.partial is no value");
    }

    #[test]
    fn list_holds_push_concat_and_what_reads_a_list() {
        // §14.24: `push` changes the caller's list through its `mut` first parameter and
        // runs only in a run; `concat` gives a new list and also runs at load, as do the
        // functions that read a list.
        assert_eq!(
            members("list", agent::fixture()),
            [
                "push", "concat", "contains", "sort", "reverse", "unique", "slice", "map",
                "filter", "any", "all", "find", "sort_by"
            ]
        );
        for name in ["contains", "sort", "reverse", "unique", "slice"] {
            assert!(
                lookup(None, name).is_none(),
                "{name} is no prelude function"
            );
            assert!(lookup(Some("list"), name).unwrap().at_load, "{name}");
        }
        assert_eq!(namespaces_of("contains", agent::fixture()), ["str", "list"]);
        assert_eq!(namespaces_of("slice", agent::fixture()), ["str", "list"]);
        assert_eq!(namespaces_of("push", agent::fixture()), ["git", "list"]);
        assert_eq!(namespaces_of("concat", agent::fixture()), ["list"]);
        assert_eq!(meant_namespace("push"), Some("list"));
        assert_eq!(meant_namespace("concat"), None);
        let push = lookup(Some("list"), "push").unwrap();
        assert!(!push.at_load);
        let sig = push.signature();
        assert_eq!(
            sig.written.as_deref(),
            Some("list.push(mut xs: list[T], x: T)")
        );
        assert_eq!(queue_place().written, None);
        assert_eq!(sig.rets, []);
        assert!(sig.params[0].mutable);
        assert!(matches!(sig.params[0].ty, ParamTy::AnyList));
        assert!(!sig.params[1].mutable);
        assert!(matches!(sig.params[1].ty, ParamTy::Added));
        let concat = lookup(Some("list"), "concat").unwrap();
        assert!(concat.at_load);
        let sig = concat.signature();
        assert!(sig.params.iter().all(|p| !p.mutable));
        assert!(matches!(sig.params[0].ty, ParamTy::AnyList));
        assert!(matches!(sig.params[1].ty, ParamTy::Joined));
        // No other std parameter takes `mut`.
        let muts: Vec<_> = FUNCTIONS
            .iter()
            .filter(|f| f.params.iter().any(|p| p.mutable))
            .map(|f| (f.ns, f.name))
            .collect();
        assert_eq!(muts, [(Some("list"), "push"), (Some("map"), "delete")]);
    }

    #[test]
    fn map_holds_what_reads_a_map_and_delete() {
        // §14.25: `keys`, `values` and `has_key` run at load; `delete` changes the caller's
        // map through its `mut` first parameter and runs only in a run.
        assert_eq!(
            members("map", agent::fixture()),
            ["keys", "values", "has_key", "delete"]
        );
        for name in ["keys", "values", "has_key", "delete_key"] {
            assert!(
                lookup(None, name).is_none(),
                "{name} is no prelude function"
            );
        }
        for name in ["keys", "values", "has_key"] {
            assert!(lookup(Some("map"), name).unwrap().at_load, "{name}");
            assert_eq!(namespaces_of(name, agent::fixture()), ["map"], "{name}");
        }
        let delete = lookup(Some("map"), "delete").unwrap();
        assert!(!delete.at_load);
        let sig = delete.signature();
        assert_eq!(sig.rets, []);
        assert!(sig.params[0].mutable);
        assert!(matches!(sig.params[0].ty, ParamTy::AnyMap));
        assert!(!sig.params[1].mutable);
        assert!(matches!(sig.params[1].ty, ParamTy::Key));
    }

    #[test]
    fn io_read_line_takes_an_optional_prompt_and_returns_an_optional_string() {
        let read = lookup(Some("io"), "read_line").unwrap();
        assert!(read.error.is_none());
        let sig = read.signature();
        let shapes: Vec<_> = sig.params.iter().map(shape).collect();
        assert_eq!(
            shapes,
            [("prompt", Some(&Type::String), false, Presence::Default)]
        );
        assert_eq!(sig.rets, [Type::optional(Type::String)]);
    }

    #[test]
    fn io_prints_take_one_string_and_return_nothing() {
        // `print` needs its text; `println` and `eprintln` alone write an empty line.
        for (name, presence) in [
            ("print", Presence::Required),
            ("println", Presence::Default),
            ("eprintln", Presence::Default),
        ] {
            let print = lookup(Some("io"), name).unwrap();
            assert!(print.error.is_none(), "{name}");
            let sig = print.signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(
                shapes,
                [("text", Some(&Type::String), false, presence)],
                "{name}"
            );
            assert!(sig.rets.is_empty(), "{name}");
        }
    }

    #[test]
    fn os_reads_take_no_argument_but_which_s_name() {
        // None of the three can fail (§14.12), so none hands back an error value.
        for (name, ret) in [("platform", Type::String), ("hostname", Type::String)] {
            let read = lookup(Some("os"), name).unwrap();
            assert!(read.error.is_none(), "{name}");
            let sig = read.signature();
            assert!(sig.params.is_empty(), "os.{name}");
            assert_eq!(sig.rets, [ret], "os.{name}");
        }
        let which = lookup(Some("os"), "which").unwrap();
        assert!(which.error.is_none());
        let sig = which.signature();
        let shapes: Vec<_> = sig.params.iter().map(shape).collect();
        assert_eq!(
            shapes,
            [("name", Some(&Type::String), false, Presence::Required)]
        );
        assert_eq!(sig.rets, [Type::optional(Type::String)]);
    }

    #[test]
    fn sha256_takes_a_text_or_a_path() {
        // `str.sha256` cannot fail; `fs.sha256` returns a result holding the `fs.Error`
        // every `fs` read gives (§14.13).
        for (ns, param, error) in [
            ("str", "text", None),
            ("fs", "path", Some(StdError::Of("fs"))),
        ] {
            let digest = lookup(Some(ns), "sha256").unwrap();
            assert_eq!(digest.error, error, "{ns}");
            let sig = digest.signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(
                shapes,
                [(param, Some(&Type::String), false, Presence::Required)],
                "{ns}.sha256"
            );
        }
        let text = lookup(Some("str"), "sha256").unwrap().signature();
        assert_eq!(text.rets, [Type::String]);
        let file = lookup(Some("fs"), "sha256").unwrap().signature();
        assert_eq!(file.rets, [result(Type::String, "fs")]);
    }

    #[test]
    fn math_signatures_take_numbers() {
        // No math function hands back an error: each fault fails the run (§14.15). `abs`
        // takes an int or a float, and `min`, `max` and `sum` a list of either, each
        // returning the number it got; the rest take and give floats.
        let float = |name| (name, Some(&Type::Float), false, Presence::Required);
        for (name, params) in [
            (
                "round",
                vec![
                    float("x"),
                    ("places", Some(&Type::Int), true, Presence::Default),
                ],
            ),
            ("floor", vec![float("x")]),
            ("ceil", vec![float("x")]),
            ("pow", vec![float("x"), float("y")]),
        ] {
            let f = lookup(Some("math"), name).unwrap();
            assert!(f.error.is_none(), "math.{name}");
            assert!(!f.returns_its_number(), "math.{name}");
            let sig = f.signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(shapes, params, "math.{name}");
            assert_eq!(sig.rets, [Type::Float], "math.{name}");
        }
        for (name, param) in [("abs", "x"), ("min", "xs"), ("max", "xs"), ("sum", "xs")] {
            let f = lookup(Some("math"), name).unwrap();
            assert!(f.error.is_none(), "math.{name}");
            assert!(f.returns_its_number(), "math.{name}");
            let sig = f.signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(
                shapes,
                [(param, None, false, Presence::Required)],
                "math.{name}"
            );
            let kind = &sig.params[0].ty;
            if name == "abs" {
                assert!(matches!(kind, ParamTy::Number), "{kind:?}");
            } else {
                assert!(matches!(kind, ParamTy::Numbers), "math.{name}: {kind:?}");
            }
            assert_eq!(sig.rets, [Type::Unknown], "math.{name}");
        }
    }

    #[test]
    fn csv_calls_take_text_and_a_named_separator() {
        // The decoders return a result holding their rows or a `csv.Error`, as `fs.read_file`
        // does; `encode` cannot fail, so it returns its text alone (§14.16).
        let strings = Type::List(Box::new(Type::String));
        let sep = ("sep", Some(&Type::String), true, Presence::Default);
        for (name, rows) in [
            (
                "decode",
                Type::List(Box::new(Type::Map(
                    Box::new(Type::String),
                    Box::new(Type::String),
                ))),
            ),
            ("decode_rows", Type::List(Box::new(strings.clone()))),
        ] {
            let decode = lookup(Some("csv"), name).unwrap();
            assert_eq!(decode.error, Some(StdError::Of("csv")), "{name}");
            let sig = decode.signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(
                shapes,
                [
                    ("text", Some(&Type::String), false, Presence::Required),
                    sep
                ],
                "csv.{name}"
            );
            assert_eq!(sig.rets, [result(rows, "csv")], "csv.{name}");
        }
        let encode = lookup(Some("csv"), "encode").unwrap();
        assert!(encode.error.is_none());
        let sig = encode.signature();
        let shapes: Vec<_> = sig.params.iter().map(shape).collect();
        let table = Type::List(Box::new(strings));
        assert_eq!(
            shapes,
            [("rows", Some(&table), false, Presence::Required), sep]
        );
        assert_eq!(sig.rets, [Type::String]);
    }

    #[test]
    fn http_calls_take_a_url_and_named_headers_and_timeout() {
        // Each returns a result holding a response or a `net.Http_Error`, as `fs.read_file`
        // does; a status of 400 or more is still a response (§14.17).
        let headers = Type::Map(Box::new(Type::String), Box::new(Type::String));
        let url = ("url", Some(&Type::String), false, Presence::Required);
        let named = [
            ("headers", Some(&headers), true, Presence::Default),
            ("timeout", Some(&Type::Duration), true, Presence::Default),
        ];
        let rets = [Type::Result(
            Box::new(Type::HttpResponse),
            Box::new(Type::Error(ErrorOf::Http)),
        )];
        let body = ("body", Some(&Type::String), false, Presence::Required);
        let method = ("method", Some(&Type::String), false, Presence::Required);
        let named_body = ("body", Some(&Type::String), true, Presence::Default);
        for (name, params) in [
            ("http_get", vec![url]),
            ("http_post", vec![url, body]),
            ("http_request", vec![method, url, named_body]),
        ] {
            let call = lookup(Some("net"), name).unwrap();
            assert_eq!(call.error, Some(StdError::Http), "{name}");
            let sig = call.signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            let want: Vec<_> = params.into_iter().chain(named).collect();
            assert_eq!(shapes, want, "net.{name}");
            assert_eq!(sig.rets, rets, "net.{name}");
        }
    }

    #[test]
    fn fake_http_takes_a_url_and_an_http_answer() {
        let fake = lookup(Some(TEST), "fake_http").unwrap();
        assert!(fake.only_for_tests());
        let answer = Type::Result(
            Box::new(Type::HttpResponse),
            Box::new(Type::Error(ErrorOf::Http)),
        );
        let sig = fake.signature();
        let shapes: Vec<_> = sig.params.iter().map(shape).collect();
        assert_eq!(
            shapes,
            [
                ("url", Some(&Type::String), false, Presence::Required),
                ("answer", Some(&answer), false, Presence::Required),
            ]
        );
        assert_eq!(sig.rets, Vec::<Type>::new());
    }

    #[test]
    fn the_http_fakes_answer_the_three_net_calls_only() {
        let answered: Vec<_> = FUNCTIONS
            .iter()
            .filter(|f| f.answered_by_http_fakes())
            .map(|f| (f.ns, f.name))
            .collect();
        assert_eq!(
            answered,
            [
                (Some("net"), "http_get"),
                (Some("net"), "http_post"),
                (Some("net"), "http_request"),
            ]
        );
    }

    #[test]
    fn fake_fs_takes_a_map_of_files() {
        let fake = lookup(Some(TEST), "fake_fs").unwrap();
        assert!(fake.only_for_tests());
        let files = Type::Map(Box::new(Type::String), Box::new(Type::String));
        let sig = fake.signature();
        let shapes: Vec<_> = sig.params.iter().map(shape).collect();
        assert_eq!(shapes, [("files", Some(&files), false, Presence::Required)]);
        assert_eq!(sig.rets, Vec::<Type>::new());
    }

    #[test]
    fn the_fake_file_system_answers_every_fs_call_but_the_withables_and_two_path_calls() {
        let answered: Vec<_> = FUNCTIONS
            .iter()
            .filter(|f| f.answered_by_fake_fs())
            .map(|f| (f.ns, f.name))
            .collect();
        let mut want: Vec<_> = [
            "read_file",
            "write_file",
            "is_file",
            "is_dir",
            "exists",
            "make_dir",
            "remove_file",
            "remove_dir",
            "list_dir",
            "glob",
            "copy",
            "move",
            "append_file",
            "stat",
            "sha256",
            "symlink",
        ]
        .into_iter()
        .map(|name| (Some("fs"), name))
        .collect();
        want.extend([(Some("path"), "abs"), (Some("path"), "home")]);
        let mut answered_sorted = answered.clone();
        answered_sorted.sort_unstable();
        want.sort_unstable();
        assert_eq!(answered_sorted, want);
        assert_eq!(answered.len(), 18);
        for withable in ["temp_dir", "lock"] {
            assert!(!lookup(Some("fs"), withable).unwrap().answered_by_fake_fs());
        }
    }

    #[test]
    fn path_calls_take_strings_and_cannot_fail() {
        // Each reads text alone, or the home directory, so none hands back an error value
        // (§14.18).
        let parts = Type::List(Box::new(Type::String));
        let p = ("p", Some(&Type::String), false, Presence::Required);
        for (name, params, ret) in [
            (
                "join",
                vec![("parts", Some(&parts), false, Presence::Required)],
                Type::String,
            ),
            ("base", vec![p], Type::String),
            ("dir", vec![p], Type::String),
            ("ext", vec![p], Type::String),
            ("abs", vec![p], Type::String),
            ("home", vec![], Type::optional(Type::String)),
        ] {
            let call = lookup(Some("path"), name).unwrap();
            assert!(call.error.is_none(), "{name}");
            let sig = call.signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(shapes, params, "path.{name}");
            assert_eq!(sig.rets, [ret], "path.{name}");
        }
    }

    #[test]
    fn str_calls_take_strings_and_cannot_fail() {
        // Each has a value for every input, an empty `sep` or `old` included, so none hands
        // back an error value (§14.19).
        let xs = Type::List(Box::new(Type::String));
        let string = Type::String;
        let req = |name| (name, Some(&string), false, Presence::Required);
        for (name, params, ret) in [
            ("split", vec![req("s"), req("sep")], xs.clone()),
            (
                "join",
                vec![("xs", Some(&xs), false, Presence::Required), req("sep")],
                Type::String,
            ),
            ("lines", vec![req("s")], xs.clone()),
            ("trim", vec![req("s")], Type::String),
            ("trim_start", vec![req("s")], Type::String),
            ("trim_end", vec![req("s")], Type::String),
            (
                "replace",
                vec![req("s"), req("old"), req("new")],
                Type::String,
            ),
            ("contains", vec![req("s"), req("sub")], Type::Bool),
            ("starts_with", vec![req("s"), req("prefix")], Type::Bool),
            ("ends_with", vec![req("s"), req("suffix")], Type::Bool),
            ("lower", vec![req("s")], Type::String),
            ("upper", vec![req("s")], Type::String),
        ] {
            let call = lookup(Some("str"), name).unwrap();
            assert!(call.error.is_none(), "{name}");
            let sig = call.signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(shapes, params, "str.{name}");
            assert_eq!(sig.rets, [ret], "str.{name}");
        }
    }

    #[test]
    fn git_calls_take_revisions_and_hand_back_a_git_error() {
        // The reads return a result holding a `git.Error`, as `fs.read_file` does, and the
        // writes a result of `nil` and a `git.Error` (§14.5). Each ends with the named-only
        // `repo` it acts on, but `clone`, which makes a checkout.
        let git_error = result(Type::Nil, "git");
        let string = |name| (name, Some(&Type::String), false, Presence::Required);
        let strings = Type::List(Box::new(Type::String));
        let off = |name| (name, Some(&Type::Bool), true, Presence::Default);
        let opt_str = Type::optional(Type::String);
        let repo = ("repo", Some(&opt_str), true, Presence::Default);
        for (name, params, ret) in [
            ("rev_parse", vec![string("rev"), repo], Type::String),
            ("current_branch", vec![repo], Type::optional(Type::String)),
            ("is_clean", vec![repo], Type::Bool),
            (
                "is_merged",
                vec![
                    string("commit"),
                    ("into", Some(&Type::String), true, Presence::Required),
                    repo,
                ],
                Type::Bool,
            ),
            (
                "changed_files",
                vec![
                    string("from"),
                    ("to", Some(&Type::String), true, Presence::Default),
                    repo,
                ],
                strings.clone(),
            ),
        ] {
            let read = lookup(Some("git"), name).unwrap();
            assert_eq!(read.error, Some(StdError::Of("git")), "{name}");
            let sig = read.signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(shapes, params, "git.{name}");
            assert_eq!(sig.rets, [result(ret, "git")], "git.{name}");
        }
        for (name, params) in [
            ("checkout", vec![string("rev"), repo]),
            ("reset", vec![string("rev"), off("hard"), repo]),
            ("rebase", vec![string("onto"), repo]),
            (
                "add",
                vec![("paths", Some(&strings), false, Presence::Required), repo],
            ),
            ("commit", vec![string("message"), repo]),
            (
                "push",
                vec![string("remote"), string("ref"), off("force"), repo],
            ),
            ("clone", vec![string("url"), string("dir")]),
        ] {
            let write = lookup(Some("git"), name).unwrap();
            assert_eq!(write.error, Some(StdError::Of("git")), "git.{name}");
            let sig = write.signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(shapes, params, "git.{name}");
            assert_eq!(sig.rets, std::slice::from_ref(&git_error), "git.{name}");
        }
        // `fetch` runs a program and `worktree` is a withable, and both take `repo` too.
        for (name, params) in [
            ("fetch", vec![string("remote"), string("ref"), repo]),
            ("worktree", vec![string("rev"), repo]),
        ] {
            let sig = lookup(Some("git"), name).unwrap().signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(shapes, params, "git.{name}");
        }
    }

    #[test]
    fn re_calls_return_a_result() {
        // Each takes its text first and its pattern by name, and returns a result holding an
        // `re.Error`, as `fs.read_file` does (§14.14).
        let read = [
            ("s", Some(&Type::String), false, Presence::Required),
            ("pattern", Some(&Type::String), true, Presence::Required),
        ];
        for (name, ret, params) in [
            ("match", Type::Bool, &read[..]),
            ("find_all", Type::List(Box::new(Type::String)), &read[..]),
            (
                "replace",
                Type::String,
                &[
                    read[0],
                    read[1],
                    ("replacement", Some(&Type::String), true, Presence::Required),
                ][..],
            ),
        ] {
            let sig = lookup(Some("re"), name).unwrap().signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(shapes, params, "re.{name}");
            assert_eq!(sig.rets, [result(ret, "re")], "re.{name}");
        }
    }

    #[test]
    fn time_reads_take_and_give_a_time() {
        let param = |name, ty| (name, Some(ty), false, Presence::Required);
        let t = param("t", &Type::Time);
        let layout = param("layout", &Type::String);
        for (name, params, rets) in [
            ("now", &[][..], &[Type::Time][..]),
            ("since", &[t][..], &[Type::Duration][..]),
            ("to_unix", &[t][..], &[Type::Int][..]),
            (
                "from_unix",
                &[param("seconds", &Type::Int)][..],
                &[Type::Time][..],
            ),
            ("today", &[][..], &[Type::Time][..]),
            (
                "add",
                &[t, param("d", &Type::Duration)][..],
                &[Type::Time][..],
            ),
            ("weekday", &[t][..], &[Type::weekday()][..]),
            ("format", &[t, layout][..], &[Type::String][..]),
            (
                "parse",
                &[param("text", &Type::String), layout][..],
                &[result(Type::Time, "time")][..],
            ),
        ] {
            let read = lookup(Some("time"), name).unwrap();
            assert_eq!(
                read.error,
                (name == "parse").then_some(StdError::Of("time")),
                "time.{name}"
            );
            let sig = read.signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(shapes, params, "time.{name}");
            assert_eq!(sig.rets, rets, "time.{name}");
        }
    }

    /// §5.7: `T?` is absence only. A std call reports a failure as the `Err` of a result, so
    /// an optional non-error value it returns, in a result's `Ok` or on its own, means "not
    /// there": `bool.parse_str`'s `nil` is a text that holds no flag.
    #[test]
    fn no_std_call_reports_a_failure_as_nil() {
        const ABSENCE: &[(Option<&str>, &str)] = &[
            (Some("git"), "current_branch"),
            (Some("env"), "get"),
            (Some("bool"), "parse_str"),
            (Some("io"), "read_line"),
            (Some("os"), "which"),
            (Some("path"), "home"),
        ];
        let optional: Vec<_> = FUNCTIONS
            .iter()
            .filter(|f| {
                f.signature().rets.iter().any(|ty| {
                    let value = match ty {
                        Type::Result(value, _) => value,
                        ty => ty,
                    };
                    matches!(value, Type::Optional(inner) if !matches!(**inner, Type::Error(_)))
                })
            })
            .map(|f| (f.ns, f.name))
            .collect();
        assert_eq!(optional, ABSENCE);
    }

    #[test]
    fn std_functions_lists_every_entry_of_the_table() {
        let all = std_functions();
        assert_eq!(all.len(), FUNCTIONS.len());
        for (i, f) in FUNCTIONS.iter().enumerate() {
            assert_eq!(all[i], (f.ns, f.name), "entry {i} is out of place");
        }
        let distinct: std::collections::BTreeSet<_> = all.iter().collect();
        assert_eq!(distinct.len(), all.len(), "a function is listed twice");
        for pair in std_at_load() {
            assert!(
                all.contains(&pair),
                "{pair:?} runs at load but is not listed"
            );
        }
    }

    #[test]
    fn the_functions_that_run_at_load_are_these() {
        // A function joins or leaves this list on purpose: each one here has a twin a call
        // at load runs, which the engine's parity test holds to the run's answer.
        let marked: Vec<String> = std_at_load()
            .into_iter()
            .map(|(ns, name)| ns.map_or_else(|| name.to_owned(), |ns| format!("{ns}.{name}")))
            .collect();
        assert_eq!(
            marked,
            [
                "len",
                "int",
                "float",
                "fail",
                "ok",
                "env.get",
                "time.to_unix",
                "time.from_unix",
                "time.add",
                "time.weekday",
                "time.format",
                "time.parse",
                "time.to_str",
                "int.from_str",
                "int.to_str",
                "float.from_str",
                "float.to_str",
                "bool.from_str",
                "bool.to_str",
                "bool.parse_str",
                "duration.to_str",
                "json.decode",
                "json.encode",
                "os.platform",
                "os.hostname",
                "re.match",
                "re.find_all",
                "re.replace",
                "math.round",
                "math.floor",
                "math.ceil",
                "math.abs",
                "math.pow",
                "math.min",
                "math.max",
                "math.sum",
                "csv.decode",
                "csv.decode_rows",
                "csv.encode",
                "path.join",
                "path.base",
                "path.dir",
                "path.ext",
                "str.split",
                "str.join",
                "str.lines",
                "str.trim",
                "str.trim_start",
                "str.trim_end",
                "str.replace",
                "str.contains",
                "str.starts_with",
                "str.ends_with",
                "str.lower",
                "str.upper",
                "str.slice",
                "str.sha256",
                "str.from_enum",
                "fn.compose",
                "fn.partial",
                "list.concat",
                "list.contains",
                "list.sort",
                "list.reverse",
                "list.unique",
                "list.slice",
                "list.map",
                "list.filter",
                "list.any",
                "list.all",
                "list.find",
                "list.sort_by",
                "map.keys",
                "map.values",
                "map.has_key",
                "result.is_ok",
                "result.is_err",
            ],
            "the std functions marked to run at load"
        );
    }

    #[test]
    fn the_str_parsers_are_the_calls_a_str_first_parameter_pipes() {
        // Outside `str`, whose own type is the `str` a first parameter is, a call pipes on a
        // `str` first parameter only by what it returns: the type, a result of it or an
        // optional of it.
        let mut parsers: Vec<String> = FUNCTIONS
            .iter()
            .filter(|f| {
                f.ns.is_some_and(|ns| ns != "str" && TYPE_PACKAGES.contains(&ns))
            })
            .filter(|f| f.params.first().is_some_and(|p| p.ty == StdTy::Str))
            .filter(|f| pipes_first(f.ns, f.name))
            .map(StdFn::qualified)
            .collect();
        parsers.sort();
        assert_eq!(
            parsers,
            [
                "bool.from_str",
                "bool.parse_str",
                "float.from_str",
                "int.from_str",
                "time.parse"
            ]
        );
    }

    #[test]
    fn a_call_on_its_own_types_value_pipes() {
        for (ns, name) in [
            (Some("str"), "trim"),
            (Some("int"), "to_str"),
            (Some("float"), "to_str"),
            (Some("bool"), "to_str"),
            (Some("duration"), "to_str"),
            (Some("list"), "map"),
            (Some("list"), "sort"),
            (Some("list"), "contains"),
            (Some("map"), "keys"),
            (Some("map"), "has_key"),
            (Some("result"), "is_ok"),
            (Some("time"), "weekday"),
            (Some("time"), "format"),
            (None, "ok"),
        ] {
            assert!(lookup(ns, name).is_some(), "{ns:?}.{name} is declared");
            assert!(pipes_first(ns, name), "{ns:?}.{name}");
        }
    }

    #[test]
    fn a_call_on_another_type_stays_a_call() {
        for (ns, name) in [
            (Some("str"), "join"),
            (Some("str"), "from_enum"),
            (Some("time"), "sleep"),
            (Some("time"), "from_unix"),
            (Some("time"), "now"),
            (Some("fs"), "read_file"),
            (Some("re"), "match"),
            (Some("math"), "abs"),
        ] {
            assert!(lookup(ns, name).is_some(), "{ns:?}.{name} is declared");
            assert!(!pipes_first(ns, name), "{ns:?}.{name}");
        }
        assert!(!pipes_first(Some("str"), "no_such_function"));
    }
}
