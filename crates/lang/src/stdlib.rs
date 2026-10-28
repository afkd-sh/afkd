//! The signatures of lang-v2 §14: the prelude and the std namespaces' functions, as the
//! checker binds calls against them. A std function that can fail returns its result or
//! its package's error and never fails the run by itself (§7.9); every optional
//! parameter writes its default in its signature, as a proc's does.

use crate::types::{AgentKind, ErrorOf, ParamTy, Presence, SigParam, Signature, Type};

/// A type a std signature names, in a form a `static` can hold.
#[derive(Debug, Clone, Copy)]
enum StdTy {
    Int,
    Float,
    Bool,
    Str,
    Duration,
    /// `time.Time`
    Time,
    /// `map[string]`
    Env,
    Sandbox,
    Service,
    Queue,
    /// The std package's `<name>.Error?`: `fs.Error?`.
    Error(&'static str),
    /// `string?`
    OptStr,
    /// `bool?`
    OptBool,
    /// `int?`
    OptInt,
    /// `float?`
    OptFloat,
    /// `list[string]`
    StrList,
    /// `list[int]`
    IntList,
    ProcessResult,
    Scope,
    /// The vendor kind's `<kind>.Agent`.
    Agent(&'static str),
    /// The vendor kind's `<kind>.Session`.
    Session(&'static str),
    /// A list, map or string.
    Sized,
    /// A map of any value type.
    AnyMap,
    /// A map's key: a string or an enum value.
    Key,
    /// A list of any item type.
    AnyList,
    /// One item of the list the call's `AnyList` parameter takes.
    Item,
    /// `never`: `fail`'s, which never returns.
    Never,
    /// `sh`'s command: a string or a `list[string]`.
    Command,
}

impl StdTy {
    fn param(self) -> ParamTy {
        match self {
            StdTy::Sized => ParamTy::Sized,
            StdTy::AnyMap => ParamTy::AnyMap,
            StdTy::Key => ParamTy::Key,
            StdTy::AnyList => ParamTy::AnyList,
            StdTy::Item => ParamTy::Item,
            StdTy::Command => ParamTy::Command,
            ty => ParamTy::Is(ty.ty()),
        }
    }

    fn ty(self) -> Type {
        match self {
            StdTy::Int => Type::Int,
            StdTy::Float => Type::Float,
            StdTy::Bool => Type::Bool,
            StdTy::Str => Type::String,
            StdTy::Duration => Type::Duration,
            StdTy::Time => Type::Time,
            StdTy::Env => Type::Map(Box::new(Type::String)),
            StdTy::Sandbox => Type::Sandbox,
            StdTy::Service => Type::Service,
            StdTy::Queue => Type::Queue,
            StdTy::Error(ns) => Type::optional(Type::Error(ErrorOf::Std(ns))),
            StdTy::OptStr => Type::optional(Type::String),
            StdTy::OptBool => Type::optional(Type::Bool),
            StdTy::OptInt => Type::optional(Type::Int),
            StdTy::OptFloat => Type::optional(Type::Float),
            StdTy::StrList => Type::List(Box::new(Type::String)),
            StdTy::IntList => Type::List(Box::new(Type::Int)),
            StdTy::ProcessResult => Type::ProcessResult,
            StdTy::Scope => Type::Scope,
            StdTy::Agent(kind) => Type::Agent(AgentKind::Vendor(kind)),
            StdTy::Session(kind) => Type::Session(AgentKind::Vendor(kind)),
            StdTy::Never => Type::Never,
            StdTy::Sized
            | StdTy::AnyMap
            | StdTy::Key
            | StdTy::AnyList
            | StdTy::Item
            | StdTy::Command => Type::Unknown,
        }
    }
}

/// One parameter of a std function.
#[derive(Debug)]
struct StdParam {
    name: &'static str,
    ty: StdTy,
    named_only: bool,
    presence: Presence,
}

/// A prelude or std function (§14).
#[derive(Debug)]
pub(crate) struct StdFn {
    /// Its namespace; `None` for the prelude.
    pub(crate) ns: Option<&'static str>,
    /// Its name.
    pub(crate) name: &'static str,
    params: &'static [StdParam],
    ret: Option<StdTy>,
    /// Hands its failure back as a last value beside its first (§5.4, §7.9).
    pub(crate) error_value: Option<ErrorValue>,
}

/// A failure handed back as a last value beside the first (§5.4, §7.9).
#[derive(Debug, Clone, Copy)]
pub(crate) struct ErrorValue {
    /// Its package's error type, `nil` when the call worked: `fs.Error?`, `git.Error?`,
    /// `strconv.Error?`, `json.Error?`.
    error: StdTy,
    /// What a hint names the first value in a destructuring: `text`, `merged`, `n`.
    pub(crate) name: &'static str,
}

impl StdFn {
    /// The signature a call in script code binds against (§3.7): package main's `main`, in
    /// every load, and the rest of a script but its services' slots. A script runs outside
    /// the daemon's services and queues, so the daemon calls that take one take its
    /// identity as a `string`, which the daemon judges at run time. Every other function's
    /// is [`StdFn::signature`].
    pub(crate) fn script_signature(&self) -> Signature {
        let mut sig = self.signature();
        if self.ns == Some("daemon") && SCRIPT_NAMED.contains(&self.name) {
            sig.params[0].ty = ParamTy::Is(Type::String);
        }
        sig
    }

    /// The signature a call binds against.
    pub(crate) fn signature(&self) -> Signature {
        let params = self
            .params
            .iter()
            .map(|p| SigParam {
                name: p.name.to_string(),
                ty: p.ty.param(),
                named_only: p.named_only,
                presence: p.presence,
                at: None,
            })
            .collect();
        let error = self.error_value.map(|e| e.error.ty());
        Signature {
            params,
            rets: self.ret.map(StdTy::ty).into_iter().chain(error).collect(),
            at: None,
        }
    }
}

const fn pos(name: &'static str, ty: StdTy) -> StdParam {
    StdParam {
        name,
        ty,
        named_only: false,
        presence: Presence::Required,
    }
}

/// A positional parameter whose default its signature writes.
const fn default(name: &'static str, ty: StdTy) -> StdParam {
    StdParam {
        name,
        ty,
        named_only: false,
        presence: Presence::Default,
    }
}

const fn named(name: &'static str, ty: StdTy, presence: Presence) -> StdParam {
    StdParam {
        name,
        ty,
        named_only: true,
        presence,
    }
}

/// `daemon.start/stop/restart/run`'s parameters: the service, then `wait`, which defaults to
/// `nil` (the automatic choice), and `timeout`, which defaults to 10m (§14.3).
const SERVICE_ACTION: &[StdParam] = &[
    pos("s", StdTy::Service),
    named("wait", StdTy::OptBool, Presence::Default),
    named("timeout", StdTy::Duration, Presence::Default),
];

/// The `daemon` functions whose first parameter, a declared service or queue, a script
/// names by its identity instead (§3.7).
const SCRIPT_NAMED: &[&str] = &[
    "start",
    "stop",
    "restart",
    "run",
    "set_capacity",
    "reset_capacity",
];

const fn fun(
    ns: Option<&'static str>,
    name: &'static str,
    params: &'static [StdParam],
    ret: Option<StdTy>,
) -> StdFn {
    StdFn {
        ns,
        name,
        params,
        ret,
        error_value: None,
    }
}

/// A strconv parse's failure (§14.9): the number beside it is `0`, and there is no one-value
/// form.
const PARSE_ERROR: ErrorValue = ErrorValue {
    error: StdTy::Error("strconv"),
    name: "n",
};

/// A json single getter's failure (§14.10): the value beside it is `nil`.
const JSON_ONE: ErrorValue = ErrorValue {
    error: StdTy::Error("json"),
    name: "value",
};

/// A json list getter's failure (§14.10): the list beside it is empty.
const JSON_LIST: ErrorValue = ErrorValue {
    error: StdTy::Error("json"),
    name: "values",
};

/// A json getter's parameters: the JSON text, then the path to read (§14.10).
const JSON_GET: &[StdParam] = &[pos("text", StdTy::Str), pos("path", StdTy::Str)];

/// The proc a vendor package opens a conversation with (§9.5).
pub(crate) const SESSION_OPEN: &str = "session_open";

/// Every prelude and std function.
static FUNCTIONS: &[StdFn] = &[
    // §14.1
    fun(
        None,
        "sh",
        &[
            pos("cmd", StdTy::Command),
            named("timeout", StdTy::Duration, Presence::Default),
            named("detached", StdTy::Bool, Presence::Default),
            named("capture", StdTy::Bool, Presence::Default),
            named("cwd", StdTy::Str, Presence::Default),
            named("env", StdTy::Env, Presence::Default),
        ],
        Some(StdTy::ProcessResult),
    ),
    fun(
        None,
        "sandbox",
        &[pos("s", StdTy::Sandbox)],
        Some(StdTy::Scope),
    ),
    fun(None, "queue", &[pos("q", StdTy::Queue)], Some(StdTy::Scope)),
    fun(None, "len", &[pos("x", StdTy::Sized)], Some(StdTy::Int)),
    fun(
        None,
        "delete_key",
        &[pos("m", StdTy::AnyMap), pos("key", StdTy::Key)],
        None,
    ),
    fun(
        None,
        "has_key",
        &[pos("m", StdTy::AnyMap), pos("key", StdTy::Key)],
        Some(StdTy::Bool),
    ),
    fun(
        None,
        "contains",
        &[pos("xs", StdTy::AnyList), pos("x", StdTy::Item)],
        Some(StdTy::Bool),
    ),
    fun(None, "int", &[pos("x", StdTy::Float)], Some(StdTy::Int)),
    fun(None, "float", &[pos("x", StdTy::Int)], Some(StdTy::Float)),
    fun(
        None,
        "fail",
        &[default("reason", StdTy::Str)],
        Some(StdTy::Never),
    ),
    // §14.2
    StdFn {
        error_value: Some(ErrorValue {
            error: StdTy::Error("fs"),
            name: "text",
        }),
        ..fun(
            Some("fs"),
            "read_file",
            &[pos("path", StdTy::Str)],
            Some(StdTy::Str),
        )
    },
    fun(
        Some("fs"),
        "write_file",
        &[pos("path", StdTy::Str), pos("text", StdTy::Str)],
        Some(StdTy::Error("fs")),
    ),
    fun(
        Some("fs"),
        "is_file",
        &[pos("path", StdTy::Str)],
        Some(StdTy::Bool),
    ),
    fun(
        Some("fs"),
        "is_dir",
        &[pos("path", StdTy::Str)],
        Some(StdTy::Bool),
    ),
    fun(
        Some("fs"),
        "exists",
        &[pos("path", StdTy::Str)],
        Some(StdTy::Bool),
    ),
    fun(
        Some("fs"),
        "make_dir",
        &[
            pos("path", StdTy::Str),
            named("parents", StdTy::Bool, Presence::Default),
        ],
        Some(StdTy::Error("fs")),
    ),
    fun(
        Some("fs"),
        "remove_file",
        &[
            pos("path", StdTy::Str),
            named("force", StdTy::Bool, Presence::Default),
        ],
        Some(StdTy::Error("fs")),
    ),
    fun(
        Some("fs"),
        "remove_dir",
        &[
            pos("path", StdTy::Str),
            named("recursive", StdTy::Bool, Presence::Default),
            named("force", StdTy::Bool, Presence::Default),
        ],
        Some(StdTy::Error("fs")),
    ),
    // §14.3
    fun(
        Some("daemon"),
        "start",
        SERVICE_ACTION,
        Some(StdTy::Error("daemon")),
    ),
    fun(
        Some("daemon"),
        "stop",
        SERVICE_ACTION,
        Some(StdTy::Error("daemon")),
    ),
    fun(
        Some("daemon"),
        "restart",
        SERVICE_ACTION,
        Some(StdTy::Error("daemon")),
    ),
    fun(
        Some("daemon"),
        "run",
        SERVICE_ACTION,
        Some(StdTy::Error("daemon")),
    ),
    // §14.4
    fun(Some("daemon"), "reload", &[], Some(StdTy::Error("daemon"))),
    fun(Some("daemon"), "quit", &[], Some(StdTy::Error("daemon"))),
    fun(
        Some("daemon"),
        "set_capacity",
        &[pos("q", StdTy::Queue), pos("capacity", StdTy::Int)],
        Some(StdTy::Error("daemon")),
    ),
    fun(
        Some("daemon"),
        "reset_capacity",
        &[pos("q", StdTy::Queue)],
        Some(StdTy::Error("daemon")),
    ),
    // §14.5
    fun(
        Some("git"),
        "fetch",
        &[pos("remote", StdTy::Str), pos("ref", StdTy::Str)],
        Some(StdTy::ProcessResult),
    ),
    StdFn {
        error_value: Some(ErrorValue {
            error: StdTy::Error("git"),
            name: "merged",
        }),
        ..fun(
            Some("git"),
            "is_merged",
            &[
                pos("commit", StdTy::Str),
                named("into", StdTy::Str, Presence::Required),
            ],
            Some(StdTy::Bool),
        )
    },
    fun(
        Some("git"),
        "worktree",
        &[pos("rev", StdTy::Str)],
        Some(StdTy::Scope),
    ),
    // §14.6
    fun(
        Some("env"),
        "get",
        &[pos("name", StdTy::Str)],
        Some(StdTy::OptStr),
    ),
    fun(
        Some("env"),
        "vars",
        &[pos("vars", StdTy::Env)],
        Some(StdTy::Scope),
    ),
    // §14.8
    fun(Some("time"), "sleep", &[pos("d", StdTy::Duration)], None),
    fun(Some("time"), "now", &[], Some(StdTy::Time)),
    fun(
        Some("time"),
        "since",
        &[pos("t", StdTy::Time)],
        Some(StdTy::Duration),
    ),
    fun(
        Some("time"),
        "to_unix",
        &[pos("t", StdTy::Time)],
        Some(StdTy::Int),
    ),
    // §14.9
    StdFn {
        error_value: Some(PARSE_ERROR),
        ..fun(
            Some("strconv"),
            "parse_int",
            &[pos("s", StdTy::Str)],
            Some(StdTy::Int),
        )
    },
    StdFn {
        error_value: Some(PARSE_ERROR),
        ..fun(
            Some("strconv"),
            "parse_float",
            &[pos("s", StdTy::Str)],
            Some(StdTy::Float),
        )
    },
    // §14.10
    StdFn {
        error_value: Some(JSON_ONE),
        ..fun(Some("json"), "string", JSON_GET, Some(StdTy::OptStr))
    },
    StdFn {
        error_value: Some(JSON_ONE),
        ..fun(Some("json"), "int", JSON_GET, Some(StdTy::OptInt))
    },
    StdFn {
        error_value: Some(JSON_ONE),
        ..fun(Some("json"), "float", JSON_GET, Some(StdTy::OptFloat))
    },
    StdFn {
        error_value: Some(JSON_ONE),
        ..fun(Some("json"), "bool", JSON_GET, Some(StdTy::OptBool))
    },
    StdFn {
        error_value: Some(JSON_LIST),
        ..fun(Some("json"), "strings", JSON_GET, Some(StdTy::StrList))
    },
    StdFn {
        error_value: Some(JSON_LIST),
        ..fun(Some("json"), "ints", JSON_GET, Some(StdTy::IntList))
    },
    // §14.11
    fun(
        Some("io"),
        "read_line",
        &[default("prompt", StdTy::Str)],
        Some(StdTy::OptStr),
    ),
    fun(Some("io"), "print", &[pos("text", StdTy::Str)], None),
    fun(Some("io"), "println", &[default("text", StdTy::Str)], None),
    fun(Some("io"), "eprintln", &[default("text", StdTy::Str)], None),
    // §9.5
    fun(
        Some("claude"),
        SESSION_OPEN,
        &[
            pos("agent", StdTy::Agent("claude")),
            default("key", StdTy::OptStr),
        ],
        Some(StdTy::Session("claude")),
    ),
    fun(
        Some("codex"),
        SESSION_OPEN,
        &[
            pos("agent", StdTy::Agent("codex")),
            default("key", StdTy::OptStr),
        ],
        Some(StdTy::Session("codex")),
    ),
];

/// Old spellings that are errors naming the function they were renamed to:
/// `(namespace, old name, new name)`.
const RENAMED: &[(&str, &str, &str)] = &[
    ("fs", "read", "read_file"),
    ("daemon", "set_slots", "set_capacity"),
    ("daemon", "reset_slots", "reset_capacity"),
];

/// Function `name` of std namespace `ns`, or of the prelude when `ns` is `None`.
pub(crate) fn lookup(ns: Option<&str>, name: &str) -> Option<&'static StdFn> {
    FUNCTIONS.iter().find(|f| f.ns == ns && f.name == name)
}

/// The name member `name` of std namespace `ns` was renamed to, when it is an old spelling.
pub(crate) fn renamed(ns: &str, name: &str) -> Option<&'static str> {
    RENAMED
        .iter()
        .find(|&&(renamed_ns, old, _)| renamed_ns == ns && old == name)
        .map(|&(_, _, new)| new)
}

/// The members of std namespace `ns`, for a did-you-mean.
pub(crate) fn members(ns: &str) -> Vec<&'static str> {
    FUNCTIONS
        .iter()
        .filter(|f| f.ns == Some(ns))
        .map(|f| f.name)
        .collect()
}

