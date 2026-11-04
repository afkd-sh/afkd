//! The signatures of lang-v2 §14: the prelude and the std namespaces' functions, as the
//! checker binds calls against them. A std function that can fail returns its result or
//! its package's error, and the only faults it raises are the run-time faults its section
//! lists, such as `int`'s range and `math.min` of an empty list (§7.9). Every optional
//! parameter writes its default in its signature, as a proc's does. The table also carries
//! each function's one-line description and its defaults' values, which the site's lexicon
//! of the standard library is generated from ([`std_lexicon`]).

pub use lexicon::std_lexicon;

use crate::types::{AgentKind, ErrorOf, ParamTy, Presence, SigParam, Signature, Type};

mod lexicon;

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
    /// `list[list[string]]`
    StrListList,
    /// `list[map[string]]`
    StrMapList,
    /// `http.Response`
    HttpResponse,
    /// `fs.Stat?`
    OptFsStat,
    ProcessResult,
    Scope,
    /// An agent of the package's kind, whatever its reply type.
    Agent(&'static str),
    /// A session with an agent of the package's kind, which replies with the type the
    /// call's `Agent` argument does.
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
    /// A list of strings, ints or floats.
    Ordered,
    /// A list whose items compare with `==`.
    ComparableList,
    /// A list or a string.
    Sliceable,
    /// The type of the call's list or string: `list[T]` for a list, `string` for a string.
    Same,
    /// A list of the value type of the call's map.
    Values,
    /// `never`: `fail`'s, which never returns.
    Never,
    /// `sh`'s command: a string or a `list[string]`.
    Command,
    /// An int or a float. As a return, the int or float the call's `Number` argument is,
    /// or the item type of its `Numbers` argument.
    Number,
    /// A `list[int]` or a `list[float]`.
    Numbers,
    /// A type written as the argument (§3.7): `json.decode`'s `T`.
    TypeArg,
    /// `T?`, of the type the call's `TypeArg` argument names.
    Decoded,
    /// A value that is JSON data (§7.4): `json.encode`'s `value`.
    JsonData,
}

impl StdTy {
    fn param(self) -> ParamTy {
        match self {
            Self::Sized => ParamTy::Sized,
            Self::AnyMap => ParamTy::AnyMap,
            Self::Key => ParamTy::Key,
            Self::AnyList => ParamTy::AnyList,
            Self::Item => ParamTy::Item,
            Self::Ordered => ParamTy::Ordered,
            Self::ComparableList => ParamTy::ComparableList,
            Self::Sliceable => ParamTy::Sliceable,
            Self::Command => ParamTy::Command,
            Self::Number => ParamTy::Number,
            Self::Numbers => ParamTy::Numbers,
            Self::TypeArg => ParamTy::Type,
            Self::JsonData => ParamTy::JsonData,
            ty => ParamTy::Is(ty.ty()),
        }
    }

    fn ty(self) -> Type {
        match self {
            Self::Int => Type::Int,
            Self::Float => Type::Float,
            Self::Bool => Type::Bool,
            Self::Str => Type::String,
            Self::Duration => Type::Duration,
            Self::Time => Type::Time,
            Self::Env => Type::Map(Box::new(Type::String)),
            Self::Sandbox => Type::Sandbox,
            Self::Service => Type::Service,
            Self::Queue => Type::Queue,
            Self::Error(ns) => Type::optional(Type::Error(ErrorOf::Std(ns))),
            Self::OptStr => Type::optional(Type::String),
            Self::OptBool => Type::optional(Type::Bool),
            Self::OptInt => Type::optional(Type::Int),
            Self::OptFloat => Type::optional(Type::Float),
            Self::StrList => Type::List(Box::new(Type::String)),
            Self::IntList => Type::List(Box::new(Type::Int)),
            Self::StrListList => Type::List(Box::new(Type::List(Box::new(Type::String)))),
            Self::StrMapList => Type::List(Box::new(Type::Map(Box::new(Type::String)))),
            Self::HttpResponse => Type::HttpResponse,
            Self::OptFsStat => Type::optional(Type::FsStat),
            Self::ProcessResult => Type::ProcessResult,
            Self::Scope => Type::Scope,
            Self::Agent(kind) => Type::Agent(AgentKind::Vendor(kind), Box::new(Type::Unknown)),
            Self::Session(kind) => Type::Session(AgentKind::Vendor(kind), Box::new(Type::Unknown)),
            Self::Never => Type::Never,
            Self::Sized
            | Self::AnyMap
            | Self::Key
            | Self::AnyList
            | Self::Item
            | Self::Ordered
            | Self::ComparableList
            | Self::Sliceable
            | Self::Same
            | Self::Values
            | Self::Command
            | Self::Number
            | Self::Numbers
            | Self::TypeArg
            | Self::Decoded
            | Self::JsonData => Type::Unknown,
        }
    }
}

/// One parameter of a std function.
#[derive(Debug)]
struct StdParam {
    name: &'static str,
    ty: StdTy,
    named_only: bool,
    /// Its default as the language writes it, `10m`, `"failed"`, `nil`; `None` when a call
    /// must pass it.
    default: Option<&'static str>,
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
    /// What it does, in one line, as the reference's §14 words it.
    description: &'static str,
    /// Hands its failure back as a last value beside its first (§5.4, §7.9).
    pub(crate) error_value: Option<ErrorValue>,
}

/// A failure handed back as a last value beside the first (§5.4, §7.9).
#[derive(Debug, Clone, Copy)]
pub(crate) struct ErrorValue {
    /// Its package's error type, `nil` when the call worked: `fs.Error?`, `git.Error?`,
    /// `time.Error?`, `strconv.Error?`, `json.Error?`, `re.Error?`, `http.Error?`.
    error: StdTy,
    /// What a hint names the first value in a destructuring: `text`, `merged`, `n`.
    pub(crate) name: &'static str,
}

impl StdFn {
    /// The signature a call binds against.
    pub(crate) fn signature(&self) -> Signature {
        let params = self
            .params
            .iter()
            .map(|p| SigParam {
                name: p.name.to_owned(),
                ty: p.ty.param(),
                named_only: p.named_only,
                presence: if p.default.is_some() {
                    Presence::Default
                } else {
                    Presence::Required
                },
                at: None,
            })
            .collect();
        let error = self.error_value.map(|e| e.error.ty());
        Signature {
            params,
            rets: self.ret.map(StdTy::ty).into_iter().chain(error).collect(),
            at: None,
            other: None,
        }
    }

    /// The type a call gives when its list, map or string argument is `collection`, for a
    /// function whose return type is taken from it: `sort`, `reverse`, `slice`, `unique`
    /// and `values`. `None` for every other, whose signature fixes its type.
    #[must_use]
    pub(crate) fn ret_from(&self, collection: &Type) -> Option<Type> {
        match self.ret? {
            StdTy::Same => Some(match collection {
                Type::Never => Type::Unknown,
                ty => ty.clone(),
            }),
            StdTy::Values => Some(Type::List(Box::new(match collection {
                Type::Map(value) => (**value).clone(),
                _ => Type::Unknown,
            }))),
            _ => None,
        }
    }

    /// Its type parameter (§3.7), as its place among the positional parameters and its
    /// name: `json.decode`'s `T`.
    pub(crate) fn type_param(&self) -> Option<(usize, &'static str)> {
        self.params
            .iter()
            .filter(|p| !p.named_only)
            .enumerate()
            .find(|(_, p)| matches!(p.ty, StdTy::TypeArg))
            .map(|(index, p)| (index, p.name))
    }

    /// Whether it takes a type as an argument (§3.7) and returns a value of it:
    /// `json.decode` (§14.10).
    pub(crate) fn takes_a_type(&self) -> bool {
        matches!(self.ret, Some(StdTy::Decoded))
    }

    /// Whether it takes a value that must be JSON data (§7.4): `json.encode` (§14.10).
    pub(crate) fn takes_json_data(&self) -> bool {
        self.params.iter().any(|p| matches!(p.ty, StdTy::JsonData))
    }

