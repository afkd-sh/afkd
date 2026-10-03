//! The types the checker gives expressions (lang-v2 §5.1), and how they relate.
//!
//! [`Type`] is the checked type, which is richer than the written one of
//! [`ast::Type`]: it also covers `afkd.Scope`, which only `with` takes and no signature
//! may name, and [`Type::Unknown`], the type of whatever is already reported or not
//! typeable in this checker (a plugin's members, a setting's bare enum word). `Unknown`
//! fits everywhere, so it only ever silences a report, never adds one.
//!
//! The runtime's own types live in `afkd` (§5.1): [`Type::afkd`] maps the names.
//! `Process_Result` lives in the prelude beside `sh`, and a package that can fail owns
//! its error type, `fs.Error` or a plugin's `<leaf>.Error` ([`Type::Error`]). What a
//! slot's parameters carry (§12.6, §14.7) is [`Type::Run`], [`Type::Outcome`],
//! [`Type::WebhookRequest`] and a plugin's [`Type::Handle`], whose fields are `id`, `key`
//! and the ones the plugin's manifest declares.
//!
//! Decisions the spec leaves to the checker:
//! - **Enums are nominal** (§5.2). A user enum's type is its declaration, by package and
//!   name, and fits only itself: never `string`, nor a string an enum. afkd's and a
//!   plugin's set of words is an enum without a name, equal to one of the same words. A
//!   value's run-time form is its member's name, which only this check keeps apart from
//!   a string.
//! - **Collections are covariant.** `list[T]` fits `list[U]` when `T` fits `U`: values
//!   are copied on assignment and call (§5.6), so nothing can write a wider item back.
//! - **No subtyping.** Every agent is an `afkd.Agent`, and a reply of one kind fits no
//!   other reply type. An agent value keeps its declaration's kind only to type a send
//!   (§9.3), and loses it when stored ([`Type::unkinded`]).
//! - **Structs are nominal** (§5.8). A struct type is its declaration, by package and
//!   name: it fits only itself, never a map or a struct of the same shape. It prints
//!   bare (`Repo`), as its own package writes it. Whether two values of one compare
//!   depends on its fields, which the checker looks up.
//! - **Optionals fit one way** (§5.7). A `T` fits a `T?`, and a `T?` a `U?` when `T`
//!   fits `U`; a `T?` never fits a plain `T`. `T?` of a `T?` is the same `T?`
//!   ([`Type::optional`]), so a `map[T?]`'s read is no `T??`. An optional neither orders
//!   nor interpolates: a check or `??` makes it a `T` first.

use std::fmt;
use std::sync::Arc;

use crate::ast::{self, TypeKind};
use crate::diag::Span;
use crate::package::FileId;

/// A checked type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Type {
    /// `int`
    Int,
    /// `float`
    Float,
    /// `bool`
    Bool,
    /// `string`
    String,
    /// `duration`
    Duration,
    /// `list[T]`
    List(Box<Type>),
    /// `map[T]`
    Map(Box<Type>),
    /// `T?`: a `T` or `nil` (§5.7). Never of an `Optional` or of `Unknown`; build one
    /// with [`Type::optional`].
    Optional(Box<Type>),
    /// An enum (§5.2): a user one, or afkd's or a plugin's set of words.
    Enum(Arc<EnumType>),
    /// `afkd.Agent`. `Some(kind)` is the declaration's kind (`claude`, `kanban.fast`),
    /// carried only by an expression that reaches the agent definition directly, and
    /// used only to type a send (`builder <- p` is an `afkd.Claude_Reply`). It is erased
    /// when the value is stored ([`Type::unkinded`]), so every local and parameter is
    /// `Agent(None)`. Never shown.
    Agent(Option<String>),
    /// `afkd.Sandbox`
    Sandbox,
    /// `afkd.Queue`
    Queue,
    /// `afkd.Service`
    Service,
    /// `afkd.Run`: what a run slot's first parameter holds (§14.7).
    Run,
    /// `afkd.Outcome`: how a run ended, for a post-run hook (§13.8).
    Outcome,
    /// `afkd.Webhook_Request`: what a webhook's `on_run` receives (§13.6).
    WebhookRequest,
    /// A plugin's handle type, such as `kanban.Card`: opaque, its fields `id`, `key` and
    /// the manifest's.
    Handle {
        /// The plugin's install name, `@scope/name`.
        install: String,
        /// The type's name: `Card`.
        name: String,
    },
    /// A struct (§5.8), declared as `name :: struct { … }` in package `pkg`.
    Struct {
        /// The declaring package.
        pkg: String,
        /// The struct's name: `Repo`.
        name: String,
    },
    /// A package's error type (§5.4): what a fallible call other than a process
    /// returns, as an optional that is `nil` when it worked.
    Error(ErrorOf),
    /// `Process_Result`: what `sh` and `git.fetch` return (§5.4). It lives in the
    /// prelude beside `sh`.
    ProcessResult,
    /// What a send to an agent of the kind returns (§9.3): `afkd.Claude_Reply`,
    /// `afkd.Codex_Reply`, a plugin kind's `<leaf>.Reply`, or `afkd.Reply` for any agent.
    Reply(Option<String>),
    /// `afkd.Scope`: what a withable returns, for `with` only (§15).
    Scope,
    /// Already reported, or not typeable here; fits everything.
    Unknown,
}

