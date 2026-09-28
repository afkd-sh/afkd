//! The signatures of lang-v2 §14: the prelude, the std namespaces' functions, and the
//! `run.*` fields, as the checker binds calls and reads fields against them.
//!
//! A std function is *fallible* (§7.9) when it returns a `result`, and a `reply` is
//! only ever a send's; that is read off the return type rather than kept here.

use crate::types::{ParamTy, Presence, SigParam, Signature, Type};

/// A type a std signature names, in a form a `static` can hold.
#[derive(Debug, Clone, Copy)]
enum StdTy {
    Int,
    Bool,
    Str,
    Duration,
    /// `map[string]`
    Env,
    Sandbox,
    Service,
    Queue,
    Result,
    Scope,
    /// A list, map or string.
    Sized,
    /// A map of any value type.
    AnyMap,
}

impl StdTy {
    fn param(self) -> ParamTy {
        match self {
            StdTy::Sized => ParamTy::Sized,
            StdTy::AnyMap => ParamTy::AnyMap,
            ty => ParamTy::Is(ty.ty()),
        }
    }

    fn ty(self) -> Type {
        match self {
            StdTy::Int => Type::Int,
            StdTy::Bool => Type::Bool,
            StdTy::Str => Type::String,
            StdTy::Duration => Type::Duration,
            StdTy::Env => Type::Map(Box::new(Type::String)),
            StdTy::Sandbox => Type::Sandbox,
            StdTy::Service => Type::Service,
            StdTy::Queue => Type::Queue,
            StdTy::Result => Type::Result,
            StdTy::Scope => Type::Scope,
            StdTy::Sized | StdTy::AnyMap => Type::Unknown,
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
}

impl StdFn {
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
        Signature {
            params,
            ret: self.ret.map(StdTy::ty),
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

const fn named(name: &'static str, ty: StdTy, presence: Presence) -> StdParam {
    StdParam {
        name,
        ty,
        named_only: true,
        presence,
    }
}

/// `svc.*`'s parameters: the service, then `wait` and `timeout`, both absent when left
/// out (§14.3).
const SVC: &[StdParam] = &[
    pos("s", StdTy::Service),
    named("wait", StdTy::Bool, Presence::Optional),
    named("timeout", StdTy::Duration, Presence::Optional),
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
    }
}

/// Every prelude and std function.
static FUNCTIONS: &[StdFn] = &[
    // §14.1
    fun(
        None,
        "sh",
        &[
            pos("cmd", StdTy::Str),
            named("timeout", StdTy::Duration, Presence::Optional),
            named("detached", StdTy::Bool, Presence::Default),
            named("capture", StdTy::Bool, Presence::Default),
            named("cwd", StdTy::Str, Presence::Default),
            named("env", StdTy::Env, Presence::Default),
        ],
        Some(StdTy::Result),
    ),
    fun(None, "sleep", &[pos("d", StdTy::Duration)], None),
    fun(
        None,
        "sandbox",
        &[pos("s", StdTy::Sandbox)],
        Some(StdTy::Scope),
    ),
    fun(None, "len", &[pos("x", StdTy::Sized)], Some(StdTy::Int)),
    fun(
        None,
        "delete_key",
        &[pos("m", StdTy::AnyMap), pos("key", StdTy::Str)],
        None,
    ),
    // §14.2
    fun(
        Some("fs"),
        "read",
        &[pos("path", StdTy::Str)],
        Some(StdTy::Str),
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
        Some(StdTy::Result),
    ),
    fun(
        Some("fs"),
        "remove_file",
        &[
            pos("path", StdTy::Str),
            named("force", StdTy::Bool, Presence::Default),
        ],
        Some(StdTy::Result),
    ),
    fun(
        Some("fs"),
        "remove_dir",
        &[
            pos("path", StdTy::Str),
            named("recursive", StdTy::Bool, Presence::Default),
            named("force", StdTy::Bool, Presence::Default),
        ],
        Some(StdTy::Result),
    ),
    // §14.3
    fun(Some("svc"), "start", SVC, Some(StdTy::Result)),
    fun(Some("svc"), "stop", SVC, Some(StdTy::Result)),
    fun(Some("svc"), "restart", SVC, Some(StdTy::Result)),
    fun(Some("svc"), "run", SVC, Some(StdTy::Result)),
    // §14.4
    fun(Some("daemon"), "reload", &[], Some(StdTy::Result)),
    fun(Some("daemon"), "quit", &[], Some(StdTy::Result)),
    fun(
        Some("queue"),
        "set_slots",
        &[pos("q", StdTy::Queue), pos("slots", StdTy::Int)],
        Some(StdTy::Result),
    ),
    fun(
        Some("queue"),
        "reset_slots",
        &[pos("q", StdTy::Queue)],
        Some(StdTy::Result),
    ),
    // §14.5
    fun(
        Some("git"),
        "fetch",
        &[pos("remote", StdTy::Str), pos("ref", StdTy::Str)],
        Some(StdTy::Result),
    ),
    fun(
        Some("git"),
        "is_merged",
        &[
            pos("commit", StdTy::Str),
            named("into", StdTy::Str, Presence::Required),
        ],
        Some(StdTy::Bool),
    ),
    fun(
        Some("git"),
        "worktree",
        &[pos("rev", StdTy::Str)],
        Some(StdTy::Scope),
    ),
    // §14.6
    fun(
        Some("env"),
        "vars",
        &[pos("vars", StdTy::Env)],
        Some(StdTy::Scope),
    ),
];

/// Function `name` of std namespace `ns`, or of the prelude when `ns` is `None`.
pub(crate) fn lookup(ns: Option<&str>, name: &str) -> Option<&'static StdFn> {
    FUNCTIONS.iter().find(|f| f.ns == ns && f.name == name)
}

/// The members of std namespace `ns`, for a did-you-mean.
pub(crate) fn members(ns: &str) -> Vec<&'static str> {
    if ns == "run" {
        return RUN_FIELDS.iter().map(|(name, _)| *name).collect();
    }
    FUNCTIONS
        .iter()
        .filter(|f| f.ns == Some(ns))
        .map(|f| f.name)
        .collect()
}

/// The `run.*` fields (§14.7). Where each is valid is the settings schema's.
const RUN_FIELDS: [(&str, StdTy); 6] = [
    ("scratch_dir", StdTy::Str),
    ("id", StdTy::Str),
    ("claim", StdTy::Str),
    ("duration", StdTy::Duration),
    ("cost", StdTy::Str),
    ("turns", StdTy::Int),
];

/// The type of `run.<name>`, if it is a field.
pub(crate) fn run_field(name: &str) -> Option<Type> {
    RUN_FIELDS
        .iter()
        .find(|(field, _)| *field == name)
        .map(|(_, ty)| ty.ty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sh_takes_an_optional_named_only_timeout_with_no_default() {
        let sh = lookup(None, "sh").unwrap().signature();
        let timeout = sh.params.iter().find(|p| p.name == "timeout").unwrap();
        assert!(timeout.named_only);
        assert_eq!(timeout.presence, Presence::Optional);
        assert_eq!(sh.ret, Some(Type::Result));
        assert!(!sh.params[0].named_only);
    }

    #[test]
    fn namespaces_list_their_members() {
        assert_eq!(members("svc"), ["start", "stop", "restart", "run"]);
        assert_eq!(members("env"), ["vars"]);
        assert_eq!(members("run")[0], "scratch_dir");
        assert_eq!(run_field("turns"), Some(Type::Int));
        assert!(lookup(Some("fs"), "sh").is_none());
        let is_merged = lookup(Some("git"), "is_merged").unwrap().signature();
        assert_eq!(is_merged.params[1].presence, Presence::Required);
        assert!(is_merged.params[1].named_only);
    }
}