    /// Whether it returns the int or float its number argument is, or its list of numbers
    /// holds: `math.abs`, `math.min`, `math.max` and `math.sum` (§14.15).
    pub(crate) fn returns_its_number(&self) -> bool {
        matches!(self.ret, Some(StdTy::Number))
    }
}

/// A positional parameter a call must pass.
const fn pos(name: &'static str, ty: StdTy) -> StdParam {
    StdParam {
        name,
        ty,
        named_only: false,
        default: None,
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

/// `daemon.start/stop/restart/run`'s parameters: the service, then `wait`, which defaults to
/// `nil` (the automatic choice), and `timeout`, which defaults to 10m (§14.3).
const SERVICE_ACTION: &[StdParam] = &[
    pos("s", StdTy::Service),
    named_default("wait", StdTy::OptBool, "nil"),
    named_default("timeout", StdTy::Duration, "10m"),
];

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
        params,
        ret,
        description,
        error_value: None,
    }
}

/// An fs listing's failure (§14.2): the list of names beside it is empty.
const FS_NAMES: ErrorValue = ErrorValue {
    error: StdTy::Error("fs"),
    name: "names",
};

/// `fs.glob`'s failure (§14.2): the list of paths beside it is empty.
const FS_PATHS: ErrorValue = ErrorValue {
    error: StdTy::Error("fs"),
    name: "paths",
};

/// `fs.stat`'s failure (§14.2): the `fs.Stat?` beside it is `nil`.
const FS_STAT: ErrorValue = ErrorValue {
    error: StdTy::Error("fs"),
    name: "stat",
};

/// `git.rev_parse`'s failure (§14.5): the hash beside it is `""`.
const GIT_SHA: ErrorValue = ErrorValue {
    error: StdTy::Error("git"),
    name: "sha",
};

/// `git.current_branch`'s failure (§14.5): the branch beside it is `nil`.
const GIT_BRANCH: ErrorValue = ErrorValue {
    error: StdTy::Error("git"),
    name: "branch",
};

/// `git.is_clean`'s failure (§14.5): the bool beside it is `false`.
const GIT_CLEAN: ErrorValue = ErrorValue {
    error: StdTy::Error("git"),
    name: "clean",
};

/// `git.changed_files`' failure (§14.5): the list beside it is empty.
const GIT_FILES: ErrorValue = ErrorValue {
    error: StdTy::Error("git"),
    name: "files",
};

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
    name: "items",
};

/// A json getter's parameters: the JSON text, then the path to read (§14.10).
const JSON_GET: &[StdParam] = &[pos("text", StdTy::Str), pos("path", StdTy::Str)];

/// `re.match`'s failure (§14.14): the bool beside it is `false`.
const RE_MATCH: ErrorValue = ErrorValue {
    error: StdTy::Error("re"),
    name: "matched",
};

/// `re.find_all`'s failure (§14.14): the list beside it is empty.
const RE_FIND: ErrorValue = ErrorValue {
    error: StdTy::Error("re"),
    name: "found",
};

/// `re.replace`'s failure (§14.14): the string beside it is `""`.
const RE_REPLACE: ErrorValue = ErrorValue {
    error: StdTy::Error("re"),
    name: "replaced",
};

/// A pattern call's first parameters: the pattern, then the text it reads (§14.14).
const RE_READ: &[StdParam] = &[pos("pattern", StdTy::Str), pos("s", StdTy::Str)];

/// A csv decode's failure (§14.16): the list beside it is empty.
const CSV_ROWS: ErrorValue = ErrorValue {
    error: StdTy::Error("csv"),
    name: "rows",
};

/// A csv decode's parameters: the text, then the named separator, a comma by default
/// (§14.16).
const CSV_DECODE: &[StdParam] = &[
    pos("text", StdTy::Str),
    named_default("sep", StdTy::Str, "\",\""),
];

/// An http call's failure (§14.17): the response beside it has status `0`, no headers and
/// an empty body.
const HTTP_RESPONSE: ErrorValue = ErrorValue {
    error: StdTy::Error("http"),
    name: "resp",
};

/// The proc an agent package makes a conversation with (§9.5).
pub(crate) const SESSION: &str = "session";

/// The retired name of [`SESSION`], which is an error naming it.
pub(crate) const SESSION_OPEN: &str = "session_open";