impl Type {
    /// The checked type of a written one, `named` giving a qualified type's.
    pub fn from_ast(ty: &ast::Type, named: &dyn Fn(&ast::QName) -> Type) -> Self {
        match &ty.kind {
            TypeKind::Int => Type::Int,
            TypeKind::Float => Type::Float,
            TypeKind::Bool => Type::Bool,
            TypeKind::String => Type::String,
            TypeKind::Duration => Type::Duration,
            TypeKind::List(item) => Type::List(Box::new(Type::from_ast(item, named))),
            TypeKind::Map(item) => Type::Map(Box::new(Type::from_ast(item, named))),
            TypeKind::Optional(inner) => Type::optional(Type::from_ast(inner, named)),
            TypeKind::Named(name) => named(name),
            TypeKind::Error => Type::Unknown,
        }
    }

    /// `T?`: `ty` or `nil`. An optional or `Unknown` is returned as it is.
    pub fn optional(ty: Type) -> Type {
        match ty {
            Type::Optional(_) | Type::Unknown => ty,
            ty => Type::Optional(Box::new(ty)),
        }
    }

    /// The type a check or `??` leaves of this one: an optional's `T`, else itself.
    pub fn non_nil(&self) -> &Type {
        match self {
            Type::Optional(inner) => inner,
            ty => ty,
        }
    }

    /// Whether this is a `T?`.
    pub fn is_optional(&self) -> bool {
        matches!(self, Type::Optional(_))
    }

    /// Built-in type `afkd.<name>`, if it is one.
    pub fn afkd(name: &str) -> Option<Type> {
        Some(match name {
            "Run" => Type::Run,
            "Outcome" => Type::Outcome,
            "Reply" => Type::Reply(None),
            "Claude_Reply" => Type::Reply(Some("claude".into())),
            "Codex_Reply" => Type::Reply(Some("codex".into())),
            "Scope" => Type::Scope,
            "Webhook_Request" => Type::WebhookRequest,
            "Service" => Type::Service,
            "Agent" => Type::Agent(None),
            "Sandbox" => Type::Sandbox,
            "Queue" => Type::Queue,
            _ => return None,
        })
    }

    /// This type with every agent's kind dropped, as a stored value holds it: a local
    /// or a `for` binding is an `afkd.Agent`, whatever it was assigned.
    pub fn unkinded(self) -> Type {
        match self {
            Type::Agent(Some(_)) => Type::Agent(None),
            Type::List(item) => Type::List(Box::new(item.unkinded())),
            Type::Map(item) => Type::Map(Box::new(item.unkinded())),
            Type::Optional(inner) => Type::optional(inner.unkinded()),
            ty => ty,
        }
    }

    /// Whether a value of this type may stand where `expected` is wanted.
    pub fn fits(&self, expected: &Type) -> bool {
        match (self, expected) {
            (Type::Unknown, _) | (_, Type::Unknown) => true,
            (Type::Agent(_), Type::Agent(None)) => true,
            (Type::List(actual), Type::List(expected))
            | (Type::Map(actual), Type::Map(expected)) => actual.fits(expected),
            (Type::Optional(actual), Type::Optional(expected)) => actual.fits(expected),
            (Type::Optional(_), _) => false,
            (actual, Type::Optional(expected)) => actual.fits(expected),
            (actual, expected) => actual == expected,
        }
    }