/// The functions `with` enters a scope of (§15), each as a call is written:
/// `sandbox(…)`, `env.vars(…)`.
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

/// The std namespaces holding a function `name`, for a did-you-mean.
pub(crate) fn namespaces_of(name: &str) -> Vec<&'static str> {
    FUNCTIONS
        .iter()
        .filter(|f| f.name == name)
        .filter_map(|f| f.ns)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sh_writes_a_10m_named_only_timeout() {
        let sh = lookup(None, "sh").unwrap().signature();
        let timeout = sh.params.iter().find(|p| p.name == "timeout").unwrap();
        assert!(timeout.named_only);
        assert_eq!(timeout.presence, Presence::Default);
        assert_eq!(sh.rets, [Type::ProcessResult]);
        assert!(!sh.params[0].named_only);
        assert!(matches!(sh.params[0].ty, ParamTy::Command));
    }

    #[test]
    fn no_std_parameter_is_optional_without_a_default() {
        let optional: Vec<_> = FUNCTIONS
            .iter()
            .flat_map(|f| f.params.iter().map(move |p| (f, p)))
            .filter(|(_, p)| p.presence == Presence::Optional)
            .map(|(f, p)| (f.ns, f.name, p.name))
            .collect();
        assert_eq!(optional, []);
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
    fn service_actions_and_session_open_write_their_defaults() {
        for verb in ["start", "stop", "restart", "run"] {
            let sig = lookup(Some("daemon"), verb).unwrap().signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(
                shapes[1..],
                [
                    (
                        "wait",
                        Some(&Type::optional(Type::Bool)),
                        true,
                        Presence::Default
                    ),
                    ("timeout", Some(&Type::Duration), true, Presence::Default),
                ],
                "daemon.{verb}"
            );
        }
        for kind in ["claude", "codex"] {
            let sig = lookup(Some(kind), SESSION_OPEN).unwrap().signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(
                shapes[1..],
                [(
                    "key",
                    Some(&Type::optional(Type::String)),
                    false,
                    Presence::Default
                )],
                "{kind}.session_open"
            );
        }
    }

    #[test]
    fn script_signature_takes_a_string_only_for_the_named_calls() {
        let mut named = Vec::new();
        for f in FUNCTIONS {
            let (sig, script) = (f.signature(), f.script_signature());
            let label = format!("{}.{}", f.ns.unwrap_or("prelude"), f.name);
            let (first, rest) = match (sig.params.split_first(), script.params.split_first()) {
                (Some((d, d_rest)), Some((s, s_rest))) => ((d, s), (d_rest, s_rest)),
                _ => {
                    assert!(script.params.is_empty(), "{label}");
                    continue;
                }
            };
            if shape(first.0) != shape(first.1) {
                assert!(
                    matches!(shape(first.0).1, Some(Type::Service | Type::Queue)),
                    "{label} takes a declared value outside a script"
                );
                assert_eq!(shape(first.1).1, Some(&Type::String), "{label}");
                named.push(f.name);
            }
            assert!(
                rest.0.iter().map(shape).eq(rest.1.iter().map(shape)),
                "{label}: only s or q changes"
            );
            assert_eq!(script.rets, sig.rets, "{label}");
        }
        assert_eq!(
            named, SCRIPT_NAMED,
            "the six, and nothing else, take a string"
        );
    }

    #[test]
    fn fail_takes_one_positional_reason_with_a_default_and_never_returns() {
        let fail = lookup(None, "fail").unwrap().signature();
        assert_eq!(fail.params.len(), 1);
        assert_eq!(fail.params[0].name, "reason");
        assert!(!fail.params[0].named_only);
        assert_eq!(fail.params[0].presence, Presence::Default);
        assert_eq!(fail.rets, [Type::Never]);
        assert!(namespaces_of("fail").is_empty());
    }

    #[test]
    fn namespaces_list_their_members() {
        assert_eq!(
            members("daemon"),
            [
                "start",
                "stop",
                "restart",
                "run",
                "reload",
                "quit",
                "set_capacity",
                "reset_capacity"
            ]
        );
        assert!(lookup(Some("daemon"), "set_slots").is_none());
        assert_eq!(renamed("daemon", "set_slots"), Some("set_capacity"));
        assert!(!members("daemon").contains(&"set_slots"));
        assert_eq!(renamed("daemon", "reset_slots"), Some("reset_capacity"));
        assert!(lookup(Some("daemon"), "reset_slots").is_none());
        assert_eq!(members("env"), ["get", "vars"]);
        assert_eq!(members("time"), ["sleep", "now", "since", "to_unix"]);
        assert!(lookup(None, "sleep").is_none());
        assert!(lookup(Some("time"), "unix").is_none());
        assert!(lookup(None, "now").is_none());
        assert_eq!(namespaces_of("sleep"), ["time"]);
        assert_eq!(members("strconv"), ["parse_int", "parse_float"]);
        assert!(lookup(None, "parse_int").is_none());
        assert_eq!(
            members("json"),
            ["string", "int", "float", "bool", "strings", "ints"]
        );
        assert!(lookup(None, "strings").is_none());
        assert_eq!(members("io"), ["read_line", "print", "println", "eprintln"]);
        for name in ["read_line", "print", "println", "eprintln"] {
            assert!(lookup(None, name).is_none(), "{name}");
            assert_eq!(namespaces_of(name), ["io"], "{name}");
        }
        assert!(members("svc").is_empty());
        assert!(members("queue").is_empty());
        assert!(members("afkd").is_empty());
        assert_eq!(namespaces_of("reload"), ["daemon"]);
        assert_eq!(namespaces_of("run"), ["daemon"]);
        assert_eq!(namespaces_of("set_capacity"), ["daemon"]);
        assert_eq!(namespaces_of("session_open"), ["claude", "codex"]);
        assert_eq!(members("claude"), ["session_open"]);
        assert!(namespaces_of("sh").is_empty());
        assert!(lookup(Some("fs"), "sh").is_none());
        let is_merged = lookup(Some("git"), "is_merged").unwrap().signature();
        assert_eq!(is_merged.params[1].presence, Presence::Required);
        assert!(is_merged.params[1].named_only);
        assert_eq!(
            is_merged.rets,
            [Type::Bool, Type::optional(Type::Error(ErrorOf::Std("git")))]
        );
    }

    #[test]
    fn fs_read_file_hands_back_its_error() {
        let read = lookup(Some("fs"), "read_file").unwrap().signature();
        let fs_error = Type::optional(Type::Error(ErrorOf::Std("fs")));
        assert_eq!(read.rets, [Type::String, fs_error.clone()]);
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
        assert_eq!(remove_dir.rets, [fs_error]);
        let reload = lookup(Some("daemon"), "reload").unwrap().signature();
        assert_eq!(
            reload.rets,
            [Type::optional(Type::Error(ErrorOf::Std("daemon")))]
        );
        let erring: Vec<_> = FUNCTIONS
            .iter()
            .filter_map(|f| Some((f.ns, f.name, f.error_value?.name)))
            .collect();
        assert_eq!(
            erring,
            [
                (Some("fs"), "read_file", "text"),
                (Some("git"), "is_merged", "merged"),
                (Some("strconv"), "parse_int", "n"),
                (Some("strconv"), "parse_float", "n"),
                (Some("json"), "string", "value"),
                (Some("json"), "int", "value"),
                (Some("json"), "float", "value"),
                (Some("json"), "bool", "value"),
                (Some("json"), "strings", "values"),
                (Some("json"), "ints", "values")
            ]
        );
        assert!(lookup(Some("fs"), "read").is_none());
        assert_eq!(renamed("fs", "read"), Some("read_file"));
        assert_eq!(renamed("fs", "read_file"), None);
        assert!(lookup(None, "read").is_none());
        assert!(!members("fs").contains(&"read"));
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
        assert!(namespaces_of("get").contains(&"env"));
    }

    #[test]
    fn strconv_parses_return_a_number_and_an_error() {
        let strconv_error = Type::optional(Type::Error(ErrorOf::Std("strconv")));
        for (name, ty) in [("parse_int", Type::Int), ("parse_float", Type::Float)] {
            let parse = lookup(Some("strconv"), name).unwrap();
            assert_eq!(parse.error_value.map(|e| e.name), Some("n"), "{name}");
            let sig = parse.signature();
            assert_eq!(sig.rets, [ty, strconv_error.clone()], "{name}");
            let [s] = sig.params.as_slice() else {
                panic!("{name} takes one parameter: {:?}", sig.params)
            };
            assert_eq!(s.name, "s");
            assert!(!s.named_only);
            assert_eq!(s.presence, Presence::Required);
            assert!(
                matches!(&s.ty, ParamTy::Is(Type::String)),
                "{name}: {:?}",
                s.ty
            );
        }
    }

    #[test]
    fn json_getters_take_text_and_a_path() {
        let json_error = Type::optional(Type::Error(ErrorOf::Std("json")));
        for (name, ty) in [
            ("string", Type::optional(Type::String)),
            ("int", Type::optional(Type::Int)),
            ("float", Type::optional(Type::Float)),
            ("bool", Type::optional(Type::Bool)),
            ("strings", Type::List(Box::new(Type::String))),
            ("ints", Type::List(Box::new(Type::Int))),
        ] {
            let sig = lookup(Some("json"), name).unwrap().signature();
            assert_eq!(sig.rets, [ty, json_error.clone()], "json.{name}");
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(
                shapes,
                [
                    ("text", Some(&Type::String), false, Presence::Required),
                    ("path", Some(&Type::String), false, Presence::Required),
                ],
                "json.{name}"
            );
        }
    }

    #[test]
    fn io_read_line_takes_an_optional_prompt_and_returns_an_optional_string() {
        let read = lookup(Some("io"), "read_line").unwrap();
        assert!(read.error_value.is_none());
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
            assert!(print.error_value.is_none(), "{name}");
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
    fn time_reads_take_and_give_a_time() {
        let now = lookup(Some("time"), "now").unwrap();
        assert!(now.error_value.is_none());
        let now = now.signature();
        assert!(now.params.is_empty());
        assert_eq!(now.rets, [Type::Time]);
        for (name, ret) in [("since", Type::Duration), ("to_unix", Type::Int)] {
            let read = lookup(Some("time"), name).unwrap();
            assert!(read.error_value.is_none(), "{name}");
            let sig = read.signature();
            assert_eq!(sig.rets, [ret], "{name}");
            let [t] = sig.params.as_slice() else {
                panic!("time.{name} takes one parameter: {:?}", sig.params)
            };
            assert_eq!(
                shape(t),
                ("t", Some(&Type::Time), false, Presence::Required),
                "time.{name}"
            );
        }
    }

    /// §5.7: `T?` is absence only. A std call reports a failure as an error value, so the
    /// only optional non-error one returns means "not there".
    #[test]
    fn no_std_call_reports_a_failure_as_nil() {
        const ABSENCE: &[(Option<&str>, &str)] = &[
            (Some("env"), "get"),
            (Some("json"), "string"),
            (Some("json"), "int"),
            (Some("json"), "float"),
            (Some("json"), "bool"),
            (Some("io"), "read_line"),
        ];
        let optional: Vec<_> = FUNCTIONS
            .iter()
            .filter(|f| {
                f.signature().rets.iter().any(
                    |ty| matches!(ty, Type::Optional(inner) if !matches!(**inner, Type::Error(_))),
                )
            })
            .map(|f| (f.ns, f.name))
            .collect();
        assert_eq!(optional, ABSENCE);
    }
}