/// Every prelude and std function.
static FUNCTIONS: &[StdFn] = &[
    // §14.1
    fun(
        None,
        "sh",
        &[
            pos("cmd", StdTy::Command),
            named_default("timeout", StdTy::Duration, "10m"),
            named_default("detached", StdTy::Bool, "false"),
            named_default("capture", StdTy::Bool, "true"),
            named_default("cwd", StdTy::Str, "\".\""),
            named_default("env", StdTy::Env, "{ }"),
        ],
        Some(StdTy::ProcessResult),
        "runs a command, `cmd` a `string` or a `list[string]`",
    ),
    fun(
        None,
        "sandbox",
        &[pos("s", StdTy::Sandbox)],
        Some(StdTy::Scope),
        "a withable: confines its block to `s` (§8.2)",
    ),
    fun(
        None,
        "queue",
        &[pos("q", StdTy::Queue)],
        Some(StdTy::Scope),
        "a withable: runs its block on one place of lane `q` (§9.4)",
    ),
    fun(
        None,
        "len",
        &[pos("x", StdTy::Sized)],
        Some(StdTy::Int),
        "the items of a list, the entries of a map, the characters of a string (§2.2)",
    ),
    fun(
        None,
        "delete_key",
        &[pos("m", StdTy::AnyMap), pos("key", StdTy::Key)],
        None,
        "removes `key`, a `string` or an enum value, from a map that a local holds (§4.4); a \
         statement only",
    ),
    fun(
        None,
        "has_key",
        &[pos("m", StdTy::AnyMap), pos("key", StdTy::Key)],
        Some(StdTy::Bool),
        "whether map `m` holds `key` (§3.3)",
    ),
    fun(
        None,
        "contains",
        &[pos("xs", StdTy::AnyList), pos("x", StdTy::Item)],
        Some(StdTy::Bool),
        "whether an item of list `xs` equals `x` (§3.3)",
    ),
    fun(
        None,
        "sort",
        &[pos("xs", StdTy::Ordered)],
        Some(StdTy::Same),
        "the strings of `xs` in byte-wise order, or its numbers from least to greatest (§3.3)",
    ),
    fun(
        None,
        "reverse",
        &[pos("xs", StdTy::AnyList)],
        Some(StdTy::Same),
        "the items of `xs`, last first",
    ),
    fun(
        None,
        "slice",
        &[
            pos("xs", StdTy::Sliceable),
            pos("from", StdTy::Int),
            named_default("to", StdTy::OptInt, "nil"),
        ],
        Some(StdTy::Same),
        "the items of a list, or the characters of a string, from `from` up to `to`, clamped \
         to its length",
    ),
    fun(
        None,
        "unique",
        &[pos("xs", StdTy::ComparableList)],
        Some(StdTy::Same),
        "the items of `xs` without repeats, the first of each kept in order (§3.3)",
    ),
    fun(
        None,
        "keys",
        &[pos("m", StdTy::AnyMap)],
        Some(StdTy::StrList),
        "the keys of map `m` in byte-wise order",
    ),
    fun(
        None,
        "values",
        &[pos("m", StdTy::AnyMap)],
        Some(StdTy::Values),
        "the values of map `m`, in the order of its keys",
    ),
    fun(
        None,
        "int",
        &[pos("x", StdTy::Float)],
        Some(StdTy::Int),
        "drops the fraction, rounding toward zero (§2.2)",
    ),
    fun(
        None,
        "float",
        &[pos("x", StdTy::Int)],
        Some(StdTy::Float),
        "the nearest double, which is `x` exactly up to 2⁵³",
    ),
    fun(
        None,
        "fail",
        &[default("reason", StdTy::Str, "\"failed\"")],
        Some(StdTy::Never),
        "ends the run with a fault (§4.9); it never returns",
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
            "the file's text and `nil`; or `\"\"` and why it could not be read",
        )
    },
    fun(
        Some("fs"),
        "write_file",
        &[pos("path", StdTy::Str), pos("text", StdTy::Str)],
        Some(StdTy::Error("fs")),
        "writes `text` as the file's whole content",
    ),
    fun(
        Some("fs"),
        "is_file",
        &[pos("path", StdTy::Str)],
        Some(StdTy::Bool),
        "whether a regular file is there",
    ),
    fun(
        Some("fs"),
        "is_dir",
        &[pos("path", StdTy::Str)],
        Some(StdTy::Bool),
        "whether a directory is there",
    ),
    fun(
        Some("fs"),
        "exists",
        &[pos("path", StdTy::Str)],
        Some(StdTy::Bool),
        "whether anything is there",
    ),
    fun(
        Some("fs"),
        "make_dir",
        &[
            pos("path", StdTy::Str),
            named_default("parents", StdTy::Bool, "false"),
        ],
        Some(StdTy::Error("fs")),
        "creates a directory; `parents=true` creates its missing parents and accepts one that \
         exists",
    ),
    fun(
        Some("fs"),
        "remove_file",
        &[
            pos("path", StdTy::Str),
            named_default("force", StdTy::Bool, "false"),
        ],
        Some(StdTy::Error("fs")),
        "deletes a file; `force=true` accepts one that is missing",
    ),
    fun(
        Some("fs"),
        "remove_dir",
        &[
            pos("path", StdTy::Str),
            named_default("recursive", StdTy::Bool, "false"),
            named_default("force", StdTy::Bool, "false"),
        ],
        Some(StdTy::Error("fs")),
        "deletes an empty directory; `recursive=true` deletes a tree, `force=true` accepts one \
         that is missing",
    ),
    StdFn {
        error_value: Some(FS_NAMES),
        ..fun(
            Some("fs"),
            "list_dir",
            &[pos("path", StdTy::Str)],
            Some(StdTy::StrList),
            "the names in the directory, sorted, and `nil`; or `[]` and why it could not be read",
        )
    },
    StdFn {
        error_value: Some(FS_PATHS),
        ..fun(
            Some("fs"),
            "glob",
            &[pos("pattern", StdTy::Str)],
            Some(StdTy::StrList),
            "the paths `pattern`'s `*`, `?` and `**` match, sorted, and `nil`; or `[]` and why \
             the pattern is wrong",
        )
    },
    fun(
        Some("fs"),
        "copy",
        &[pos("from", StdTy::Str), pos("to", StdTy::Str)],
        Some(StdTy::Error("fs")),
        "copies a file, or a directory whole, to `to`",
    ),
    fun(
        Some("fs"),
        "move",
        &[pos("from", StdTy::Str), pos("to", StdTy::Str)],
        Some(StdTy::Error("fs")),
        "moves a file or a directory to `to`",
    ),
    fun(
        Some("fs"),
        "append_file",
        &[pos("path", StdTy::Str), pos("text", StdTy::Str)],
        Some(StdTy::Error("fs")),
        "adds `text` at the file's end, creating a missing file",
    ),
    StdFn {
        error_value: Some(FS_STAT),
        ..fun(
            Some("fs"),
            "stat",
            &[pos("path", StdTy::Str)],
            Some(StdTy::OptFsStat),
            "the entry's size, modified time and kind, and `nil`; or `nil` and why it could not \
             be read",
        )
    },
    fun(
        Some("fs"),
        "symlink",
        &[pos("target", StdTy::Str), pos("link", StdTy::Str)],
        Some(StdTy::Error("fs")),
        "makes `link` a symbolic link to `target`, replacing a link already there",
    ),
    fun(
        Some("fs"),
        "temp_dir",
        &[],
        Some(StdTy::Scope),
        "a withable: runs its block in a new directory, removed after it",
    ),
    fun(
        Some("fs"),
        "lock",
        &[pos("path", StdTy::Str)],
        Some(StdTy::Scope),
        "a withable: holds an exclusive lock on the file `path` for its block",
    ),
    // §14.3
    fun(
        Some("daemon"),
        "start",
        SERVICE_ACTION,
        Some(StdTy::Error("daemon")),
        "starts service `s`; completes when it is started",
    ),
    fun(
        Some("daemon"),
        "stop",
        SERVICE_ACTION,
        Some(StdTy::Error("daemon")),
        "stops service `s`; completes when it is drained and its `on_stop` is done",
    ),
    fun(
        Some("daemon"),
        "restart",
        SERVICE_ACTION,
        Some(StdTy::Error("daemon")),
        "restarts service `s`; completes when it is started again",
    ),
    fun(
        Some("daemon"),
        "run",
        SERVICE_ACTION,
        Some(StdTy::Error("daemon")),
        "delivers a run of service `s`; completes when the run is delivered, not finished",
    ),
    // §14.4
    fun(
        Some("daemon"),
        "reload",
        &[],
        Some(StdTy::Error("daemon")),
        "re-reads the config and applies it between runs",
    ),
    fun(
        Some("daemon"),
        "quit",
        &[],
        Some(StdTy::Error("daemon")),
        "quits afkd, which exits 0 for its process manager to start it again",
    ),
    StdFn {
        error_value: Some(ErrorValue {
            error: StdTy::Error("daemon"),
            name: "capacity",
        }),
        ..fun(
            Some("daemon"),
            "get_capacity",
            &[pos("q", StdTy::Queue)],
            Some(StdTy::Int),
            "reads lane `q`'s capacity as it is now (§9.3)",
        )
    },
    fun(
        Some("daemon"),
        "set_capacity",
        &[pos("q", StdTy::Queue), pos("capacity", StdTy::Int)],
        Some(StdTy::Error("daemon")),
        "sets lane `q`'s capacity, 0 to 32, in memory (§9.3)",
    ),
    fun(
        Some("daemon"),
        "reset_capacity",
        &[pos("q", StdTy::Queue)],
        Some(StdTy::Error("daemon")),
        "restores lane `q`'s declared capacity",
    ),
    // §14.5
    fun(
        Some("git"),
        "fetch",
        &[pos("remote", StdTy::Str), pos("ref", StdTy::Str)],
        Some(StdTy::ProcessResult),
        "`git fetch <remote> <ref>`",
    ),
    StdFn {
        error_value: Some(ErrorValue {
            error: StdTy::Error("git"),
            name: "merged",
        }),
        ..fun(
            Some("git"),
            "is_merged",
            &[pos("commit", StdTy::Str), named("into", StdTy::Str)],
            Some(StdTy::Bool),
            "whether `commit` is an ancestor of `into`",
        )
    },
    fun(
        Some("git"),
        "worktree",
        &[pos("rev", StdTy::Str)],
        Some(StdTy::Scope),
        "a withable: a throwaway worktree cut from `rev`",
    ),
    StdFn {
        error_value: Some(GIT_SHA),
        ..fun(
            Some("git"),
            "rev_parse",
            &[pos("rev", StdTy::Str)],
            Some(StdTy::Str),
            "the full hash of the object `rev` names, and `nil`; or `\"\"` and why git names none",
        )
    },
    StdFn {
        error_value: Some(GIT_BRANCH),
        ..fun(
            Some("git"),
            "current_branch",
            &[],
            Some(StdTy::OptStr),
            "the branch `HEAD` is on, `nil` on a detached head, and `nil`; or `nil` and why git \
             cannot tell",
        )
    },
    StdFn {
        error_value: Some(GIT_CLEAN),
        ..fun(
            Some("git"),
            "is_clean",
            &[],
            Some(StdTy::Bool),
            "whether nothing is staged, unstaged or untracked, and `nil`; or `false` and why git \
             cannot tell",
        )
    },
    StdFn {
        error_value: Some(GIT_FILES),
        ..fun(
            Some("git"),
            "changed_files",
            &[
                pos("from", StdTy::Str),
                named_default("to", StdTy::Str, "\"HEAD\""),
            ],
            Some(StdTy::StrList),
            "the paths that differ between `from` and `to`, and `nil`; or `[]` and why git \
             cannot compare them",
        )
    },
    fun(
        Some("git"),
        "checkout",
        &[pos("rev", StdTy::Str)],
        Some(StdTy::Error("git")),
        "checks out `rev`: its branch, or a detached head at it",
    ),
    fun(
        Some("git"),
        "reset",
        &[
            pos("rev", StdTy::Str),
            named_default("hard", StdTy::Bool, "false"),
        ],
        Some(StdTy::Error("git")),
        "moves the current branch and the index to `rev`; `hard=true` the working tree too",
    ),
    fun(
        Some("git"),
        "rebase",
        &[pos("onto", StdTy::Str)],
        Some(StdTy::Error("git")),
        "replays the current branch's commits onto `onto`; a rebase that stops is aborted",
    ),
    fun(
        Some("git"),
        "add",
        &[pos("paths", StdTy::StrList)],
        Some(StdTy::Error("git")),
        "stages `paths`, their removals included",
    ),
    fun(
        Some("git"),
        "commit",
        &[pos("message", StdTy::Str)],
        Some(StdTy::Error("git")),
        "commits what is staged with `message`",
    ),
    fun(
        Some("git"),
        "push",
        &[
            pos("remote", StdTy::Str),
            pos("ref", StdTy::Str),
            named_default("force", StdTy::Bool, "false"),
        ],
        Some(StdTy::Error("git")),
        "pushes `ref` to `remote`; `force=true` overwrites what is there",
    ),
    fun(
        Some("git"),
        "clone",
        &[pos("url", StdTy::Str), pos("dir", StdTy::Str)],
        Some(StdTy::Error("git")),
        "clones `url` into the new directory `dir`",
    ),
    // §14.6
    fun(
        Some("env"),
        "get",
        &[pos("name", StdTy::Str)],
        Some(StdTy::OptStr),
        "the daemon's variable `name`; `nil` when it is unset, `\"\"` when it is empty",
    ),
    fun(
        Some("env"),
        "vars",
        &[pos("vars", StdTy::Env)],
        Some(StdTy::Scope),
        "a withable: overlays `vars` on the child processes' environment for its block",
    ),
    // §14.8
    fun(
        Some("time"),
        "sleep",
        &[pos("d", StdTy::Duration)],
        None,
        "waits `d`; a statement only",
    ),
    fun(
        Some("time"),
        "now",
        &[],
        Some(StdTy::Time),
        "reads the clock",
    ),
    fun(
        Some("time"),
        "since",
        &[pos("t", StdTy::Time)],
        Some(StdTy::Duration),
        "how long ago `t` was read",
    ),
    fun(
        Some("time"),
        "to_unix",
        &[pos("t", StdTy::Time)],
        Some(StdTy::Int),
        "the whole seconds from 1970-01-01T00:00:00 UTC to `t`",
    ),
    fun(
        Some("time"),
        "from_unix",
        &[pos("seconds", StdTy::Int)],
        Some(StdTy::Time),
        "the time `seconds` whole seconds from 1970-01-01T00:00:00 UTC",
    ),
    fun(
        Some("time"),
        "today",
        &[],
        Some(StdTy::Time),
        "the first second of today's date in the daemon's zone, its midnight",
    ),
    fun(
        Some("time"),
        "add",
        &[pos("t", StdTy::Time), pos("d", StdTy::Duration)],
        Some(StdTy::Time),
        "`t` moved by `d`, back when `d` is negative",
    ),
    fun(
        Some("time"),
        "weekday",
        &[pos("t", StdTy::Time)],
        Some(StdTy::Int),
        "`t`'s day of the week in the daemon's zone, Monday 1 to Sunday 7",
    ),
    fun(
        Some("time"),
        "format",
        &[pos("t", StdTy::Time), pos("layout", StdTy::Str)],
        Some(StdTy::Str),
        "`t` written by the strftime `layout` in the daemon's zone",
    ),
    StdFn {
        error_value: Some(ErrorValue {
            error: StdTy::Error("time"),
            name: "t",
        }),
        ..fun(
            Some("time"),
            "parse",
            &[pos("text", StdTy::Str), pos("layout", StdTy::Str)],
            Some(StdTy::Time),
            "the time `text` names when read by the strftime `layout`, and `nil`; or \
             1970-01-01T00:00:00 UTC and why it names none",
        )
    },
    // §14.9
    StdFn {
        error_value: Some(PARSE_ERROR),
        ..fun(
            Some("strconv"),
            "parse_int",
            &[pos("s", StdTy::Str)],
            Some(StdTy::Int),
            "`s` as an `int`, and `nil`; or `0` and why it is not one",
        )
    },
    StdFn {
        error_value: Some(PARSE_ERROR),
        ..fun(
            Some("strconv"),
            "parse_float",
            &[pos("s", StdTy::Str)],
            Some(StdTy::Float),
            "`s` as a `float`, and `nil`; or `0.0` and why it is not one",
        )
    },
    // §14.10
    StdFn {
        error_value: Some(JSON_ONE),
        ..fun(
            Some("json"),
            "string",
            JSON_GET,
            Some(StdTy::OptStr),
            "the string at `path` in `text`, or `nil` where the path reaches nothing, and \
             `nil`; or `nil` and why it cannot be read",
        )
    },
    StdFn {
        error_value: Some(JSON_ONE),
        ..fun(
            Some("json"),
            "int",
            JSON_GET,
            Some(StdTy::OptInt),
            "the same for an `int`",
        )
    },
    StdFn {
        error_value: Some(JSON_ONE),
        ..fun(
            Some("json"),
            "float",
            JSON_GET,
            Some(StdTy::OptFloat),
            "the same for a `float`",
        )
    },
    StdFn {
        error_value: Some(JSON_ONE),
        ..fun(
            Some("json"),
            "bool",
            JSON_GET,
            Some(StdTy::OptBool),
            "the same for a `bool`",
        )
    },
    StdFn {
        error_value: Some(JSON_LIST),
        ..fun(
            Some("json"),
            "strings",
            JSON_GET,
            Some(StdTy::StrList),
            "the strings `path` reaches, in document order, and `nil`; or `[]` and why they \
             cannot be read",
        )
    },
    StdFn {
        error_value: Some(JSON_LIST),
        ..fun(
            Some("json"),
            "ints",
            JSON_GET,
            Some(StdTy::IntList),
            "the same for `int`s",
        )
    },
    StdFn {
        error_value: Some(JSON_ONE),
        ..fun(
            Some("json"),
            "decode",
            &[pos("text", StdTy::Str), pos("T", StdTy::TypeArg)],
            Some(StdTy::Decoded),
            "the whole of `text` as a value of type `T`, and `nil`; or `nil` and where it \
             falls short of `T`",
        )
    },
    fun(
        Some("json"),
        "encode",
        &[
            pos("value", StdTy::JsonData),
            named_default("indent", StdTy::Bool, "false"),
        ],
        Some(StdTy::Str),
        "the JSON text of `value`, with no whitespace, or with `indent` two spaces per level \
         and one member or item per line",
    ),
    // §14.11
    fun(
        Some("io"),
        "read_line",
        &[default("prompt", StdTy::Str, "\"\"")],
        Some(StdTy::OptStr),
        "shows `prompt`, then reads one line the user types; `nil` at the end of input",
    ),
    fun(
        Some("io"),
        "print",
        &[pos("text", StdTy::Str)],
        None,
        "writes `text` to stdout as it is",
    ),
    fun(
        Some("io"),
        "println",
        &[default("text", StdTy::Str, "\"\"")],
        None,
        "writes `text` and a newline to stdout",
    ),
    fun(
        Some("io"),
        "eprintln",
        &[default("text", StdTy::Str, "\"\"")],
        None,
        "writes `text` and a newline to stderr",
    ),
    // §14.12
    fun(
        Some("os"),
        "platform",
        &[],
        Some(StdTy::Str),
        "the system afkd was built for: `\"linux\"`, `\"macos\"` or `\"windows\"`",
    ),
    fun(
        Some("os"),
        "hostname",
        &[],
        Some(StdTy::Str),
        "the machine's name",
    ),
    fun(
        Some("os"),
        "which",
        &[pos("name", StdTy::Str)],
        Some(StdTy::OptStr),
        "the path of program `name` on `PATH`; `nil` when it is not there",
    ),
    // §14.13
    fun(
        Some("hash"),
        "sha256",
        &[pos("text", StdTy::Str)],
        Some(StdTy::Str),
        "the SHA-256 of `text`'s UTF-8 bytes, as 64 lowercase hex digits",
    ),
    StdFn {
        error_value: Some(ErrorValue {
            error: StdTy::Error("hash"),
            name: "digest",
        }),
        ..fun(
            Some("hash"),
            "sha256_file",
            &[pos("path", StdTy::Str)],
            Some(StdTy::Str),
            "the SHA-256 of the file's bytes and `nil`; or `\"\"` and why it could not be read",
        )
    },
    // §14.14
    StdFn {
        error_value: Some(RE_MATCH),
        ..fun(
            Some("re"),
            "match",
            RE_READ,
            Some(StdTy::Bool),
            "whether `pattern` matches anywhere in `s`, and `nil`; or `false` and why the \
             pattern is invalid",
        )
    },
    StdFn {
        error_value: Some(RE_FIND),
        ..fun(
            Some("re"),
            "find_all",
            RE_READ,
            Some(StdTy::StrList),
            "every match in `s`, or its first group's text when the pattern has a group, and \
             `nil`; or `[]` and why the pattern is invalid",
        )
    },
    StdFn {
        error_value: Some(RE_REPLACE),
        ..fun(
            Some("re"),
            "replace",
            &[
                pos("pattern", StdTy::Str),
                pos("s", StdTy::Str),
                pos("replacement", StdTy::Str),
            ],
            Some(StdTy::Str),
            "`s` with every match replaced, `$1` naming a group, and `nil`; or `\"\"` and why \
             the pattern is invalid",
        )
    },
    // §14.15
    fun(
        Some("math"),
        "round",
        &[
            pos("x", StdTy::Float),
            named_default("places", StdTy::Int, "0"),
        ],
        Some(StdTy::Float),
        "`x` rounded half away from zero to `places` decimals",
    ),
    fun(
        Some("math"),
        "floor",
        &[pos("x", StdTy::Float)],
        Some(StdTy::Float),
        "the greatest whole number not above `x`",
    ),
    fun(
        Some("math"),
        "ceil",
        &[pos("x", StdTy::Float)],
        Some(StdTy::Float),
        "the least whole number not below `x`",
    ),
    fun(
        Some("math"),
        "abs",
        &[pos("x", StdTy::Number)],
        Some(StdTy::Number),
        "`x` without its sign, an `int` for an `int` and a `float` for a `float`",
    ),
    fun(
        Some("math"),
        "pow",
        &[pos("x", StdTy::Float), pos("y", StdTy::Float)],
        Some(StdTy::Float),
        "`x` to the power `y`",
    ),
    fun(
        Some("math"),
        "min",
        &[pos("xs", StdTy::Numbers)],
        Some(StdTy::Number),
        "the least item of a `list[int]` or a `list[float]`, the first of equals",
    ),
    fun(
        Some("math"),
        "max",
        &[pos("xs", StdTy::Numbers)],
        Some(StdTy::Number),
        "the greatest item of a `list[int]` or a `list[float]`, the first of equals",
    ),
    fun(
        Some("math"),
        "sum",
        &[pos("xs", StdTy::Numbers)],
        Some(StdTy::Number),
        "the items of a `list[int]` or a `list[float]` added from left to right; `0` or `0.0` \
         when it is empty",
    ),
    // §14.16
    StdFn {
        error_value: Some(CSV_ROWS),
        ..fun(
            Some("csv"),
            "decode",
            CSV_DECODE,
            Some(StdTy::StrMapList),
            "each row after the header as a map from the header's names to its fields, and \
             `nil`; or `[]` and where the text is not CSV",
        )
    },
    StdFn {
        error_value: Some(CSV_ROWS),
        ..fun(
            Some("csv"),
            "decode_rows",
            CSV_DECODE,
            Some(StdTy::StrListList),
            "every row as its fields, the first row included, and `nil`; or `[]` and where the \
             text is not CSV",
        )
    },
    fun(
        Some("csv"),
        "encode",
        &[
            pos("rows", StdTy::StrListList),
            named_default("sep", StdTy::Str, "\",\""),
        ],
        Some(StdTy::Str),
        "the rows as CSV text, each ending in `\\n`, a field quoted where it holds the \
         separator, a `\"`, a `\\r` or a `\\n`",
    ),
    // §14.17
    StdFn {
        error_value: Some(HTTP_RESPONSE),
        ..fun(
            Some("http"),
            "get",
            &[
                pos("url", StdTy::Str),
                named_default("headers", StdTy::Env, "{ }"),
                named_default("timeout", StdTy::Duration, "30s"),
            ],
            Some(StdTy::HttpResponse),
            "the response to a `GET` of `url`, and `nil`; or an empty response and why no \
             answer came",
        )
    },
    StdFn {
        error_value: Some(HTTP_RESPONSE),
        ..fun(
            Some("http"),
            "post",
            &[
                pos("url", StdTy::Str),
                pos("body", StdTy::Str),
                named_default("headers", StdTy::Env, "{ }"),
                named_default("timeout", StdTy::Duration, "30s"),
            ],
            Some(StdTy::HttpResponse),
            "the response to a `POST` of `body` to `url`, sent as JSON when it parses as JSON, \
             and `nil`; or an empty response and why no answer came",
        )
    },
    StdFn {
        error_value: Some(HTTP_RESPONSE),
        ..fun(
            Some("http"),
            "request",
            &[
                pos("method", StdTy::Str),
                pos("url", StdTy::Str),
                named_default("body", StdTy::Str, "\"\""),
                named_default("headers", StdTy::Env, "{ }"),
                named_default("timeout", StdTy::Duration, "30s"),
            ],
            Some(StdTy::HttpResponse),
            "the response to a request of any `method` to `url`, and `nil`; or an empty \
             response and why no answer came",
        )
    },
    // §14.18
    fun(
        Some("path"),
        "join",
        &[pos("parts", StdTy::StrList)],
        Some(StdTy::Str),
        "`parts` joined by one separator each, empty parts dropped and no separator doubled \
         where two parts meet",
    ),
    fun(
        Some("path"),
        "base",
        &[pos("p", StdTy::Str)],
        Some(StdTy::Str),
        "the last name in `p`, trailing separators ignored",
    ),
    fun(
        Some("path"),
        "dir",
        &[pos("p", StdTy::Str)],
        Some(StdTy::Str),
        "`p` without its last name; `\".\"` when it has no directory",
    ),
    fun(
        Some("path"),
        "ext",
        &[pos("p", StdTy::Str)],
        Some(StdTy::Str),
        "the last name's extension from its last `.`, or `\"\"`",
    ),
    fun(
        Some("path"),
        "abs",
        &[pos("p", StdTy::Str)],
        Some(StdTy::Str),
        "`p` joined onto the current directory, or `p` when it is absolute",
    ),
    fun(
        Some("path"),
        "home",
        &[],
        Some(StdTy::OptStr),
        "the daemon's home directory; `nil` when it is unset or empty",
    ),
    // §14.19
    fun(
        Some("str"),
        "split",
        &[pos("s", StdTy::Str), pos("sep", StdTy::Str)],
        Some(StdTy::StrList),
        "`s` cut at every `sep`, which is dropped; its characters when `sep` is `\"\"`",
    ),
    fun(
        Some("str"),
        "join",
        &[pos("xs", StdTy::StrList), pos("sep", StdTy::Str)],
        Some(StdTy::Str),
        "the strings of `xs` with `sep` between each two",
    ),
    fun(
        Some("str"),
        "lines",
        &[pos("s", StdTy::Str)],
        Some(StdTy::StrList),
        "the lines of `s`, each without its `\\n` or `\\r\\n`; no empty last line after a final \
         line end",
    ),
    fun(
        Some("str"),
        "trim",
        &[pos("s", StdTy::Str)],
        Some(StdTy::Str),
        "`s` without the whitespace at either end",
    ),
    fun(
        Some("str"),
        "replace",
        &[
            pos("s", StdTy::Str),
            pos("old", StdTy::Str),
            pos("new", StdTy::Str),
        ],
        Some(StdTy::Str),
        "`s` with every `old` replaced by `new`, left to right",
    ),
    fun(
        Some("str"),
        "contains",
        &[pos("s", StdTy::Str), pos("sub", StdTy::Str)],
        Some(StdTy::Bool),
        "whether `sub` occurs in `s`",
    ),
    fun(
        Some("str"),
        "starts_with",
        &[pos("s", StdTy::Str), pos("prefix", StdTy::Str)],
        Some(StdTy::Bool),
        "whether `s` begins with `prefix`",
    ),
    fun(
        Some("str"),
        "ends_with",
        &[pos("s", StdTy::Str), pos("suffix", StdTy::Str)],
        Some(StdTy::Bool),
        "whether `s` ends with `suffix`",
    ),
    fun(
        Some("str"),
        "lower",
        &[pos("s", StdTy::Str)],
        Some(StdTy::Str),
        "`s` in lower case, by Unicode's case mapping",
    ),
    fun(
        Some("str"),
        "upper",
        &[pos("s", StdTy::Str)],
        Some(StdTy::Str),
        "`s` in upper case, by Unicode's case mapping",
    ),
    // §9.5
    fun(
        Some("claude"),
        SESSION,
        &[
            pos("agent", StdTy::Agent("claude")),
            named_default("key", StdTy::OptStr, "nil"),
        ],
        Some(StdTy::Session("claude")),
        "makes or resumes a conversation with an agent of the package's kind (§7.5)",
    ),
    fun(
        Some("codex"),
        SESSION,
        &[
            pos("agent", StdTy::Agent("codex")),
            named_default("key", StdTy::OptStr, "nil"),
        ],
        Some(StdTy::Session("codex")),
        "makes or resumes a conversation with an agent of the package's kind (§7.5)",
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

/// The `session` function of std namespace `ns` when `name` is its retired `session_open`
/// (§9.5).
pub(crate) fn session_of(ns: &str, name: &str) -> Option<&'static StdFn> {
    if name == SESSION_OPEN {
        lookup(Some(ns), SESSION)
    } else {
        None
    }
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

    /// A parameter as `(name, type, named-only, presence)`.
    fn shape(p: &SigParam) -> (&str, Option<&Type>, bool, Presence) {
        let ty = match &p.ty {
            ParamTy::Is(ty) => Some(ty),
            _ => None,
        };
        (p.name.as_str(), ty, p.named_only, p.presence)
    }

    #[test]
    fn service_actions_and_session_write_their_defaults() {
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
            let sig = lookup(Some(kind), SESSION).unwrap().signature();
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
            assert_eq!(
                session_of(kind, SESSION_OPEN).map(|f| (f.ns, f.name)),
                Some((Some(kind), SESSION))
            );
            assert!(
                lookup(Some(kind), SESSION_OPEN).is_none(),
                "session_open is retired"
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
        assert_eq!(namespaces_of("fail"), Vec::<&str>::new());
    }

    #[test]
    fn list_functions_return_the_type_of_their_collection() {
        let ret = |name, collection: &Type| lookup(None, name).unwrap().ret_from(collection);
        let ints = Type::List(Box::new(Type::Int));
        for name in ["sort", "reverse", "unique", "slice"] {
            assert_eq!(ret(name, &ints), Some(ints.clone()), "{name}");
        }
        assert_eq!(ret("slice", &Type::String), Some(Type::String));
        assert_eq!(ret("sort", &Type::Never), Some(Type::Unknown));
        assert_eq!(
            ret("values", &Type::Map(Box::new(Type::Float))),
            Some(Type::List(Box::new(Type::Float)))
        );
        assert_eq!(ret("keys", &Type::Map(Box::new(Type::Float))), None);
        assert_eq!(ret("len", &ints), None);
        let keys = lookup(None, "keys").unwrap().signature();
        assert_eq!(keys.rets, [Type::List(Box::new(Type::String))]);
        let slice = lookup(None, "slice").unwrap().signature();
        let to = &slice.params[2];
        assert_eq!((to.name.as_str(), to.named_only), ("to", true));
        assert_eq!(to.presence, Presence::Default);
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
                "get_capacity",
                "set_capacity",
                "reset_capacity"
            ]
        );
        assert!(lookup(Some("daemon"), "set_slots").is_none());
        assert_eq!(renamed("daemon", "set_slots"), Some("set_capacity"));
        assert!(!members("daemon").contains(&"set_slots"));
        assert_eq!(renamed("daemon", "reset_slots"), Some("reset_capacity"));
        assert!(lookup(Some("daemon"), "reset_slots").is_none());
        assert_eq!(
            members("git"),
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
        assert_eq!(namespaces_of("add"), ["git", "time"]);
        assert_eq!(members("env"), ["get", "vars"]);
        assert_eq!(
            members("time"),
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
                "parse"
            ]
        );
        assert!(lookup(None, "sleep").is_none());
        assert!(lookup(Some("time"), "unix").is_none());
        assert!(lookup(None, "now").is_none());
        assert_eq!(namespaces_of("sleep"), ["time"]);
        assert_eq!(members("strconv"), ["parse_int", "parse_float"]);
        assert!(lookup(None, "parse_int").is_none());
        assert_eq!(
            members("json"),
            ["string", "int", "float", "bool", "strings", "ints", "decode", "encode"]
        );
        assert!(lookup(None, "strings").is_none());
        assert_eq!(namespaces_of("decode"), ["json", "csv"]);
        assert_eq!(members("io"), ["read_line", "print", "println", "eprintln"]);
        for name in ["read_line", "print", "println", "eprintln"] {
            assert!(lookup(None, name).is_none(), "{name}");
            assert_eq!(namespaces_of(name), ["io"], "{name}");
        }
        assert_eq!(members("os"), ["platform", "hostname", "which"]);
        for name in ["platform", "hostname", "which"] {
            assert!(lookup(None, name).is_none(), "{name}");
            assert_eq!(namespaces_of(name), ["os"], "{name}");
        }
        assert_eq!(members("hash"), ["sha256", "sha256_file"]);
        for name in ["sha256", "sha256_file"] {
            assert!(lookup(None, name).is_none(), "{name}");
            assert_eq!(namespaces_of(name), ["hash"], "{name}");
        }
        assert_eq!(members("re"), ["match", "find_all", "replace"]);
        for name in ["match", "find_all", "replace"] {
            assert!(lookup(None, name).is_none(), "{name}");
            assert!(namespaces_of(name).contains(&"re"), "{name}");
        }
        for name in ["match", "find_all"] {
            assert_eq!(namespaces_of(name), ["re"], "{name}");
        }
        let math = ["round", "floor", "ceil", "abs", "pow", "min", "max", "sum"];
        assert_eq!(members("math"), math);
        for name in math {
            assert!(lookup(None, name).is_none(), "{name}");
            assert!(namespaces_of(name).contains(&"math"), "{name}");
        }
        for name in math.into_iter().filter(|name| *name != "abs") {
            assert_eq!(namespaces_of(name), ["math"], "{name}");
        }
        assert_eq!(members("csv"), ["decode", "decode_rows", "encode"]);
        for name in ["decode", "decode_rows", "encode"] {
            assert!(lookup(None, name).is_none(), "{name}");
            assert!(namespaces_of(name).contains(&"csv"), "{name}");
        }
        assert_eq!(namespaces_of("decode_rows"), ["csv"]);
        assert_eq!(namespaces_of("encode"), ["json", "csv"]);
        assert_eq!(
            members("path"),
            ["join", "base", "dir", "ext", "abs", "home"]
        );
        for name in ["join", "base", "dir", "ext", "home"] {
            assert!(lookup(None, name).is_none(), "{name}");
        }
        for name in ["base", "dir", "ext", "home"] {
            assert_eq!(namespaces_of(name), ["path"], "{name}");
        }
        assert_eq!(namespaces_of("abs"), ["math", "path"]);
        let text = [
            "split",
            "join",
            "lines",
            "trim",
            "replace",
            "contains",
            "starts_with",
            "ends_with",
            "lower",
            "upper",
        ];
        assert_eq!(members("str"), text);
        for name in text.into_iter().filter(|name| *name != "contains") {
            assert!(lookup(None, name).is_none(), "{name}");
        }
        assert!(lookup(None, "contains").is_some());
        for name in text
            .into_iter()
            .filter(|name| !["join", "replace"].contains(name))
        {
            assert_eq!(namespaces_of(name), ["str"], "{name}");
        }
        assert_eq!(namespaces_of("join"), ["path", "str"]);
        assert_eq!(namespaces_of("replace"), ["re", "str"]);
        assert_eq!(members("http"), ["get", "post", "request"]);
        for name in ["post", "request"] {
            assert!(lookup(None, name).is_none(), "{name}");
            assert_eq!(namespaces_of(name), ["http"], "{name}");
        }
        assert_eq!(namespaces_of("get"), ["env", "http"]);
        assert_eq!(members("svc"), Vec::<&str>::new());
        assert_eq!(members("queue"), Vec::<&str>::new());
        assert_eq!(members("afkd"), Vec::<&str>::new());
        assert_eq!(namespaces_of("reload"), ["daemon"]);
        assert_eq!(namespaces_of("run"), ["daemon"]);
        assert_eq!(namespaces_of("set_capacity"), ["daemon"]);
        assert_eq!(namespaces_of("session"), ["claude", "codex"]);
        assert_eq!(members("claude"), ["session"]);
        assert!(
            session_of("fs", SESSION_OPEN).is_none(),
            "fs has no session"
        );
        assert_eq!(namespaces_of("sh"), Vec::<&str>::new());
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
    fn fs_lists_copies_and_locks_by_path() {
        // The reads hand back their value and an `fs.Error?`, as `fs.read_file` does; the
        // writes hand back the error alone, and the withables a scope (§14.2).
        let fs_error = Type::optional(Type::Error(ErrorOf::Std("fs")));
        let names = Type::List(Box::new(Type::String));
        let string = |name| (name, Some(&Type::String), false, Presence::Required);
        for (name, params, rets) in [
            (
                "list_dir",
                vec![string("path")],
                vec![names.clone(), fs_error.clone()],
            ),
            (
                "glob",
                vec![string("pattern")],
                vec![names.clone(), fs_error.clone()],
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
                vec![Type::optional(Type::FsStat), fs_error.clone()],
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
            members("fs"),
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
            assert_eq!(namespaces_of(name), ["fs"], "{name}");
        }
        let with: Vec<String> = withables();
        assert!(
            with.contains(&"fs.temp_dir(…)".to_owned()) && with.contains(&"fs.lock(…)".to_owned()),
            "{with:?}"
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
        assert_eq!(remove_dir.rets, std::slice::from_ref(&fs_error));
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
                (Some("fs"), "list_dir", "names"),
                (Some("fs"), "glob", "paths"),
                (Some("fs"), "stat", "stat"),
                (Some("daemon"), "get_capacity", "capacity"),
                (Some("git"), "is_merged", "merged"),
                (Some("git"), "rev_parse", "sha"),
                (Some("git"), "current_branch", "branch"),
                (Some("git"), "is_clean", "clean"),
                (Some("git"), "changed_files", "files"),
                (Some("time"), "parse", "t"),
                (Some("strconv"), "parse_int", "n"),
                (Some("strconv"), "parse_float", "n"),
                (Some("json"), "string", "value"),
                (Some("json"), "int", "value"),
                (Some("json"), "float", "value"),
                (Some("json"), "bool", "value"),
                (Some("json"), "strings", "items"),
                (Some("json"), "ints", "items"),
                (Some("json"), "decode", "value"),
                (Some("hash"), "sha256_file", "digest"),
                (Some("re"), "match", "matched"),
                (Some("re"), "find_all", "found"),
                (Some("re"), "replace", "replaced"),
                (Some("csv"), "decode", "rows"),
                (Some("csv"), "decode_rows", "rows"),
                (Some("http"), "get", "resp"),
                (Some("http"), "post", "resp"),
                (Some("http"), "request", "resp")
            ]
        );
        assert!(lookup(Some("fs"), "read").is_none());
        assert_eq!(renamed("fs", "read"), Some("read_file"));
        assert_eq!(renamed("fs", "read_file"), None);
        assert!(lookup(None, "read").is_none());
        assert!(!members("fs").contains(&"read"));
    }

    #[test]
    fn daemon_get_capacity_returns_an_int_and_a_daemon_error() {
        let get = lookup(Some("daemon"), "get_capacity").unwrap().signature();
        assert_eq!(
            get.rets,
            [
                Type::Int,
                Type::optional(Type::Error(ErrorOf::Std("daemon")))
            ]
        );
        assert_eq!(get.params.len(), 1);
        assert_eq!(get.params[0].name, "q");
        assert!(
            matches!(get.params[0].ty, ParamTy::Is(Type::Queue)),
            "{get:?}"
        );
        assert_eq!(get.params[0].presence, Presence::Required);
        assert!(!get.params[0].named_only);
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
    fn json_decode_takes_text_and_a_type() {
        let decode = lookup(Some("json"), "decode").unwrap();
        assert!(decode.takes_a_type());
        assert_eq!(decode.type_param(), Some((1, "T")));
        let sig = decode.signature();
        assert_eq!(
            sig.rets,
            [
                Type::Unknown,
                Type::optional(Type::Error(ErrorOf::Std("json")))
            ]
        );
        let shapes: Vec<_> = sig.params.iter().map(shape).collect();
        assert_eq!(
            shapes,
            [
                ("text", Some(&Type::String), false, Presence::Required),
                ("T", None, false, Presence::Required),
            ]
        );
        assert!(matches!(sig.params[1].ty, ParamTy::Type));
        // No other function takes a type.
        let typed: Vec<_> = FUNCTIONS
            .iter()
            .filter(|f| f.takes_a_type() || f.type_param().is_some())
            .map(|f| (f.ns, f.name))
            .collect();
        assert_eq!(typed, [(Some("json"), "decode")]);
    }

    #[test]
    fn json_encode_takes_json_data_and_a_named_indent() {
        let encode = lookup(Some("json"), "encode").unwrap();
        assert!(encode.takes_json_data());
        assert!(!encode.takes_a_type());
        assert!(encode.error_value.is_none());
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
    fn os_reads_take_no_argument_but_which_s_name() {
        // None of the three can fail (§14.12), so none hands back an error value.
        for (name, ret) in [("platform", Type::String), ("hostname", Type::String)] {
            let read = lookup(Some("os"), name).unwrap();
            assert!(read.error_value.is_none(), "{name}");
            let sig = read.signature();
            assert!(sig.params.is_empty(), "os.{name}");
            assert_eq!(sig.rets, [ret], "os.{name}");
        }
        let which = lookup(Some("os"), "which").unwrap();
        assert!(which.error_value.is_none());
        let sig = which.signature();
        let shapes: Vec<_> = sig.params.iter().map(shape).collect();
        assert_eq!(
            shapes,
            [("name", Some(&Type::String), false, Presence::Required)]
        );
        assert_eq!(sig.rets, [Type::optional(Type::String)]);
    }

    #[test]
    fn hash_digests_take_a_text_or_a_path() {
        // `hash.sha256` cannot fail; `hash.sha256_file` hands back its digest and a
        // `hash.Error?`, as `fs.read_file` does (§14.13).
        for (name, param, error) in [
            ("sha256", "text", None),
            ("sha256_file", "path", Some("digest")),
        ] {
            let digest = lookup(Some("hash"), name).unwrap();
            assert_eq!(digest.error_value.map(|e| e.name), error, "{name}");
            let sig = digest.signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(
                shapes,
                [(param, Some(&Type::String), false, Presence::Required)],
                "hash.{name}"
            );
        }
        let text = lookup(Some("hash"), "sha256").unwrap().signature();
        assert_eq!(text.rets, [Type::String]);
        let file = lookup(Some("hash"), "sha256_file").unwrap().signature();
        assert_eq!(
            file.rets,
            [
                Type::String,
                Type::optional(Type::Error(ErrorOf::Std("hash")))
            ]
        );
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
            assert!(f.error_value.is_none(), "math.{name}");
            assert!(!f.returns_its_number(), "math.{name}");
            let sig = f.signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(shapes, params, "math.{name}");
            assert_eq!(sig.rets, [Type::Float], "math.{name}");
        }
        for (name, param) in [("abs", "x"), ("min", "xs"), ("max", "xs"), ("sum", "xs")] {
            let f = lookup(Some("math"), name).unwrap();
            assert!(f.error_value.is_none(), "math.{name}");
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
        // The decoders hand back their rows and a `csv.Error?`, as `fs.read_file` does;
        // `encode` cannot fail, so it returns its text alone (§14.16).
        let strings = Type::List(Box::new(Type::String));
        let sep = ("sep", Some(&Type::String), true, Presence::Default);
        let csv_error = Type::optional(Type::Error(ErrorOf::Std("csv")));
        for (name, rows) in [
            (
                "decode",
                Type::List(Box::new(Type::Map(Box::new(Type::String)))),
            ),
            ("decode_rows", Type::List(Box::new(strings.clone()))),
        ] {
            let decode = lookup(Some("csv"), name).unwrap();
            assert_eq!(decode.error_value.map(|e| e.name), Some("rows"), "{name}");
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
            assert_eq!(sig.rets, [rows, csv_error.clone()], "csv.{name}");
        }
        let encode = lookup(Some("csv"), "encode").unwrap();
        assert!(encode.error_value.is_none());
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
        // Each hands back a response and an `http.Error?`, as `fs.read_file` does; a status
        // of 400 or more is still a response (§14.17).
        let headers = Type::Map(Box::new(Type::String));
        let url = ("url", Some(&Type::String), false, Presence::Required);
        let named = [
            ("headers", Some(&headers), true, Presence::Default),
            ("timeout", Some(&Type::Duration), true, Presence::Default),
        ];
        let rets = [
            Type::HttpResponse,
            Type::optional(Type::Error(ErrorOf::Std("http"))),
        ];
        let body = ("body", Some(&Type::String), false, Presence::Required);
        let method = ("method", Some(&Type::String), false, Presence::Required);
        let named_body = ("body", Some(&Type::String), true, Presence::Default);
        for (name, params) in [
            ("get", vec![url]),
            ("post", vec![url, body]),
            ("request", vec![method, url, named_body]),
        ] {
            let call = lookup(Some("http"), name).unwrap();
            assert_eq!(call.error_value.map(|e| e.name), Some("resp"), "{name}");
            let sig = call.signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            let want: Vec<_> = params.into_iter().chain(named).collect();
            assert_eq!(shapes, want, "http.{name}");
            assert_eq!(sig.rets, rets, "http.{name}");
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
            assert!(call.error_value.is_none(), "{name}");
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
            assert!(call.error_value.is_none(), "{name}");
            let sig = call.signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(shapes, params, "str.{name}");
            assert_eq!(sig.rets, [ret], "str.{name}");
        }
    }

    #[test]
    fn git_calls_take_revisions_and_hand_back_a_git_error() {
        // The reads hand back their value and a `git.Error?`, as `fs.read_file` does; the
        // writes return the `git.Error?` alone (§14.5).
        let git_error = Type::optional(Type::Error(ErrorOf::Std("git")));
        let string = |name| (name, Some(&Type::String), false, Presence::Required);
        let strings = Type::List(Box::new(Type::String));
        let off = |name| (name, Some(&Type::Bool), true, Presence::Default);
        for (name, params, ret, error) in [
            ("rev_parse", vec![string("rev")], Type::String, "sha"),
            (
                "current_branch",
                vec![],
                Type::optional(Type::String),
                "branch",
            ),
            ("is_clean", vec![], Type::Bool, "clean"),
            (
                "changed_files",
                vec![
                    string("from"),
                    ("to", Some(&Type::String), true, Presence::Default),
                ],
                strings.clone(),
                "files",
            ),
        ] {
            let read = lookup(Some("git"), name).unwrap();
            assert_eq!(read.error_value.map(|e| e.name), Some(error), "{name}");
            let sig = read.signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(shapes, params, "git.{name}");
            assert_eq!(sig.rets, [ret, git_error.clone()], "git.{name}");
        }
        for (name, params) in [
            ("checkout", vec![string("rev")]),
            ("reset", vec![string("rev"), off("hard")]),
            ("rebase", vec![string("onto")]),
            (
                "add",
                vec![("paths", Some(&strings), false, Presence::Required)],
            ),
            ("commit", vec![string("message")]),
            ("push", vec![string("remote"), string("ref"), off("force")]),
            ("clone", vec![string("url"), string("dir")]),
        ] {
            let write = lookup(Some("git"), name).unwrap();
            assert!(write.error_value.is_none(), "git.{name}");
            let sig = write.signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(shapes, params, "git.{name}");
            assert_eq!(sig.rets, std::slice::from_ref(&git_error), "git.{name}");
        }
    }

    #[test]
    fn re_calls_return_a_value_and_an_error() {
        // Each takes its pattern and its text first, and hands back an `re.Error?` beside its
        // value, as `fs.read_file` does (§14.14).
        let re_error = Type::optional(Type::Error(ErrorOf::Std("re")));
        let read = [
            ("pattern", Some(&Type::String), false, Presence::Required),
            ("s", Some(&Type::String), false, Presence::Required),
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
                    (
                        "replacement",
                        Some(&Type::String),
                        false,
                        Presence::Required,
                    ),
                ][..],
            ),
        ] {
            let sig = lookup(Some("re"), name).unwrap().signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(shapes, params, "re.{name}");
            assert_eq!(sig.rets, [ret, re_error.clone()], "re.{name}");
        }
    }

    #[test]
    fn time_reads_take_and_give_a_time() {
        let param = |name, ty| (name, Some(ty), false, Presence::Required);
        let t = param("t", &Type::Time);
        let layout = param("layout", &Type::String);
        let time_error = Type::optional(Type::Error(ErrorOf::Std("time")));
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
            ("weekday", &[t][..], &[Type::Int][..]),
            ("format", &[t, layout][..], &[Type::String][..]),
            (
                "parse",
                &[param("text", &Type::String), layout][..],
                &[Type::Time, time_error.clone()][..],
            ),
        ] {
            let read = lookup(Some("time"), name).unwrap();
            assert_eq!(
                read.error_value.map(|e| e.name),
                (name == "parse").then_some("t"),
                "time.{name}"
            );
            let sig = read.signature();
            let shapes: Vec<_> = sig.params.iter().map(shape).collect();
            assert_eq!(shapes, params, "time.{name}");
            assert_eq!(sig.rets, rets, "time.{name}");
        }
    }

    /// §5.7: `T?` is absence only. A std call reports a failure as an error value, so the
    /// only optional non-error one returns means "not there".
    #[test]
    fn no_std_call_reports_a_failure_as_nil() {
        const ABSENCE: &[(Option<&str>, &str)] = &[
            (Some("fs"), "stat"),
            (Some("git"), "current_branch"),
            (Some("env"), "get"),
            (Some("json"), "string"),
            (Some("json"), "int"),
            (Some("json"), "float"),
            (Some("json"), "bool"),
            (Some("io"), "read_line"),
            (Some("os"), "which"),
            (Some("path"), "home"),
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