    /// The one type both `self` and `other` fit, for the items of a list or map and
    /// the two sides of a comparison; `None` when they have none.
    pub fn join(&self, other: &Type) -> Option<Type> {
        Some(match (self, other) {
            (Type::Unknown, other) | (other, Type::Unknown) => other.clone(),
            (a, b) if a == b => a.clone(),
            (Type::Agent(_), Type::Agent(_)) => Type::Agent(None),
            (Type::List(a), Type::List(b)) => Type::List(Box::new(a.join(b)?)),
            (Type::Map(a), Type::Map(b)) => Type::Map(Box::new(a.join(b)?)),
            (Type::Optional(_), _) | (_, Type::Optional(_)) => {
                Type::optional(self.non_nil().join(other.non_nil())?)
            }
            _ => return None,
        })
    }

    /// Whether `==` and `!=` take two values of this type (§6.3). A struct's fields
    /// decide for it, which the checker judges.
    pub fn comparable(&self) -> bool {
        match self {
            Type::Error(_)
            | Type::ProcessResult
            | Type::Reply(_)
            | Type::Scope
            | Type::Run
            | Type::Outcome
            | Type::WebhookRequest => false,
            Type::List(item) | Type::Map(item) | Type::Optional(item) => item.comparable(),
            _ => true,
        }
    }

    /// Whether `<`, `<=`, `>` and `>=` order values of this type (§6.3).
    pub fn ordered(&self) -> bool {
        matches!(
            self,
            Type::Int | Type::Float | Type::Duration | Type::String | Type::Unknown
        )
    }

    /// Whether `#{…}` takes a value of this type (§2.6).
    pub fn interpolates(&self) -> bool {
        matches!(
            self,
            Type::Int
                | Type::Float
                | Type::Bool
                | Type::String
                | Type::Enum(_)
                | Type::Duration
                | Type::Unknown
        )
    }

    /// Whether this is a string.
    pub fn is_string(&self) -> bool {
        matches!(self, Type::String)
    }
}

/// Whose error type a [`Type::Error`] is (§5.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorOf {
    /// `fs.Error`: `message` and the `path` the call was given.
    Fs,
    /// `git.Error`: `message`.
    Git,
    /// `daemon.Error`: `message` and the `service` the call named.
    Daemon,
    /// A plugin's `<leaf>.Error`, which afkd provides for every imported provider.
    Plugin {
        /// The plugin's install name, `@scope/name`.
        install: String,
    },
}

impl ErrorOf {
    /// The std package `ns`'s error, if it owns one.
    pub fn std(ns: &str) -> Option<ErrorOf> {
        Some(match ns {
            "fs" => ErrorOf::Fs,
            "git" => ErrorOf::Git,
            "daemon" => ErrorOf::Daemon,
            _ => return None,
        })
    }
}

/// The owning package as a file writes it: `fs`, or a plugin's leaf.
impl fmt::Display for ErrorOf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ErrorOf::Fs => f.write_str("fs"),
            ErrorOf::Git => f.write_str("git"),
            ErrorOf::Daemon => f.write_str("daemon"),
            ErrorOf::Plugin { install } => {
                f.write_str(install.rsplit('/').next().unwrap_or(install))
            }
        }
    }
}

/// An enum's name and members (§5.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumType {
    /// A user enum's package and name; `None` for afkd's or a plugin's set of words.
    pub name: Option<(String, String)>,
    /// The members, in declaration order.
    pub members: Vec<String>,
}

impl EnumType {
    /// Whether `member` is one of its members.
    pub fn has(&self, member: &str) -> bool {
        self.members.iter().any(|m| m == member)
    }
}

/// The §5.1 spelling: `list[string]`, `Target`, `afkd.Agent`, `afkd.Claude_Reply`.
impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Type::Int => f.write_str("int"),
            Type::Float => f.write_str("float"),
            Type::Bool => f.write_str("bool"),
            Type::String => f.write_str("string"),
            Type::Duration => f.write_str("duration"),
            // An empty literal where no collection was expected.
            Type::List(item) if **item == Type::Unknown => f.write_str("list"),
            Type::Map(item) if **item == Type::Unknown => f.write_str("map"),
            Type::List(item) => write!(f, "list[{item}]"),
            Type::Map(item) => write!(f, "map[{item}]"),
            Type::Optional(inner) => write!(f, "{inner}?"),
            Type::Enum(ty) => match &ty.name {
                Some((_, name)) => f.write_str(name),
                None => write!(f, "enum {{ {} }}", ty.members.join(", ")),
            },
            Type::Agent(_) => f.write_str("afkd.Agent"),
            Type::Sandbox => f.write_str("afkd.Sandbox"),
            Type::Queue => f.write_str("afkd.Queue"),
            Type::Service => f.write_str("afkd.Service"),
            Type::Run => f.write_str("afkd.Run"),
            Type::Outcome => f.write_str("afkd.Outcome"),
            Type::WebhookRequest => f.write_str("afkd.Webhook_Request"),
            Type::Handle { install, name } => {
                let leaf = install.rsplit('/').next().unwrap_or(install);
                write!(f, "{leaf}.{name}")
            }
            Type::Struct { name, .. } => f.write_str(name),
            Type::Error(of) => write!(f, "{of}.Error"),
            Type::ProcessResult => f.write_str("Process_Result"),
            Type::Reply(None) => f.write_str("afkd.Reply"),
            Type::Reply(Some(kind)) => match kind.as_str() {
                "claude" => f.write_str("afkd.Claude_Reply"),
                "codex" => f.write_str("afkd.Codex_Reply"),
                plugin => {
                    let leaf = plugin.split('.').next().unwrap_or(plugin);
                    write!(f, "{leaf}.Reply")
                }
            },
            Type::Scope => f.write_str("afkd.Scope"),
            // Never shown: a mismatch with it is never reported.
            Type::Unknown => f.write_str("unknown"),
        }
    }
}

/// `ty` with its article: `an int`, `an afkd.Agent`, `a list[string]`, `an Item`,
/// `an fs.Error` (said "ef-ess").
pub(crate) fn with_article(ty: &Type) -> String {
    let shown = ty.to_string();
    let vowel = shown.starts_with(['a', 'e', 'i', 'o', 'u', 'A', 'E', 'I', 'O', 'U']);
    let article = if vowel || shown.starts_with("fs.") {
        "an"
    } else {
        "a"
    };
    format!("{article} {shown}")
}

/// A kind as written, its segments joined with `.`.
pub(crate) fn kind_text(kind: &ast::QName) -> String {
    let segments: Vec<&str> = kind.segments.iter().map(|s| s.name.as_str()).collect();
    segments.join(".")
}

/// The built-in types, `afkd.<name>` (§5.1), as [`Type::afkd`] maps them.
pub(crate) const AFKD_TYPES: [&str; 11] = [
    "Run",
    "Outcome",
    "Reply",
    "Claude_Reply",
    "Codex_Reply",
    "Scope",
    "Webhook_Request",
    "Service",
    "Agent",
    "Sandbox",
    "Queue",
];

/// The built-in types a file names bare, from the prelude (§5.4).
pub(crate) const PRELUDE_TYPES: [&str; 1] = ["Process_Result"];

/// The std packages that own an error type, `<ns>.Error` (§5.4).
pub(crate) const STD_ERRORS: [&str; 3] = ["fs", "git", "daemon"];

/// The fields of a `Process_Result` (§5.4).
pub(crate) const PROCESS_RESULT_FIELDS: [&str; 6] =
    ["ok", "code", "stdout", "stderr", "error", "duration"];

/// The fields of an `fs.Error` (§5.4).
pub(crate) const FS_ERROR_FIELDS: [&str; 2] = ["message", "path"];

/// The fields of a `daemon.Error` (§5.4).
pub(crate) const DAEMON_ERROR_FIELDS: [&str; 2] = ["message", "service"];

/// The fields of a `git.Error` and a plugin's `<leaf>.Error` (§5.4).
pub(crate) const ERROR_FIELDS: [&str; 1] = ["message"];

/// The fields of an `afkd.Run` (§14.7).
pub(crate) const RUN_FIELDS: [&str; 2] = ["id", "scratch_dir"];

/// The fields of an `afkd.Outcome` (§13.8).
pub(crate) const OUTCOME_FIELDS: [&str; 3] = ["ok", "duration", "error"];

/// The fields of an `afkd.Webhook_Request` (§13.6).
pub(crate) const WEBHOOK_FIELDS: [&str; 4] = ["method", "path", "body", "headers"];

/// The type of field `name` of a value of built-in type `ty`, and the fields it has;
/// `None` for a type whose fields are not these.
pub(crate) fn builtin_field(
    ty: &Type,
    name: &str,
) -> Option<(Option<Type>, &'static [&'static str])> {
    Some(match ty {
        Type::ProcessResult => (
            match name {
                "ok" => Some(Type::Bool),
                "code" => Some(Type::Int),
                "stdout" | "stderr" | "error" => Some(Type::String),
                "duration" => Some(Type::Duration),
                _ => None,
            },
            &PROCESS_RESULT_FIELDS,
        ),
        Type::Error(of) => {
            let fields: &[&str] = match of {
                ErrorOf::Fs => &FS_ERROR_FIELDS,
                ErrorOf::Daemon => &DAEMON_ERROR_FIELDS,
                ErrorOf::Git | ErrorOf::Plugin { .. } => &ERROR_FIELDS,
            };
            (fields.contains(&name).then_some(Type::String), fields)
        }
        Type::Run => (
            RUN_FIELDS.contains(&name).then_some(Type::String),
            &RUN_FIELDS,
        ),
        Type::Outcome => (
            match name {
                "ok" => Some(Type::Bool),
                "duration" => Some(Type::Duration),
                "error" => Some(Type::String),
                _ => None,
            },
            &OUTCOME_FIELDS,
        ),
        Type::WebhookRequest => (
            match name {
                "method" | "path" | "body" => Some(Type::String),
                "headers" => Some(Type::Map(Box::new(Type::String))),
                _ => None,
            },
            &WEBHOOK_FIELDS,
        ),
        _ => return None,
    })
}

/// A reply field as a kind reads it (§9.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReplyField {
    /// The kind has it, of this type.
    Found(Type),
    /// Only the named reply types have it.
    NotForKind(&'static str),
    /// A plugin kind's field other than the core ones, which its manifest types.
    Open,
    /// No kind has it.
    Missing,
}

/// The fields of a reply of every kind, then those of some.
pub(crate) const REPLY_FIELDS: [&str; 7] = [
    "ok", "text", "duration", "error", "cost", "turns", "session",
];

/// Field `name` of the reply of an agent of `kind`, or of `afkd.Reply` when `kind` is
/// `None`.
pub(crate) fn reply_field(kind: Option<&str>, name: &str) -> ReplyField {
    let (ty, kinds): (Type, &[&str]) = match name {
        "ok" => (Type::Bool, &[]),
        "text" | "error" => (Type::String, &[]),
        "duration" => (Type::Duration, &[]),
        "cost" => (Type::String, &["claude"]),
        "turns" => (Type::Int, &["claude", "codex"]),
        "session" => (Type::String, &["claude", "codex"]),
        _ if kind.is_some_and(is_plugin_kind) => return ReplyField::Open,
        _ => return ReplyField::Missing,
    };
    match kind {
        _ if kinds.is_empty() => ReplyField::Found(ty),
        Some(kind) if kinds.contains(&kind) => ReplyField::Found(ty),
        Some(kind) if is_plugin_kind(kind) => ReplyField::Open,
        _ => ReplyField::NotForKind(if kinds.len() == 1 {
            "afkd.Claude_Reply"
        } else {
            "afkd.Claude_Reply and afkd.Codex_Reply"
        }),
    }
}

/// Whether an agent kind is a plugin's rather than compiled in (§9.2).
fn is_plugin_kind(kind: &str) -> bool {
    !matches!(kind, "claude" | "codex")
}

/// What a call binds its arguments against: a proc's, a prelude function's, a std
/// function's or a plugin action's parameters (§6.6, §8.1, §14, §16.3).
#[derive(Debug, Clone)]
pub(crate) struct Signature {
    /// The parameters, in order.
    pub(crate) params: Vec<SigParam>,
    /// The return types: empty returns nothing; several only for a multi-value proc
    /// (§7.6).
    pub(crate) rets: Vec<Type>,
    /// Where a proc is declared: its name.
    pub(crate) at: Option<(FileId, Span)>,
}

/// `types` as a message shows them: `T` for one, `(A, B)` for several.
pub(crate) fn show_types(types: &[Type]) -> String {
    match types {
        [ty] => ty.to_string(),
        _ => {
            let shown: Vec<_> = types.iter().map(Type::to_string).collect();
            format!("({})", shown.join(", "))
        }
    }
}

/// One parameter of a [`Signature`].
#[derive(Debug, Clone)]
pub(crate) struct SigParam {
    /// The parameter's name.
    pub(crate) name: String,
    /// What it takes.
    pub(crate) ty: ParamTy,
    /// Declared with `~`: passed only by name.
    pub(crate) named_only: bool,
    /// Whether a call may leave it out.
    pub(crate) presence: Presence,
    /// Where a proc declares it.
    pub(crate) at: Option<(FileId, Span)>,
}

/// What a parameter takes.
#[derive(Debug, Clone)]
pub(crate) enum ParamTy {
    /// A value of this type.
    Is(Type),
    /// A list, map or string: `len`'s argument.
    Sized,
    /// A map of any value type: `delete_key`'s.
    AnyMap,
    /// A map's key, a string or an enum value: `delete_key`'s.
    Key,
}

/// Whether a call may leave a parameter out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Presence {
    /// It must be passed.
    Required,
    /// It has a default.
    Default,
    /// A std or plugin action parameter that is absent when left out (§14.1, §16.3).
    Optional,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_enum(pkg: &str, name: &str, members: &[&str]) -> Type {
        Type::Enum(Arc::new(EnumType {
            name: Some((pkg.into(), name.into())),
            members: members.iter().map(|s| s.to_string()).collect(),
        }))
    }

    fn words(members: &[&str]) -> Type {
        Type::Enum(Arc::new(EnumType {
            name: None,
            members: members.iter().map(|s| s.to_string()).collect(),
        }))
    }

    fn list(item: Type) -> Type {
        Type::List(Box::new(item))
    }

    #[test]
    fn an_enum_fits_and_joins_only_itself_never_a_string() {
        let verdict = user_enum("main", "Verdict", &["blocked", "approved", "rejected"]);
        let shared = user_enum("shared", "Verdict", &["blocked", "approved", "rejected"]);
        assert!(verdict.fits(&verdict));
        assert!(!verdict.fits(&shared) && !shared.fits(&verdict));
        assert!(!verdict.fits(&Type::String) && !Type::String.fits(&verdict));
        assert!(list(verdict.clone()).fits(&list(verdict.clone())));
        assert!(!list(verdict.clone()).fits(&list(Type::String)));
        assert_eq!(verdict.join(&verdict), Some(verdict.clone()));
        assert_eq!(verdict.join(&shared), None);
        assert_eq!(verdict.join(&Type::String), None);
        assert_eq!(verdict.join(&Type::Unknown), Some(verdict.clone()));
        let at = words(&["top", "bottom"]);
        assert!(at.fits(&words(&["top", "bottom"])));
        assert!(!at.fits(&words(&["top"])) && !at.fits(&Type::String));
        assert!(!user_enum("main", "At", &["top", "bottom"]).fits(&at));
    }

    #[test]
    fn an_enum_compares_and_interpolates_but_is_not_ordered() {
        for ty in [
            user_enum("main", "Target", &["staging", "production"]),
            words(&["top", "bottom"]),
        ] {
            assert!(ty.comparable() && ty.interpolates(), "{ty}");
            assert!(!ty.ordered() && !ty.is_string(), "{ty}");
        }
    }

    #[test]
    fn agent_kinds_only_type_a_send_and_replies_do_not_subtype() {
        let claude = Type::Agent(Some("claude".into()));
        assert!(claude.fits(&Type::Agent(None)));
        assert!(!Type::Agent(None).fits(&claude));
        assert!(!claude.fits(&Type::Agent(Some("kanban.fast".into()))));
        assert_eq!(
            list(Type::Map(Box::new(claude.clone()))).unkinded(),
            list(Type::Map(Box::new(Type::Agent(None))))
        );
        assert_eq!(Type::Int.unkinded(), Type::Int);
        assert!(!Type::Reply(Some("claude".into())).fits(&Type::Reply(None)));
        assert!(Type::Unknown.fits(&claude));
        assert!(Type::Error(ErrorOf::Fs).fits(&Type::Unknown));
        assert!(!Type::Error(ErrorOf::Fs).fits(&Type::Error(ErrorOf::Daemon)));
        assert!(!Type::Int.fits(&Type::Duration));
    }

    #[test]
    fn joins_widen_to_the_common_type() {
        assert_eq!(
            Type::Agent(Some("claude".into())).join(&Type::Agent(Some("codex".into()))),
            Some(Type::Agent(None))
        );
        assert_eq!(
            Type::Reply(Some("claude".into())).join(&Type::Reply(Some("codex".into()))),
            None
        );
        assert_eq!(
            list(list(Type::Unknown)).join(&list(list(Type::Int))),
            Some(list(list(Type::Int)))
        );
        assert_eq!(Type::Int.join(&Type::String), None);
        assert_eq!(list(Type::Int).join(&list(Type::Bool)), None);
    }

    #[test]
    fn types_print_as_written() {
        assert_eq!(
            Type::Map(Box::new(list(Type::String))).to_string(),
            "map[list[string]]"
        );
        let target = user_enum("shared", "Target", &["staging", "production"]);
        assert_eq!(target.to_string(), "Target");
        assert_eq!(list(target.clone()).to_string(), "list[Target]");
        assert_eq!(with_article(&target), "a Target");
        let at = words(&["top", "bottom", "in_review"]);
        assert_eq!(at.to_string(), "enum { top, bottom, in_review }");
        assert_eq!(with_article(&at), "an enum { top, bottom, in_review }");
        assert_eq!(
            Type::Agent(Some("kanban.fast".into())).to_string(),
            "afkd.Agent"
        );
        assert_eq!(Type::Reply(None).to_string(), "afkd.Reply");
        assert_eq!(
            Type::Reply(Some("kanban.fast".into())).to_string(),
            "kanban.Reply"
        );
        assert_eq!(Type::WebhookRequest.to_string(), "afkd.Webhook_Request");
        let card = Type::Handle {
            install: "@test/kanban".into(),
            name: "Card".into(),
        };
        assert_eq!(card.to_string(), "kanban.Card");
        assert_eq!(
            Type::Reply(Some("codex".into())).to_string(),
            "afkd.Codex_Reply"
        );
    }

    #[test]
    fn package_errors_print_as_their_package_names_them() {
        let kanban = ErrorOf::Plugin {
            install: "@acme/kanban".into(),
        };
        let shown: Vec<String> = [ErrorOf::Fs, ErrorOf::Git, ErrorOf::Daemon, kanban]
            .into_iter()
            .map(|of| Type::Error(of).to_string())
            .collect();
        assert_eq!(
            shown,
            ["fs.Error", "git.Error", "daemon.Error", "kanban.Error"]
        );
        assert_eq!(with_article(&Type::Error(ErrorOf::Fs)), "an fs.Error");
        assert_eq!(
            with_article(&Type::optional(Type::Error(ErrorOf::Daemon))),
            "a daemon.Error?"
        );
        assert_eq!(Type::ProcessResult.to_string(), "Process_Result");
        assert!(!Type::Error(ErrorOf::Fs).comparable());
        assert!(!Type::Error(ErrorOf::Fs).interpolates());
        assert_eq!(ErrorOf::std("daemon"), Some(ErrorOf::Daemon));
        assert_eq!(ErrorOf::std("afkd"), None);
    }

    #[test]
    fn a_float_is_its_own_type_never_an_int() {
        assert_eq!(Type::Float.to_string(), "float");
        assert_eq!(list(Type::Float).to_string(), "list[float]");
        assert!(Type::Float.ordered() && Type::Float.interpolates() && Type::Float.comparable());
        assert!(!Type::Float.fits(&Type::Int) && !Type::Int.fits(&Type::Float));
        assert_eq!(Type::Int.join(&Type::Float), None);
        assert_eq!(list(Type::Float).join(&list(Type::Int)), None);
        assert_eq!(Type::Float.join(&Type::Unknown), Some(Type::Float));
    }

    #[test]
    fn a_struct_fits_and_joins_only_itself() {
        let repo = |pkg: &str| Type::Struct {
            pkg: pkg.into(),
            name: "Repo".into(),
        };
        let fields = Type::Map(Box::new(Type::String));
        assert!(repo("main").fits(&repo("main")));
        assert!(!repo("main").fits(&repo("shared")));
        assert!(!repo("main").fits(&fields) && !fields.fits(&repo("main")));
        assert!(list(repo("main")).fits(&list(repo("main"))));
        assert_eq!(repo("main").join(&repo("main")), Some(repo("main")));
        assert_eq!(repo("main").join(&repo("shared")), None);
        assert_eq!(repo("main").join(&Type::Unknown), Some(repo("main")));
        assert_eq!(repo("shared").to_string(), "Repo");
        assert_eq!(Type::Map(Box::new(repo("main"))).to_string(), "map[Repo]");
        assert!(!repo("main").interpolates() && !repo("main").ordered());
    }

    #[test]
    fn an_optional_fits_one_way_and_joins_to_an_optional() {
        let repo = Type::Struct {
            pkg: "main".into(),
            name: "Repo".into(),
        };
        let maybe = |ty: Type| Type::optional(ty);
        assert!(Type::String.fits(&maybe(Type::String)));
        assert!(maybe(Type::String).fits(&maybe(Type::String)));
        assert!(!maybe(Type::String).fits(&Type::String));
        assert!(!maybe(Type::Int).fits(&maybe(Type::String)));
        assert!(maybe(Type::String).fits(&Type::Unknown) && Type::Unknown.fits(&maybe(Type::Int)));
        assert!(Type::Agent(Some("claude".into())).fits(&maybe(Type::Agent(None))));
        assert!(list(Type::String).fits(&list(maybe(Type::String))));
        assert!(!list(maybe(Type::String)).fits(&list(Type::String)));
        assert_eq!(maybe(repo.clone()).join(&repo), Some(maybe(repo.clone())));
        assert_eq!(Type::Int.join(&maybe(Type::Int)), Some(maybe(Type::Int)));
        assert_eq!(maybe(Type::Int).join(&Type::String), None);
        assert_eq!(maybe(maybe(Type::Int)), maybe(Type::Int));
        assert_eq!(maybe(Type::Unknown), Type::Unknown);
        assert_eq!(maybe(Type::Int).non_nil(), &Type::Int);
        assert_eq!(Type::Int.non_nil(), &Type::Int);
        assert_eq!(
            Type::Map(Box::new(maybe(list(repo.clone())))).to_string(),
            "map[list[Repo]?]"
        );
        assert_eq!(with_article(&maybe(Type::Int)), "an int?");
        assert!(maybe(repo.clone()).comparable() && !maybe(Type::Run).comparable());
        assert!(!maybe(Type::Int).ordered() && !maybe(Type::String).interpolates());
        assert_eq!(
            maybe(Type::Agent(Some("claude".into()))).unkinded(),
            maybe(Type::Agent(None))
        );
    }

    #[test]
    fn every_afkd_type_round_trips_through_its_name() {
        for name in AFKD_TYPES {
            let ty = Type::afkd(name).unwrap_or_else(|| panic!("afkd.{name} is not mapped"));
            assert_eq!(ty.to_string(), format!("afkd.{name}"));
        }
        assert_eq!(Type::afkd("Servce"), None);
    }

    #[test]
    fn run_data_types_are_neither_compared_nor_interpolated() {
        for ty in [Type::Run, Type::Outcome, Type::WebhookRequest] {
            assert!(!ty.comparable() && !ty.interpolates(), "{ty}");
        }
        let card = Type::Handle {
            install: "@test/kanban".into(),
            name: "Card".into(),
        };
        assert!(card.comparable() && !card.interpolates());
        assert_eq!(Type::afkd("Run"), Some(Type::Run));
        assert_eq!(Type::afkd("Service"), Some(Type::Service));
        assert_eq!(
            builtin_field(&Type::Outcome, "duration"),
            Some((Some(Type::Duration), &OUTCOME_FIELDS[..]))
        );
        assert_eq!(
            builtin_field(&Type::Run, "cost").map(|(ty, _)| ty),
            Some(None)
        );
        assert_eq!(builtin_field(&card, "id"), None);
        assert_eq!(
            builtin_field(&Type::Error(ErrorOf::Fs), "code").map(|(ty, _)| ty),
            Some(None)
        );
        assert_eq!(
            builtin_field(&Type::Error(ErrorOf::Daemon), "service"),
            Some((Some(Type::String), &DAEMON_ERROR_FIELDS[..]))
        );
        assert_eq!(
            builtin_field(&Type::Error(ErrorOf::Git), "path").map(|(ty, _)| ty),
            Some(None)
        );
        assert_eq!(
            builtin_field(&Type::ProcessResult, "code"),
            Some((Some(Type::Int), &PROCESS_RESULT_FIELDS[..]))
        );
    }

    #[test]
    fn reply_fields_follow_the_kind() {
        assert_eq!(
            reply_field(Some("codex"), "turns"),
            ReplyField::Found(Type::Int)
        );
        assert_eq!(
            reply_field(Some("codex"), "cost"),
            ReplyField::NotForKind("afkd.Claude_Reply")
        );
        assert_eq!(
            reply_field(None, "session"),
            ReplyField::NotForKind("afkd.Claude_Reply and afkd.Codex_Reply")
        );
        assert_eq!(reply_field(None, "text"), ReplyField::Found(Type::String));
        assert_eq!(reply_field(Some("kanban.fast"), "cost"), ReplyField::Open);
        assert_eq!(
            reply_field(Some("kanban.fast"), "ok"),
            ReplyField::Found(Type::Bool)
        );
        assert_eq!(reply_field(Some("claude"), "txt"), ReplyField::Missing);
    }
}
